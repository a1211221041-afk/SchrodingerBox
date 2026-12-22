//! Right-panel `Library` asset gallery (`WO-051` / `WO-017`) & `V3-17` read-only file preview:
//! - Automatic session asset aggregation (generated/modified files, `@` mentions, read tools,
//!   attached images, and generated HTML/report artifacts) with filter chips (`全部 / 已产生 /
//!   已引用 / 媒体 / 文件`).
//! - Semantic dual layout: media assets (`PNG/JPG/WebP/GIF/SVG/音视频`) always render in a
//!   2-column 16:10 thumbnail grid with async image decoding and full-window `LibraryLightbox`,
//!   while non-media files (`代码 / 文档 / HTML / 其他`) always render in a compact, thumbnail-free
//!   single-column list without background thumbnail or snippet preloading.
//! - On-demand zero-WebView HTML static snapshot cache keyed by `(path, mtime, len)` under system
//!   cache `thumbs/<hash>.png` when the user opens an HTML detail preview, plus cross-platform
//!   "直接打开文件" / "打开所在位置" actions.
//! - Preserves `GitGroup`, `GitRow`, `GitSnapshot`, `CachedFilePreview`, and `RightPanelFilesState`
//!   fields/methods for zero-breaking compatibility with `layout/*` and `thread/annotations.rs`.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant, UNIX_EPOCH};

use gpui::{
    App, AppContext as _, Context, Entity, FocusHandle, Hsla, Image, ImageFormat,
    InteractiveElement, IntoElement, MouseButton, ObjectFit, ParentElement, Pixels, Point, Render,
    SharedString, StatefulInteractiveElement, Styled, StyledImage, Task, WeakEntity, Window, div,
    img, point, prelude::FluentBuilder as _, px, svg,
};
use gpui_base::TextSelection;
use gpui_component::text::{CaretAffinity, RangeHighlight, TextView, TextViewState};
use gpui_component::tooltip::Tooltip;
use gpui_component::tree::{TreeItem, TreeState};
use gpui_kit_assets::IconName;
use workbench_core::layout::RightPanelTab;
use workbench_core::model::{
    DraftAnnotation, FilePreviewContent, FilePreviewDocument, FileTreeNodeKind, ImageAttachment,
    MAX_IMAGE_ATTACHMENT_BYTES, REMOTE_FILE_BROWSE_BLOCKED_MESSAGE, ThreadSummary, ToolPayload,
    TranscriptItem, UnifiedDiffFile, WorkspaceDirListing, extract_markdown_artifact_path,
    format_file_size_label, normalize_workspace_relative_path, sha256_hex,
};
use workbench_core::theme::{SignalPriority, ToolCategory};

use crate::layout::WorkbenchShell;
use crate::theme::{GpuiTheme, ToastTone};
use crate::thread::annotations::AnnotatableSelection;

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
const MAX_SNIPPET_READ_BYTES: usize = 6 * 1024;
const MAX_SVG_PREVIEW_BYTES: usize = 2 * 1024 * 1024;
const MAX_CONCURRENT_HTML_CAPTURES: usize = 2;
const HTML_CAPTURE_TIMEOUT: Duration = Duration::from_secs(8);
const PNG_SIGNATURE: &[u8; 8] = b"\x89PNG\r\n\x1a\n";

static TMP_CAPTURE_SEQ: AtomicU64 = AtomicU64::new(1);
static HEADLESS_BROWSER_BIN: OnceLock<Option<PathBuf>> = OnceLock::new();

// ============================================================================
// WO-051: Right-Panel v7.2 Domain Types (2 Tabs, Library Filters, Assets)
// ============================================================================

/// Visual 2-tab projection for the v7.2 right panel (`Library` default, `上下文`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RightPanelV7Tab {
    #[default]
    Library,
    Context,
}

impl RightPanelV7Tab {
    pub const ALL: [Self; 2] = [Self::Library, Self::Context];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Library => "Library",
            Self::Context => "上下文",
        }
    }

    pub const fn to_core_tab(self) -> RightPanelTab {
        match self {
            Self::Library => RightPanelTab::Files,
            Self::Context => RightPanelTab::Session,
        }
    }

    pub const fn from_core_tab(tab: RightPanelTab) -> Self {
        match tab {
            RightPanelTab::Files | RightPanelTab::Changes => Self::Library,
            RightPanelTab::Session => Self::Context,
        }
    }
}

/// Top filter chips in the `Library` tab (`全部 / 已产生 / 已引用 / 媒体 / 文件`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LibraryFilter {
    #[default]
    All,
    Produced,
    Referenced,
    Media,
    Files,
}

impl LibraryFilter {
    pub const ALL: [Self; 5] = [
        Self::All,
        Self::Produced,
        Self::Referenced,
        Self::Media,
        Self::Files,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            Self::All => "全部",
            Self::Produced => "已产生",
            Self::Referenced => "已引用",
            Self::Media => "媒体",
            Self::Files => "文件",
        }
    }

    pub fn matches(self, asset: &SessionAsset) -> bool {
        match self {
            Self::All => true,
            Self::Produced => asset.origin != AssetOrigin::Referenced,
            Self::Referenced => asset.was_referenced,
            Self::Media => asset.is_media(),
            Self::Files => !asset.is_media(),
        }
    }
}

/// Display layout mode for a `Library` asset (`Grid` for media thumbnails, `List` for files).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LibraryViewMode {
    #[default]
    Grid,
    List,
}

/// Provenance badge of a file asset within the current session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum AssetOrigin {
    Referenced,
    Modified,
    Generated,
}

impl AssetOrigin {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Generated => "生成",
            Self::Modified => "修改",
            Self::Referenced => "引用",
        }
    }
}

/// Coarse rendering category controlling whether a Library asset uses thumbnail grid or compact list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AssetKind {
    Image,
    Video,
    Audio,
    Html,
    Code,
    Document,
    Other,
}

impl AssetKind {
    pub fn from_path(path: &str) -> Self {
        let ext = Path::new(path)
            .extension()
            .and_then(|e| e.to_str())
            .map(|s| s.to_ascii_lowercase());
        match ext.as_deref() {
            Some("png" | "jpg" | "jpeg" | "webp" | "gif" | "bmp" | "svg" | "ico") => Self::Image,
            Some("mp4" | "webm" | "mov" | "mkv" | "avi" | "m4v") => Self::Video,
            Some("mp3" | "wav" | "ogg" | "flac" | "m4a" | "aac") => Self::Audio,
            Some("html" | "htm") => Self::Html,
            Some(
                "rs" | "ts" | "tsx" | "js" | "jsx" | "mjs" | "cjs" | "py" | "go" | "c" | "cc"
                | "cpp" | "cxx" | "h" | "hpp" | "java" | "kt" | "cs" | "swift" | "sql" | "wgsl"
                | "glsl" | "hlsl" | "sh" | "bash" | "zsh" | "ps1" | "bat" | "cmd" | "toml"
                | "json" | "yaml" | "yml" | "css" | "scss" | "less" | "xml" | "vue" | "svelte",
            ) => Self::Code,
            Some("md" | "markdown" | "txt" | "rst" | "log" | "csv") => Self::Document,
            _ => Self::Other,
        }
    }

    /// Returns `true` for media assets (`Image` / `Video` / `Audio`) rendered in the thumbnail grid.
    pub const fn is_media(self) -> bool {
        matches!(self, Self::Image | Self::Video | Self::Audio)
    }

    /// Returns `true` when this asset kind supports async GPUI raster/SVG thumbnail decoding.
    pub const fn supports_image_thumbnail(self) -> bool {
        matches!(self, Self::Image)
    }

    /// Semantic display mode: media assets use `Grid` + thumbnails, non-media files use `List`.
    pub const fn view_mode(self) -> LibraryViewMode {
        if self.is_media() {
            LibraryViewMode::Grid
        } else {
            LibraryViewMode::List
        }
    }

    pub fn image_format_for_path(path: &Path) -> Option<ImageFormat> {
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|s| s.to_ascii_lowercase())?;
        match ext.as_str() {
            "png" => Some(ImageFormat::Png),
            "jpg" | "jpeg" => Some(ImageFormat::Jpeg),
            "webp" => Some(ImageFormat::Webp),
            "gif" => Some(ImageFormat::Gif),
            "bmp" => Some(ImageFormat::Bmp),
            "svg" => Some(ImageFormat::Svg),
            "ico" => Some(ImageFormat::Ico),
            _ => None,
        }
    }

    pub const fn icon_name(self) -> IconName {
        match self {
            Self::Image | Self::Video | Self::Audio => IconName::Palette,
            Self::Html => IconName::Globe,
            Self::Code => IconName::Code,
            Self::Document | Self::Other => IconName::FileText,
        }
    }

    pub const fn short_type_tag(self) -> &'static str {
        match self {
            Self::Image => "图片",
            Self::Video => "视频",
            Self::Audio => "音频",
            Self::Html => "HTML",
            Self::Code => "代码",
            Self::Document => "文档",
            Self::Other => "文件",
        }
    }
}

/// Embedded SVG icon used for the Library "jump to source thread & latest reply" action (`WO-030`).
/// Guaranteed to exist in `crates/app/src/main.rs`'s `WorkbenchIcons` allowlist.
pub const LIBRARY_JUMP_TO_SOURCE_ICON: IconName = IconName::MessageSquare;

/// Provenance anchor pointing to the latest conversation thread and reply/item
/// that generated, modified, or referenced a Library asset (`WO-030`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssetSourceLocation {
    pub source_thread_id: String,
    pub source_host_id: Option<String>,
    pub source_shared_workspace_id: Option<String>,
    pub source_thread_title: Option<String>,
    /// Specific reply/item ID when resolved from transcript history; `None` when only
    /// thread-level provenance is known (e.g. `turn_changes` snapshot with no resident
    /// matching transcript item).
    pub target_item_id: Option<String>,
    pub target_item_seq: Option<i64>,
}

impl AssetSourceLocation {
    pub fn is_valid(&self) -> bool {
        !self.source_thread_id.trim().is_empty()
    }

    pub fn has_item_anchor(&self) -> bool {
        self.target_item_id
            .as_deref()
            .map(str::trim)
            .is_some_and(|s| !s.is_empty())
    }

    /// Returns `true` when the Library jump button should be displayed for this asset (`WO-030`):
    /// - Always shown when an explicit reply/item anchor (`target_item_id`) exists;
    /// - For thread-only provenance (`target_item_id == None`), only shown when targeting a
    ///   different conversation than the currently active thread (cross-thread switch), hiding
    ///   it on the already-active thread so it never produces a dead/no-op click.
    pub fn should_show_jump_button(
        &self,
        active_thread_id: Option<&str>,
        active_remote_host_id: Option<&str>,
    ) -> bool {
        if !self.is_valid() {
            return false;
        }
        if self.has_item_anchor() {
            return true;
        }
        self.source_host_id.as_deref() != active_remote_host_id
            || active_thread_id != Some(self.source_thread_id.as_str())
    }

    pub fn tooltip_text(&self) -> String {
        let base = if self.has_item_anchor() {
            "跳转到对应会话与最新回复"
        } else {
            "跳转到对应会话"
        };
        match self
            .source_thread_title
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(title) => format!("{base} · {title}"),
            None => base.to_string(),
        }
    }
}

/// One aggregated session file asset shown in the `Library` tab.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionAsset {
    pub key: String,
    pub name: String,
    pub display_path: String,
    pub resolved_path: Option<PathBuf>,
    pub origin: AssetOrigin,
    pub was_referenced: bool,
    pub kind: AssetKind,
    pub inline_excerpt: Option<String>,
    pub image_attachment: Option<ImageAttachment>,
    pub diff_stats: Option<(usize, usize)>,
    pub source: Option<AssetSourceLocation>,
}

impl SessionAsset {
    pub fn is_media(&self) -> bool {
        self.kind.is_media() || self.image_attachment.is_some()
    }

    pub fn view_mode(&self) -> LibraryViewMode {
        if self.image_attachment.is_some() {
            LibraryViewMode::Grid
        } else {
            self.kind.view_mode()
        }
    }

    pub fn display_origin(&self, active_filter: LibraryFilter) -> AssetOrigin {
        if active_filter == LibraryFilter::Referenced && self.was_referenced {
            AssetOrigin::Referenced
        } else {
            self.origin
        }
    }

    pub fn is_workspace_relative(&self) -> bool {
        !self.display_path.is_empty()
            && !Path::new(&self.display_path).is_absolute()
            && !self.display_path.starts_with("attachments/")
    }
}

/// Partitioned Library render model separating media thumbnail grid items from non-media list rows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LibrarySectionLayout<'a> {
    pub media_grid: Vec<&'a SessionAsset>,
    pub file_list: Vec<&'a SessionAsset>,
    pub show_section_headers: bool,
}

impl LibrarySectionLayout<'_> {
    pub fn total_len(&self) -> usize {
        self.media_grid.len() + self.file_list.len()
    }

    pub fn is_empty(&self) -> bool {
        self.media_grid.is_empty() && self.file_list.is_empty()
    }
}

/// Applies the active filter chip & search query, then partitions matching assets into
/// `media_grid` (rendered with thumbnails) and `file_list` (rendered as compact rows).
pub fn partition_library_assets<'a>(
    assets: &'a [SessionAsset],
    filter: LibraryFilter,
    query: &str,
) -> LibrarySectionLayout<'a> {
    let q_lower = query.trim().to_ascii_lowercase();
    let mut media_grid = Vec::new();
    let mut file_list = Vec::new();
    for asset in assets {
        if !filter.matches(asset) {
            continue;
        }
        if !q_lower.is_empty()
            && !asset.name.to_ascii_lowercase().contains(&q_lower)
            && !asset.display_path.to_ascii_lowercase().contains(&q_lower)
        {
            continue;
        }
        match asset.view_mode() {
            LibraryViewMode::Grid => media_grid.push(asset),
            LibraryViewMode::List => file_list.push(asset),
        }
    }
    let show_section_headers = !media_grid.is_empty() && !file_list.is_empty();
    LibrarySectionLayout {
        media_grid,
        file_list,
        show_section_headers,
    }
}

/// Prefetch plan computed for the visible media viewport of the Library tab.
/// Strictly queues only media image assets (`AssetKind::Image` / image attachments) and never
/// triggers background thumbnail or text snippet reads for non-media files.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct MediaThumbPrefetchPlan {
    pub attachments: Vec<(String, ImageAttachment)>,
    pub local_images: Vec<(String, PathBuf)>,
}

pub fn plan_media_thumb_prefetch(
    media_grid: &[&SessionAsset],
    visible_start: usize,
    cached_keys: &BTreeSet<String>,
    in_flight_keys: &BTreeSet<String>,
    is_remote: bool,
) -> MediaThumbPrefetchPlan {
    let mut plan = MediaThumbPrefetchPlan::default();
    if is_remote {
        return plan;
    }
    let window_start = visible_start.saturating_sub(2).min(media_grid.len());
    for asset in media_grid.iter().skip(window_start).take(24) {
        if cached_keys.contains(&asset.key) || in_flight_keys.contains(&asset.key) {
            continue;
        }
        if let Some(ref att) = asset.image_attachment {
            plan.attachments.push((asset.key.clone(), att.clone()));
            continue;
        }
        if asset.kind.supports_image_thumbnail()
            && let Some(ref path) = asset.resolved_path
        {
            plan.local_images.push((asset.key.clone(), path.clone()));
        }
    }
    plan
}

/// Concise secondary metadata text for non-media compact list rows (`类型 · 精简目录`).
pub fn format_file_list_meta(asset: &SessionAsset) -> String {
    let tag = asset.kind.short_type_tag();
    let parent = Path::new(&asset.display_path)
        .parent()
        .and_then(|p| p.to_str())
        .map(str::trim)
        .filter(|p| !p.is_empty() && *p != ".");
    match parent {
        Some(dir) => format!("{tag} · {dir}"),
        None if asset.display_path != asset.name && !asset.display_path.is_empty() => {
            format!("{tag} · {}", asset.display_path)
        }
        None => format!("{tag} · 根目录"),
    }
}

/// Lightweight parsed HTML structural summary used as immediate skeleton fallback when a headless
/// snapshot is uncached, in flight, or unavailable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HtmlSkeletonPreview {
    pub title: String,
    pub headings: Vec<String>,
    pub lines: Vec<String>,
}

/// Parses `<title>`, headings, and clean text lines from raw HTML without allocating a WebView.
pub fn parse_html_skeleton(raw_html: &str, fallback_title: &str) -> HtmlSkeletonPreview {
    let title = extract_html_tag_inner(raw_html, "title")
        .map(|s| decode_basic_html_entities(s.trim()))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| fallback_title.to_string());

    let mut headings = Vec::new();
    for tag in ["h1", "h2", "h3"] {
        if headings.len() >= 3 {
            break;
        }
        if let Some(inner) = extract_html_tag_inner(raw_html, tag) {
            let cleaned = strip_html_tags(&inner);
            let cleaned = cleaned.trim();
            if !cleaned.is_empty() && !headings.iter().any(|h| h == cleaned) {
                headings.push(cleaned.chars().take(64).collect());
            }
        }
    }

    let stripped = strip_script_and_style(raw_html);
    let plain = strip_html_tags(&stripped);
    let mut lines = Vec::new();
    for line in plain.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed == title {
            continue;
        }
        if lines.iter().any(|existing: &String| existing == trimmed) {
            continue;
        }
        lines.push(trimmed.chars().take(120).collect());
        if lines.len() >= 8 {
            break;
        }
    }

    HtmlSkeletonPreview {
        title,
        headings,
        lines,
    }
}

fn extract_html_tag_inner<'a>(html: &'a str, tag: &str) -> Option<&'a str> {
    let lower = html.to_ascii_lowercase();
    let open_pat = format!("<{tag}");
    let start_idx = lower.find(&open_pat)?;
    let after_open = &lower[start_idx + open_pat.len()..];
    let gt_rel = after_open.find('>')?;
    let content_start = start_idx + open_pat.len() + gt_rel + 1;
    let close_pat = format!("</{tag}");
    let close_rel = lower[content_start..].find(&close_pat)?;
    html.get(content_start..content_start + close_rel)
}

fn strip_script_and_style(html: &str) -> String {
    let mut current = html.to_string();
    for tag in ["script", "style", "svg"] {
        loop {
            let lower = current.to_ascii_lowercase();
            let open_pat = format!("<{tag}");
            let Some(start) = lower.find(&open_pat) else {
                break;
            };
            let close_pat = format!("</{tag}>");
            if let Some(end_rel) = lower[start..].find(&close_pat) {
                let end = start + end_rel + close_pat.len();
                current.replace_range(start..end, "\n");
            } else {
                current.truncate(start);
                break;
            }
        }
    }
    current
}

fn strip_html_tags(input: &str) -> String {
    let mut out = String::with_capacity(input.len().min(4096));
    let mut in_tag = false;
    for ch in input.chars() {
        match ch {
            '<' => {
                in_tag = true;
                if !out.ends_with('\n') {
                    out.push('\n');
                }
            }
            '>' => {
                in_tag = false;
            }
            _ if !in_tag => out.push(ch),
            _ => {}
        }
    }
    decode_basic_html_entities(&out)
}

fn decode_basic_html_entities(input: &str) -> String {
    input
        .replace("&nbsp;", " ")
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
}

// ============================================================================
// Cross-platform Cache Dir, HTML Snapshot Keying, Headless Capture & OS Open
// ============================================================================

/// Resolves the system thumbnail cache directory `<cache_root>/gpui-harness-workbench/thumbs`.
pub fn html_thumb_cache_dir() -> PathBuf {
    #[cfg(windows)]
    {
        if let Some(local) = std::env::var_os("LOCALAPPDATA")
            && !local.is_empty()
        {
            return PathBuf::from(local)
                .join("gpui-harness-workbench")
                .join("thumbs");
        }
    }
    #[cfg(target_os = "macos")]
    if let Some(home) = std::env::home_dir() {
        return home.join("Library/Caches/gpui-harness-workbench/thumbs");
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        if let Some(xdg) = std::env::var_os("XDG_CACHE_HOME")
            && !xdg.is_empty()
        {
            return PathBuf::from(xdg)
                .join("gpui-harness-workbench")
                .join("thumbs");
        }
        if let Some(home) = std::env::var_os("HOME")
            && !home.is_empty()
        {
            return PathBuf::from(home)
                .join(".cache")
                .join("gpui-harness-workbench")
                .join("thumbs");
        }
    }
    std::env::temp_dir()
        .join("gpui-harness-workbench")
        .join("thumbs")
}

/// Computes deterministic cache hash from `(path, mtime, len)` for `thumbs/<hash>.png`.
pub fn html_snapshot_cache_key(
    path: &Path,
    mtime_secs: u64,
    mtime_nanos: u32,
    len: u64,
) -> String {
    let normalized = path.to_string_lossy().replace('\\', "/");
    let raw = format!("html-v1|{normalized}|{mtime_secs}.{mtime_nanos:09}|{len}");
    let full = sha256_hex(raw.as_bytes());
    full[..32.min(full.len())].to_string()
}

/// Builds the full `<cache_dir>/<hash>.png` path for a `(path, mtime, len)` tuple.
pub fn html_snapshot_cache_path(
    cache_dir: &Path,
    path: &Path,
    mtime_secs: u64,
    mtime_nanos: u32,
    len: u64,
) -> PathBuf {
    let key = html_snapshot_cache_key(path, mtime_secs, mtime_nanos, len);
    cache_dir.join(format!("{key}.png"))
}

/// Reads `(mtime_secs, mtime_nanos, len)` file metadata fingerprint for cache invalidation.
pub fn file_cache_fingerprint(path: &Path) -> Option<(u64, u32, u64)> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() {
        return None;
    }
    let dur = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .unwrap_or_default();
    Some((dur.as_secs(), dur.subsec_nanos(), meta.len()))
}

/// Converts a local filesystem path into a properly encoded `file:///` URL.
pub fn file_path_to_file_url(path: &Path) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let abs = std::fs::canonicalize(path)
        .map(strip_windows_verbatim_prefix)
        .unwrap_or_else(|_| strip_windows_verbatim_prefix(path.to_path_buf()));
    let raw = abs.to_string_lossy().replace('\\', "/");
    let mut encoded = String::with_capacity(raw.len() + 16);
    if raw.starts_with('/') {
        encoded.push_str("file://");
    } else {
        encoded.push_str("file:///");
    }
    for b in raw.bytes() {
        match b {
            // RFC 3986 unreserved (`A-Z`, `a-z`, `0-9`, `-`, `.`, `_`, `~`) plus path
            // delimiter `/` and drive-letter `:`; percent-encode all other bytes
            // (including spaces, `#`, `?`, `%`, `"`, `<`, `>`, `` ` ``, control chars,
            // and non-ASCII UTF-8 sequences such as Chinese paths).
            b'A'..=b'Z'
            | b'a'..=b'z'
            | b'0'..=b'9'
            | b'-'
            | b'.'
            | b'_'
            | b'~'
            | b'/'
            | b':' => encoded.push(b as char),
            _ => {
                encoded.push('%');
                encoded.push(HEX[(b >> 4) as usize] as char);
                encoded.push(HEX[(b & 0x0F) as usize] as char);
            }
        }
    }
    encoded
}

fn strip_windows_verbatim_prefix(path: PathBuf) -> PathBuf {
    let s = path.to_string_lossy();
    if let Some(stripped) = s.strip_prefix(r"\\?\") {
        PathBuf::from(stripped)
    } else {
        path
    }
}

/// Detects an installed local Edge / Chromium / Chrome executable once per process.
pub fn detect_headless_browser() -> Option<PathBuf> {
    HEADLESS_BROWSER_BIN
        .get_or_init(|| {
            #[cfg(windows)]
            {
                let mut candidates: Vec<PathBuf> = vec![
                    PathBuf::from(r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe"),
                    PathBuf::from(r"C:\Program Files\Microsoft\Edge\Application\msedge.exe"),
                    PathBuf::from(r"C:\Program Files\Google\Chrome\Application\chrome.exe"),
                    PathBuf::from(r"C:\Program Files (x86)\Google\Chrome\Application\chrome.exe"),
                ];
                if let Some(local_app) = std::env::var_os("LOCALAPPDATA") {
                    candidates.push(
                        PathBuf::from(&local_app)
                            .join("Google")
                            .join("Chrome")
                            .join("Application")
                            .join("chrome.exe"),
                    );
                    candidates.push(
                        PathBuf::from(&local_app)
                            .join("Microsoft")
                            .join("Edge")
                            .join("Application")
                            .join("msedge.exe"),
                    );
                }
                for cand in candidates {
                    if cand.is_file() {
                        return Some(cand);
                    }
                }
                find_in_path(&["msedge.exe", "chrome.exe", "chromium.exe"])
            }
            #[cfg(target_os = "macos")]
            {
                let user_apps = std::env::home_dir().map(|home| home.join("Applications"));
                for root in std::iter::once(PathBuf::from("/Applications")).chain(user_apps) {
                    for name in [
                        "Google Chrome",
                        "Microsoft Edge",
                        "Brave Browser",
                        "Chromium",
                    ] {
                        let bin = root.join(format!("{name}.app/Contents/MacOS/{name}"));
                        if bin.is_file() {
                            return Some(bin);
                        }
                    }
                }
                find_in_path(&[
                    "google-chrome",
                    "microsoft-edge",
                    "brave-browser",
                    "chromium",
                    "chromium-browser",
                    "google-chrome-stable",
                    "microsoft-edge-stable",
                    "Google Chrome",
                    "Microsoft Edge",
                    "Brave Browser",
                    "Chromium",
                ])
            }
            #[cfg(not(any(windows, target_os = "macos")))]
            {
                let candidates = [
                    "/usr/bin/chromium",
                    "/usr/bin/chromium-browser",
                    "/usr/bin/google-chrome",
                    "/usr/bin/google-chrome-stable",
                    "/usr/bin/microsoft-edge",
                    "/usr/bin/microsoft-edge-stable",
                    "/snap/bin/chromium",
                ];
                for cand in candidates {
                    let p = PathBuf::from(cand);
                    if p.is_file() {
                        return Some(p);
                    }
                }
                find_in_path(&[
                    "chromium",
                    "chromium-browser",
                    "google-chrome",
                    "google-chrome-stable",
                    "microsoft-edge",
                ])
            }
        })
        .clone()
}

fn find_in_path(names: &[&str]) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        for name in names {
            let cand = dir.join(name);
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    None
}

/// Builds command arguments for capturing a `320×200` static PNG snapshot via headless Chromium/Edge.
pub fn build_headless_screenshot_args(
    headless_flag: &str,
    screenshot_out: &Path,
    profile_dir: &Path,
    file_url: &str,
) -> Vec<String> {
    vec![
        headless_flag.to_string(),
        "--disable-gpu".to_string(),
        "--hide-scrollbars".to_string(),
        "--no-first-run".to_string(),
        "--no-default-browser-check".to_string(),
        "--disable-extensions".to_string(),
        "--disable-background-networking".to_string(),
        "--disable-sync".to_string(),
        "--window-size=320,200".to_string(),
        "--force-device-scale-factor=1".to_string(),
        format!("--user-data-dir={}", profile_dir.display()),
        format!("--screenshot={}", screenshot_out.display()),
        file_url.to_string(),
    ]
}

fn is_valid_png_bytes(bytes: &[u8]) -> bool {
    bytes.len() > PNG_SIGNATURE.len() && bytes.starts_with(PNG_SIGNATURE)
}

/// Background-thread worker: checks disk cache `thumbs/<hash>.png` first (0ms hit), otherwise
/// spawns low-priority headless Edge/Chromium to capture a `320×200` PNG and caches it atomically.
fn load_or_capture_html_snapshot_blocking(
    html_path: &Path,
    force_refresh: bool,
) -> (Option<Vec<u8>>, bool, Option<HtmlSkeletonPreview>) {
    let fallback_title = html_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("index.html");

    let skeleton = std::fs::read(html_path).ok().map(|raw| {
        let slice = &raw[..raw.len().min(MAX_SNIPPET_READ_BYTES * 4)];
        let text = String::from_utf8_lossy(slice);
        parse_html_skeleton(&text, fallback_title)
    });

    let Some((mtime_secs, mtime_nanos, len)) = file_cache_fingerprint(html_path) else {
        return (None, false, skeleton);
    };
    let cache_dir = html_thumb_cache_dir();
    let cache_png = html_snapshot_cache_path(&cache_dir, html_path, mtime_secs, mtime_nanos, len);

    // Fast path: 0ms disk cache hit.
    if !force_refresh
        && cache_png.is_file()
        && let Ok(bytes) = std::fs::read(&cache_png)
        && is_valid_png_bytes(&bytes)
    {
        return (Some(bytes), true, skeleton);
    }

    let Some(browser_bin) = detect_headless_browser() else {
        return (None, false, skeleton);
    };
    if std::fs::create_dir_all(&cache_dir).is_err() {
        return (None, false, skeleton);
    }

    let seq = TMP_CAPTURE_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let tmp_png = cache_dir.join(format!(".tmp-snap-{pid}-{seq}.png"));
    let tmp_profile = std::env::temp_dir().join(format!("wb-html-snap-profile-{pid}-{seq}"));
    let file_url = file_path_to_file_url(html_path);

    let mut captured: Option<Vec<u8>> = None;
    for headless_flag in ["--headless=new", "--headless"] {
        let _ = std::fs::remove_file(&tmp_png);
        let _ = std::fs::create_dir_all(&tmp_profile);
        let args =
            build_headless_screenshot_args(headless_flag, &tmp_png, &tmp_profile, &file_url);
        let mut cmd = std::process::Command::new(&browser_bin);
        cmd.args(&args)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            // CREATE_NO_WINDOW (0x08000000) | BELOW_NORMAL_PRIORITY_CLASS (0x00004000)
            cmd.creation_flags(0x0800_0000 | 0x0000_4000);
        }
        let Ok(mut child) = cmd.spawn() else {
            continue;
        };
        let deadline = Instant::now() + HTML_CAPTURE_TIMEOUT;
        let mut finished = false;
        while Instant::now() < deadline {
            match child.try_wait() {
                Ok(Some(_)) => {
                    finished = true;
                    break;
                }
                Ok(None) => std::thread::sleep(Duration::from_millis(60)),
                Err(_) => break,
            }
        }
        if !finished {
            let _ = child.kill();
            let _ = child.wait();
        }
        if tmp_png.is_file()
            && let Ok(bytes) = std::fs::read(&tmp_png)
            && is_valid_png_bytes(&bytes)
        {
            let _ = std::fs::rename(&tmp_png, &cache_png).or_else(|_| {
                let res = std::fs::write(&cache_png, &bytes);
                let _ = std::fs::remove_file(&tmp_png);
                res
            });
            captured = Some(bytes);
            break;
        }
    }

    let _ = std::fs::remove_file(&tmp_png);
    let _ = std::fs::remove_dir_all(&tmp_profile);
    (captured, false, skeleton)
}

pub enum RevealPlatform {
    Windows,
    MacOs,
    Xdg,
}

/// Pure command spec for revealing a file in the platform's file manager.
pub fn build_reveal_command_spec(path: &Path, platform: RevealPlatform) -> (String, Vec<String>) {
    match platform {
        RevealPlatform::MacOs => (
            "open".into(),
            vec!["-R".into(), path.to_string_lossy().into_owned()],
        ),
        RevealPlatform::Windows => {
            let cleaned = strip_windows_verbatim_prefix(path.to_path_buf());
            let win_path = cleaned.to_string_lossy().replace('/', "\\");
            if win_path.contains(',') {
                // `explorer.exe /select,<path>` splits on literal commas; fall back to opening
                // the directory directly so paths containing commas never fail or mis-target.
                let fallback = if cleaned.is_dir() {
                    win_path
                } else {
                    cleaned
                        .parent()
                        .filter(|p| !p.as_os_str().is_empty())
                        .map(|p| p.to_string_lossy().replace('/', "\\"))
                        .unwrap_or(win_path)
                };
                ("explorer.exe".to_string(), vec![fallback])
            } else {
                (
                    "explorer.exe".to_string(),
                    vec![format!("/select,{win_path}")],
                )
            }
        }
        RevealPlatform::Xdg => {
            let parent = if path.is_dir() {
                path.to_path_buf()
            } else {
                path.parent()
                    .filter(|p| !p.as_os_str().is_empty())
                    .map(Path::to_path_buf)
                    .unwrap_or_else(|| path.to_path_buf())
            };
            (
                "xdg-open".to_string(),
                vec![parent.to_string_lossy().to_string()],
            )
        }
    }
}

/// Opens a local file with the OS default application (zero shell interpolation).
pub fn open_file_in_os(path: &Path) -> Result<(), String> {
    if !path.exists() {
        return Err(format!("文件不存在：{}", path.display()));
    }
    let resolved = std::fs::canonicalize(path)
        .map(strip_windows_verbatim_prefix)
        .unwrap_or_else(|_| path.to_path_buf());
    #[cfg(windows)]
    {
        std::process::Command::new("explorer.exe")
            .arg(&resolved)
            .spawn()
            .map_err(|e| format!("打开文件失败：{e}"))?;
        Ok(())
    }
    #[cfg(not(windows))]
    {
        #[cfg(target_os = "macos")]
        let opener = "open";
        #[cfg(not(target_os = "macos"))]
        let opener = "xdg-open";
        let mut child = std::process::Command::new(opener)
            .arg(&resolved)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .map_err(|e| format!("打开文件失败：{e}"))?;
        std::thread::spawn(move || {
            let _ = child.wait();
        });
        Ok(())
    }
}

/// Selects a local file in Explorer or Finder, or opens its parent with xdg-open.
pub fn reveal_file_in_os(path: &Path) -> Result<(), String> {
    let target = if path.exists() {
        std::fs::canonicalize(path)
            .map(strip_windows_verbatim_prefix)
            .unwrap_or_else(|_| path.to_path_buf())
    } else if let Some(parent) = path.parent().filter(|p| p.exists()) {
        std::fs::canonicalize(parent)
            .map(strip_windows_verbatim_prefix)
            .unwrap_or_else(|_| parent.to_path_buf())
    } else {
        return Err(format!("路径不存在：{}", path.display()));
    };

    let platform = if cfg!(windows) {
        RevealPlatform::Windows
    } else if cfg!(target_os = "macos") {
        RevealPlatform::MacOs
    } else {
        RevealPlatform::Xdg
    };
    let (bin, args) = build_reveal_command_spec(&target, platform);
    #[cfg(windows)]
    {
        std::process::Command::new(bin)
            .args(args)
            .spawn()
            .map_err(|e| format!("打开所在位置失败：{e}"))?;
        Ok(())
    }
    #[cfg(not(windows))]
    {
        let mut child = std::process::Command::new(bin)
            .args(args)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .map_err(|e| format!("打开所在位置失败：{e}"))?;
        std::thread::spawn(move || {
            let _ = child.wait();
        });
        Ok(())
    }
}

// ============================================================================
// Session Asset Aggregation (Produced + Referenced + Media)
// ============================================================================

/// Extracts `@path/to/file.ext` file mentions from user messages and drafts.
pub fn extract_at_file_mentions(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let bytes = text.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'@' {
            let valid_before = i == 0 || bytes[i - 1].is_ascii_whitespace() || bytes[i - 1] == b'(';
            if valid_before {
                let start = i + 1;
                let mut end = start;
                while end < bytes.len() {
                    let ch = text[end..].chars().next().unwrap_or(' ');
                    if ch.is_whitespace()
                        || matches!(
                            ch,
                            '，' | '。'
                                | '；'
                                | '、'
                                | '：'
                                | '！'
                                | '？'
                                | '"'
                                | '\''
                                | '<'
                                | '>'
                                | ')'
                                | ']'
                                | ','
                                | ';'
                                | '`'
                        )
                    {
                        break;
                    }
                    end += ch.len_utf8();
                }
                let raw = text[start..end].trim_end_matches(['.', ':', ')']);
                if looks_like_file_path(raw) && !out.iter().any(|p| p == raw) {
                    out.push(raw.to_string());
                }
                i = end;
                continue;
            }
        }
        i += 1;
    }
    out
}

/// Extracts explicit `file:///...` or backticked file paths with known extensions from text.
fn extract_explicit_file_paths(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    // 1. file:/// links
    let mut from = 0usize;
    while let Some(rel) = text[from..].find("file:///") {
        let start = from + rel + "file:///".len();
        let rest = &text[start..];
        let end = rest
            .find(|c: char| {
                c.is_whitespace() || matches!(c, ')' | ']' | '"' | '\'' | '<' | '>' | '#' | '?')
            })
            .unwrap_or(rest.len());
        let candidate = rest[..end].replace("%20", " ");
        if looks_like_file_path(&candidate) && !out.iter().any(|p| p == &candidate) {
            out.push(candidate);
        }
        from = start + end;
    }
    // 2. Backticked path tokens (`path/to/file.ext`)
    let mut in_tick = false;
    let mut tick_start = 0usize;
    for (idx, ch) in text.char_indices() {
        if ch == '`' {
            if in_tick {
                let token = text[tick_start..idx].trim();
                if token.len() <= 220
                    && !token.contains(' ')
                    && looks_like_file_path(token)
                    && (token.contains('/') || token.contains('\\'))
                    && !out.iter().any(|p| p == token)
                {
                    out.push(token.to_string());
                }
                in_tick = false;
            } else {
                in_tick = true;
                tick_start = idx + 1;
            }
        }
    }
    out
}

fn looks_like_file_path(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > 260
        || trimmed.contains("://")
        || trimmed.starts_with("http")
        || trimmed.starts_with("thread:")
        || trimmed.starts_with("workbench:")
        || trimmed.starts_with("mailto:")
        || trimmed.contains('\n')
        || trimmed.contains('\r')
    {
        return false;
    }
    let Some(ext) = Path::new(trimmed).extension().and_then(|e| e.to_str()) else {
        return false;
    };
    (1..=12).contains(&ext.len()) && ext.chars().all(|c| c.is_ascii_alphanumeric())
}

fn strip_workspace_prefix<'a>(
    abs_norm: &'a str,
    root_trim: &str,
    ignore_ascii_case: bool,
) -> Option<&'a str> {
    let prefix = abs_norm.get(..root_trim.len())?;
    let matches = if ignore_ascii_case {
        prefix.eq_ignore_ascii_case(root_trim)
    } else {
        prefix == root_trim
    };
    if !matches {
        return None;
    }
    abs_norm[root_trim.len()..].strip_prefix('/')
}

fn normalize_asset_path_and_resolve(
    raw: &str,
    workspace_root: Option<&str>,
    is_remote: bool,
) -> Option<(String, String, Option<PathBuf>)> {
    let trimmed = raw
        .trim()
        .trim_matches(['"', '\'', '`'])
        .trim_start_matches("./");
    if trimmed.is_empty() {
        return None;
    }
    let path_obj = Path::new(trimmed);
    let resolved = if is_remote {
        None
    } else if path_obj.is_absolute() {
        Some(path_obj.to_path_buf())
    } else {
        workspace_root
            .filter(|r| !r.trim().is_empty())
            .map(|root| PathBuf::from(root).join(trimmed))
    };

    // Prefer clean workspace-relative display path whenever the path lives inside workspace_root.
    let display_path = if let (Some(root), Some(abs)) = (
        workspace_root.filter(|r| !r.trim().is_empty()),
        resolved.as_ref(),
    ) {
        let root_clean = strip_windows_verbatim_prefix(PathBuf::from(root));
        let root_norm = root_clean.to_string_lossy().replace('\\', "/");
        let root_trim = root_norm.trim_end_matches('/');
        let abs_clean = strip_windows_verbatim_prefix(abs.clone());
        let abs_norm = abs_clean.to_string_lossy().replace('\\', "/");
        if let Some(rel) = strip_workspace_prefix(&abs_norm, root_trim, cfg!(windows)) {
            normalize_workspace_relative_path(Path::new(rel)).unwrap_or_else(|| rel.to_string())
        } else if !path_obj.is_absolute() {
            normalize_workspace_relative_path(Path::new(trimmed))
                .unwrap_or_else(|| trimmed.replace('\\', "/"))
        } else {
            abs_norm
        }
    } else if !path_obj.is_absolute() {
        normalize_workspace_relative_path(Path::new(trimmed))
            .unwrap_or_else(|| trimmed.replace('\\', "/"))
    } else {
        trimmed.replace('\\', "/")
    };

    let key = display_path.to_ascii_lowercase();
    Some((key, display_path, resolved))
}

fn excerpt_from_diff_file(file: &UnifiedDiffFile) -> Option<String> {
    let mut lines = Vec::new();
    for hunk in &file.hunks {
        for line in &hunk.lines {
            if line.kind == workbench_core::model::DiffLineKind::Removed {
                continue;
            }
            lines.push(line.content.clone());
            if lines.len() >= 12 {
                return Some(lines.join("\n"));
            }
        }
    }
    (!lines.is_empty()).then(|| lines.join("\n"))
}

fn diff_file_origin(file: &UnifiedDiffFile) -> AssetOrigin {
    if file.deletions == 0
        && file.additions > 0
        && file
            .hunks
            .first()
            .is_some_and(|h| h.header.starts_with("@@ -0,0"))
    {
        AssetOrigin::Generated
    } else {
        AssetOrigin::Modified
    }
}

/// Resolves the best transcript target index for an item at `item_idx` (`WO-030`):
/// - For a `ToolCall`, prefers the latest completed `AssistantMessage` within the same turn
///   (scanning forward up to the next `UserMessage`), falling back to the `ToolCall` itself
///   when the turn has no completed assistant reply yet or is still streaming.
/// - For `AssistantMessage` / `UserMessage` and other items, anchors directly to `item_idx`.
pub fn resolve_turn_reply_anchor_index(transcript: &[TranscriptItem], item_idx: usize) -> usize {
    if !matches!(transcript.get(item_idx), Some(TranscriptItem::ToolCall(_))) {
        return item_idx;
    }
    let mut latest_reply_idx: Option<usize> = None;
    for (idx, item) in transcript.iter().enumerate().skip(item_idx + 1) {
        match item {
            TranscriptItem::UserMessage { .. } => break,
            TranscriptItem::AssistantMessage {
                content,
                blocks,
                is_streaming: false,
                ..
            } if !content.trim().is_empty() || !blocks.is_empty() => {
                latest_reply_idx = Some(idx);
            }
            _ => {}
        }
    }
    latest_reply_idx.unwrap_or(item_idx)
}

/// Provenance tier used to pick the most authoritative latest source anchor (`WO-030`).
/// Higher-tier provenance always supersedes lower-tier provenance; within the same tier,
/// later chronological occurrences supersede earlier ones.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum AssetSourcePriority {
    /// Thread-only provenance (e.g. `turn_changes` snapshot with no matching transcript item).
    ThreadOnly = 0,
    /// Explicit read/reference mention (user `@mention`, `ReadResult`, read tool, assistant code mention).
    ReferencedMention = 1,
    /// Assistant message text or command output mentioning a media/HTML path (no direct write tool).
    TextOrCommandMention = 2,
    /// Confirmed file write/edit tool (`ToolPayload::Diff` or succeeded `ToolCategory::Edit` tool).
    DirectWriteTool = 3,
}

/// Extracts file path candidates from a tool call's `summary` and `detail`, also recognizing
/// plain path summaries without backticks (e.g. `"src/app.rs"` or `"reports/latest.html"`).
fn extract_tool_file_paths(summary: &str, detail: &str) -> Vec<String> {
    let mut out = Vec::new();
    let trimmed_summary = summary.trim().trim_matches(['"', '\'', '`']);
    if !trimmed_summary.contains(' ') && looks_like_file_path(trimmed_summary) {
        out.push(trimmed_summary.to_string());
    }
    for cand in extract_explicit_file_paths(summary)
        .into_iter()
        .chain(extract_explicit_file_paths(detail))
    {
        if !out.iter().any(|existing| existing == &cand) {
            out.push(cand);
        }
    }
    out
}

/// Automatically aggregates all produced and referenced file assets in the current session.
pub fn collect_session_assets(
    store: &workbench_core::model::WorkbenchStore,
    workspace_root: Option<&str>,
) -> Vec<SessionAsset> {
    let is_remote = store.active_remote_thread.is_some();
    let remote_meta = store.active_remote_thread.as_ref().map(|r| {
        (
            r.host_id.clone(),
            r.shared_workspace_id.clone(),
            r.summary.title.clone(),
        )
    });
    let mut order: Vec<String> = Vec::new();
    let mut map: BTreeMap<String, SessionAsset> = BTreeMap::new();
    let mut best_sources: BTreeMap<String, (AssetSourcePriority, AssetSourceLocation)> =
        BTreeMap::new();

    let mut upsert = |raw_path: &str,
                      origin: AssetOrigin,
                      was_referenced: bool,
                      excerpt: Option<String>,
                      diff_stats: Option<(usize, usize)>,
                      image_attachment: Option<ImageAttachment>,
                      source: Option<(AssetSourcePriority, AssetSourceLocation)>| {
        let Some((key, display_path, resolved_path)) =
            normalize_asset_path_and_resolve(raw_path, workspace_root, is_remote)
        else {
            return;
        };
        if let Some((priority, src)) = source
            && src.is_valid()
        {
            match best_sources.get(&key) {
                Some((existing_prio, _)) if *existing_prio > priority => {}
                _ => {
                    best_sources.insert(key.clone(), (priority, src));
                }
            }
        }
        let name = Path::new(&display_path)
            .file_name()
            .and_then(|n| n.to_str())
            .map(str::to_string)
            .unwrap_or_else(|| display_path.clone());
        let kind = if image_attachment.is_some() {
            AssetKind::Image
        } else {
            AssetKind::from_path(&display_path)
        };

        if let Some(existing) = map.get_mut(&key) {
            if origin > existing.origin {
                existing.origin = origin;
            }
            existing.was_referenced |= was_referenced;
            if existing.inline_excerpt.is_none() && excerpt.is_some() {
                existing.inline_excerpt = excerpt;
            }
            if diff_stats.is_some() {
                existing.diff_stats = diff_stats;
            }
            if existing.image_attachment.is_none() && image_attachment.is_some() {
                existing.image_attachment = image_attachment;
                existing.kind = AssetKind::Image;
            }
        } else {
            order.push(key.clone());
            map.insert(
                key.clone(),
                SessionAsset {
                    key,
                    name,
                    display_path,
                    resolved_path,
                    origin,
                    was_referenced,
                    kind,
                    inline_excerpt: excerpt,
                    image_attachment,
                    diff_stats,
                    source: None,
                },
            );
        }
    };

    if let Some(thread) = store.active_display_thread() {
        let source_thread_id = thread.id.clone();
        let source_host_id = remote_meta.as_ref().map(|(h, _, _)| h.clone());
        let source_shared_workspace_id = remote_meta.as_ref().map(|(_, ws, _)| ws.clone());
        let source_thread_title = (!thread.title.trim().is_empty())
            .then(|| thread.title.clone())
            .or_else(|| {
                remote_meta
                    .as_ref()
                    .map(|(_, _, t)| t.clone())
                    .filter(|t| !t.trim().is_empty())
            });

        let thread_only_source = AssetSourceLocation {
            source_thread_id: source_thread_id.clone(),
            source_host_id: source_host_id.clone(),
            source_shared_workspace_id: source_shared_workspace_id.clone(),
            source_thread_title: source_thread_title.clone(),
            target_item_id: None,
            target_item_seq: None,
        };

        // 1. Confirmed turn/diff file changes (highest-signal produced files).
        //    Attach honest thread-level provenance first; step 2 upgrades to exact item/seq
        //    whenever a matching transcript entry exists.
        for file in thread.confirmed_file_changes() {
            upsert(
                &file.path,
                diff_file_origin(&file),
                false,
                excerpt_from_diff_file(&file),
                Some((file.additions, file.deletions)),
                None,
                Some((AssetSourcePriority::ThreadOnly, thread_only_source.clone())),
            );
        }

        let make_source_for_slice =
            |items: &[TranscriptItem],
             item_idx: usize,
             is_resident_page: bool|
             -> Option<AssetSourceLocation> {
                let target_idx = resolve_turn_reply_anchor_index(items, item_idx);
                let target_item = items.get(target_idx)?;
                let target_item_id = target_item.id().to_string();
                let target_item_seq = if is_resident_page && !is_remote {
                    store
                        .active_thread_item_seqs
                        .get(&target_item_id)
                        .copied()
                        .or_else(|| {
                            thread
                                .earliest_loaded_seq
                                .map(|base| base.saturating_add(target_idx as i64))
                        })
                        .or_else(|| (!store.persistence_backed).then_some((target_idx as i64) + 1))
                } else {
                    None
                };
                Some(AssetSourceLocation {
                    source_thread_id: source_thread_id.clone(),
                    source_host_id: source_host_id.clone(),
                    source_shared_workspace_id: source_shared_workspace_id.clone(),
                    source_thread_title: source_thread_title.clone(),
                    target_item_id: Some(target_item_id),
                    target_item_seq,
                })
            };

        // 2. Chronological transcript scan: archived in-memory pages (oldest -> newest)
        //    followed by resident `thread.transcript`.
        let slices = thread
            .archived_history_pages
            .iter()
            .map(|page| (page.as_slice(), false))
            .chain(std::iter::once((thread.transcript.as_slice(), true)));

        for (items, is_resident_page) in slices {
            for (item_idx, item) in items.iter().enumerate() {
                let item_source = make_source_for_slice(items, item_idx, is_resident_page);
                let with_prio = |prio: AssetSourcePriority| {
                    item_source.clone().map(|src| (prio, src))
                };
                match item {
                    TranscriptItem::UserMessage {
                        content, images, ..
                    } => {
                        for mention in extract_at_file_mentions(content) {
                            upsert(
                                &mention,
                                AssetOrigin::Referenced,
                                true,
                                None,
                                None,
                                None,
                                with_prio(AssetSourcePriority::ReferencedMention),
                            );
                        }
                        for att in images {
                            let rel = format!("attachments/{}", att.display_name());
                            upsert(
                                &rel,
                                AssetOrigin::Referenced,
                                true,
                                None,
                                None,
                                Some(att.clone()),
                                with_prio(AssetSourcePriority::ReferencedMention),
                            );
                        }
                    }
                    TranscriptItem::ToolCall(rec) => match &rec.payload {
                        ToolPayload::Diff { files } if rec.status.is_succeeded() => {
                            for file in files {
                                if file.confirmed {
                                    upsert(
                                        &file.path,
                                        diff_file_origin(file),
                                        false,
                                        excerpt_from_diff_file(file),
                                        Some((file.additions, file.deletions)),
                                        None,
                                        with_prio(AssetSourcePriority::DirectWriteTool),
                                    );
                                }
                            }
                        }
                        ToolPayload::ReadResult { path, preview, .. } => {
                            let excerpt = (!preview.trim().is_empty()).then(|| preview.clone());
                            upsert(
                                path,
                                AssetOrigin::Referenced,
                                true,
                                excerpt,
                                None,
                                None,
                                with_prio(AssetSourcePriority::ReferencedMention),
                            );
                        }
                        ToolPayload::Text { detail } => {
                            let is_edit =
                                rec.category == ToolCategory::Edit && rec.status.is_succeeded();
                            let is_read = rec.category == ToolCategory::Read;
                            if let Some(art_path) = extract_markdown_artifact_path(rec) {
                                let (orig, prio) = if is_edit {
                                    (AssetOrigin::Generated, AssetSourcePriority::DirectWriteTool)
                                } else {
                                    (
                                        AssetOrigin::Referenced,
                                        AssetSourcePriority::ReferencedMention,
                                    )
                                };
                                upsert(
                                    &art_path,
                                    orig,
                                    !is_edit,
                                    None,
                                    None,
                                    None,
                                    with_prio(prio),
                                );
                            }
                            if is_edit || is_read {
                                for cand in extract_tool_file_paths(&rec.summary, detail) {
                                    let (orig, prio) = if is_edit {
                                        let lower = rec.tool_name.to_ascii_lowercase();
                                        let o = if lower.contains("write")
                                            || lower.contains("create")
                                            || lower.contains("new")
                                        {
                                            AssetOrigin::Generated
                                        } else {
                                            AssetOrigin::Modified
                                        };
                                        (o, AssetSourcePriority::DirectWriteTool)
                                    } else {
                                        (
                                            AssetOrigin::Referenced,
                                            AssetSourcePriority::ReferencedMention,
                                        )
                                    };
                                    upsert(
                                        &cand,
                                        orig,
                                        is_read,
                                        None,
                                        None,
                                        None,
                                        with_prio(prio),
                                    );
                                }
                            }
                        }
                        ToolPayload::Command { output, .. } if rec.status.is_succeeded() => {
                            for cand in extract_explicit_file_paths(output) {
                                let kind = AssetKind::from_path(&cand);
                                if kind == AssetKind::Html || kind.is_media() {
                                    upsert(
                                        &cand,
                                        AssetOrigin::Generated,
                                        false,
                                        None,
                                        None,
                                        None,
                                        with_prio(AssetSourcePriority::TextOrCommandMention),
                                    );
                                }
                            }
                        }
                        _ => {}
                    },
                    TranscriptItem::AssistantMessage { content, .. } => {
                        for cand in extract_explicit_file_paths(content) {
                            let kind = AssetKind::from_path(&cand);
                            let exists_locally = !is_remote
                                && normalize_asset_path_and_resolve(&cand, workspace_root, false)
                                    .and_then(|(_, _, p)| p)
                                    .is_some_and(|p| p.is_file());
                            if exists_locally || kind == AssetKind::Html || kind.is_media() {
                                let (origin, prio) = if kind == AssetKind::Html || kind.is_media() {
                                    (
                                        AssetOrigin::Generated,
                                        AssetSourcePriority::TextOrCommandMention,
                                    )
                                } else {
                                    (
                                        AssetOrigin::Referenced,
                                        AssetSourcePriority::ReferencedMention,
                                    )
                                };
                                upsert(
                                    &cand,
                                    origin,
                                    origin == AssetOrigin::Referenced,
                                    None,
                                    None,
                                    None,
                                    with_prio(prio),
                                );
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    // 3. Active composer draft `@` mentions & image attachments (unsent -> no transcript anchor).
    let draft_key = store.active_composer_draft_key();
    for mention in extract_at_file_mentions(store.draft_for(draft_key.as_deref())) {
        upsert(&mention, AssetOrigin::Referenced, true, None, None, None, None);
    }
    for att in store.draft_images_for(draft_key.as_deref()) {
        let rel = format!("attachments/{}", att.display_name());
        upsert(
            &rel,
            AssetOrigin::Referenced,
            true,
            None,
            None,
            Some(att.clone()),
            None,
        );
    }

    let mut assets: Vec<SessionAsset> = order
        .into_iter()
        .filter_map(|key| {
            let mut asset = map.remove(&key)?;
            asset.source = best_sources.remove(&key).map(|(_, src)| src);
            Some(asset)
        })
        .collect();
    // Surface media assets first, then produced files, then referenced files.
    assets.sort_by_key(|a| {
        let visual_rank = match a.kind {
            AssetKind::Image => 0u8,
            AssetKind::Video => 1,
            AssetKind::Audio => 2,
            AssetKind::Html => 3,
            AssetKind::Code => 4,
            AssetKind::Document => 5,
            AssetKind::Other => 6,
        };
        let origin_rank = match a.origin {
            AssetOrigin::Generated => 0u8,
            AssetOrigin::Modified => 1,
            AssetOrigin::Referenced => 2,
        };
        (origin_rank, visual_rank)
    });
    assets
}

// ============================================================================
// Library Async Cache State & Full-Window Darkroom Lightbox
// ============================================================================

#[derive(Clone)]
pub struct CachedThumbEntry {
    pub fingerprint: Option<(u64, u32, u64)>,
    pub image: Option<Arc<Image>>,
    pub html_skeleton: Option<HtmlSkeletonPreview>,
    pub cache_hit: bool,
    pub failed: bool,
    pub owns_gpu_asset: bool,
}

/// Interactive state for the v7.2 right panel (`Library` + `上下文`), owned as a GPUI `Entity`
/// inside [`RightPanelFilesState`] so interactions and async snapshot loads work cleanly within
/// `right_panel/{mod.rs, files.rs}` without touching `layout/*`.
#[derive(Default)]
pub struct LibraryPanelState {
    pub active_tab: RightPanelV7Tab,
    pub synced_core_tab: Option<RightPanelTab>,
    pub filter: LibraryFilter,
    pub query: String,
    pub selected_asset_key: Option<String>,
    pub visible_start: usize,
    pub scroll: gpui::ScrollHandle,
    pub html_detail_key: Option<String>,
    pub last_thread_key: Option<String>,
    pub dismissed_context_keys: BTreeMap<String, BTreeSet<String>>,
    pub thumb_cache: BTreeMap<String, CachedThumbEntry>,
    pub in_flight_thumbs: BTreeSet<String>,
    pub active_html_captures: usize,
    pub tasks: BTreeMap<String, Task<()>>,
}

impl LibraryPanelState {
    pub fn resolve_v7_tab(&self, core_tab: RightPanelTab) -> RightPanelV7Tab {
        match self.synced_core_tab {
            None => self.active_tab,
            Some(prev) if prev == core_tab => self.active_tab,
            Some(_) => RightPanelV7Tab::from_core_tab(core_tab),
        }
    }

    pub fn evict_gpu_images(&mut self, cx: &mut App) {
        for entry in self.thumb_cache.values_mut() {
            if entry.owns_gpu_asset
                && let Some(img) = entry.image.take()
            {
                img.remove_asset(cx);
            }
        }
        self.thumb_cache.clear();
        self.in_flight_thumbs.clear();
        self.active_html_captures = 0;
        self.tasks.clear();
        self.html_detail_key = None;
        self.selected_asset_key = None;
    }

    pub fn is_context_dismissed(&self, thread_scope: &str, item_key: &str) -> bool {
        self.dismissed_context_keys
            .get(thread_scope)
            .is_some_and(|set| set.contains(item_key))
    }

    pub fn dismiss_context_item(&mut self, thread_scope: String, item_key: String) {
        self.dismissed_context_keys
            .entry(thread_scope)
            .or_default()
            .insert(item_key);
    }

    pub fn schedule_image_thumb_load(
        &mut self,
        asset_key: String,
        path: PathBuf,
        shell: WeakEntity<WorkbenchShell>,
        cx: &mut Context<Self>,
    ) {
        if self.in_flight_thumbs.contains(&asset_key) {
            return;
        }
        let fp = file_cache_fingerprint(&path);
        if let Some(existing) = self.thumb_cache.get(&asset_key)
            && existing.fingerprint == fp
            && (existing.image.is_some() || existing.failed)
        {
            return;
        }
        self.in_flight_thumbs.insert(asset_key.clone());
        let task_key = format!("img:{asset_key}");
        let key_cb = asset_key.clone();
        let task = cx.spawn(async move |weak, cx| {
            let loaded = cx
                .background_executor()
                .spawn(async move {
                    let fp = file_cache_fingerprint(&path);
                    let fmt = AssetKind::image_format_for_path(&path)?;
                    let max_bytes = if fmt == ImageFormat::Svg {
                        MAX_SVG_PREVIEW_BYTES
                    } else {
                        MAX_IMAGE_ATTACHMENT_BYTES
                    };
                    let meta_len = std::fs::metadata(&path).ok()?.len() as usize;
                    if meta_len == 0 || meta_len > max_bytes {
                        return Some((fp, None));
                    }
                    let bytes = std::fs::read(&path).ok()?;
                    let img = Arc::new(Image::from_bytes(fmt, bytes));
                    Some((fp, Some(img)))
                })
                .await;

            let _ = weak.update(cx, |this, cx| {
                this.in_flight_thumbs.remove(&key_cb);
                this.tasks.remove(&format!("img:{key_cb}"));
                let (fp, image) = match loaded {
                    Some((fp, img)) => (fp, img),
                    None => (None, None),
                };
                if let Some(prev) = this.thumb_cache.remove(&key_cb)
                    && prev.owns_gpu_asset
                    && let Some(old_img) = prev.image
                {
                    old_img.remove_asset(cx);
                }
                let failed = image.is_none();
                this.thumb_cache.insert(
                    key_cb,
                    CachedThumbEntry {
                        fingerprint: fp,
                        image,
                        html_skeleton: None,
                        cache_hit: false,
                        failed,
                        owns_gpu_asset: true,
                    },
                );
                cx.notify();
            });
            let _ = shell.update(cx, |_, cx| cx.notify());
        });
        self.tasks.insert(task_key, task);
    }

    pub fn schedule_html_snapshot_load(
        &mut self,
        asset_key: String,
        path: PathBuf,
        force_refresh: bool,
        shell: WeakEntity<WorkbenchShell>,
        cx: &mut Context<Self>,
    ) {
        if self.in_flight_thumbs.contains(&asset_key) {
            return;
        }
        let fp = file_cache_fingerprint(&path);
        if !force_refresh
            && let Some(existing) = self.thumb_cache.get(&asset_key)
            && existing.fingerprint == fp
            && (existing.image.is_some() || existing.failed)
        {
            return;
        }
        if self.active_html_captures >= MAX_CONCURRENT_HTML_CAPTURES {
            return;
        }
        self.in_flight_thumbs.insert(asset_key.clone());
        self.active_html_captures += 1;
        let task_key = format!("html:{asset_key}");
        let key_cb = asset_key.clone();
        let task = cx.spawn(async move |weak, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    let fp = file_cache_fingerprint(&path);
                    let (png_bytes, cache_hit, skeleton) =
                        load_or_capture_html_snapshot_blocking(&path, force_refresh);
                    let image = png_bytes.map(|b| Arc::new(Image::from_bytes(ImageFormat::Png, b)));
                    (fp, image, cache_hit, skeleton)
                })
                .await;

            let _ = weak.update(cx, |this, cx| {
                this.in_flight_thumbs.remove(&key_cb);
                this.active_html_captures = this.active_html_captures.saturating_sub(1);
                this.tasks.remove(&format!("html:{key_cb}"));
                let (fp, image, cache_hit, skeleton) = result;
                if let Some(prev) = this.thumb_cache.remove(&key_cb)
                    && prev.owns_gpu_asset
                    && let Some(old_img) = prev.image
                {
                    old_img.remove_asset(cx);
                }
                let failed = image.is_none();
                this.thumb_cache.insert(
                    key_cb,
                    CachedThumbEntry {
                        fingerprint: fp,
                        image,
                        html_skeleton: skeleton,
                        cache_hit,
                        failed,
                        owns_gpu_asset: true,
                    },
                );
                cx.notify();
            });
            let _ = shell.update(cx, |_, cx| cx.notify());
        });
        self.tasks.insert(task_key, task);
    }
}

/// Full-window darkroom lightbox for `Library` media assets (`PNG/JPG/WebP/GIF/SVG`).
#[derive(Default)]
pub struct LibraryLightbox {
    open: bool,
    source_attachment_id: Option<String>,
    title: String,
    display_path: String,
    resolved_path: Option<PathBuf>,
    image: Option<Arc<Image>>,
    owns_image_asset: bool,
    loading: bool,
    zoom: usize,
    pan: Point<Pixels>,
    drag: Option<Point<Pixels>>,
    focus: Option<FocusHandle>,
    restore_focus: Option<gpui::WeakFocusHandle>,
    load_task: Option<Task<()>>,
}

impl LibraryLightbox {
    pub fn is_open(&self) -> bool {
        self.open
    }

    pub fn open_draft_attachment(
        &mut self,
        attachment_id: String,
        title: String,
        display_path: String,
        resolved_path: Option<PathBuf>,
        fallback_image: Option<Arc<Image>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_path(title, display_path, resolved_path, fallback_image, window, cx);
        self.source_attachment_id = Some(attachment_id);
        cx.notify();
    }

    pub fn close_if_attachment_id(&mut self, attachment_id: &str, cx: &mut Context<Self>) {
        if self.open && self.source_attachment_id.as_deref() == Some(attachment_id) {
            self.close(cx);
        }
    }

    pub fn open_path(
        &mut self,
        title: String,
        display_path: String,
        resolved_path: Option<PathBuf>,
        fallback_image: Option<Arc<Image>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.owns_image_asset
            && let Some(old) = self.image.take()
        {
            old.remove_asset(cx);
        }
        self.image = None;
        self.owns_image_asset = false;
        self.open = true;
        self.source_attachment_id = None;
        self.title = title;
        self.display_path = display_path;
        self.resolved_path = resolved_path.clone();
        self.zoom = 0;
        self.pan = Default::default();
        self.drag = None;
        if self.restore_focus.is_none() {
            self.restore_focus = window.focused(cx).map(|h| h.downgrade());
        }
        let focus = self.focus.get_or_insert_with(|| cx.focus_handle()).clone();
        window.focus(&focus, cx);

        if let Some(path) = resolved_path {
            self.loading = true;
            self.image = fallback_image;
            self.owns_image_asset = false;
            self.load_task = Some(cx.spawn(async move |weak, cx| {
                let loaded = cx
                    .background_executor()
                    .spawn(async move {
                        let fmt = AssetKind::image_format_for_path(&path)?;
                        let max_bytes = if fmt == ImageFormat::Svg {
                            MAX_SVG_PREVIEW_BYTES
                        } else {
                            MAX_IMAGE_ATTACHMENT_BYTES
                        };
                        let len = std::fs::metadata(&path).ok()?.len() as usize;
                        if len == 0 || len > max_bytes {
                            return None;
                        }
                        let bytes = std::fs::read(&path).ok()?;
                        Some(Arc::new(Image::from_bytes(fmt, bytes)))
                    })
                    .await;
                let _ = weak.update(cx, |view, cx| {
                    view.loading = false;
                    view.load_task = None;
                    if let Some(img) = loaded {
                        let prev_owned = view.owns_image_asset;
                        if let Some(old) = view.image.replace(img)
                            && prev_owned
                        {
                            old.remove_asset(cx);
                        }
                        view.owns_image_asset = true;
                    }
                    cx.notify();
                });
            }));
        } else {
            self.loading = false;
            self.image = fallback_image;
            self.owns_image_asset = false;
            self.load_task = None;
        }
        cx.notify();
    }

    pub fn close(&mut self, cx: &mut Context<Self>) {
        self.open = false;
        self.source_attachment_id = None;
        self.restore_focus = None;
        self.loading = false;
        self.load_task = None;
        self.drag = None;
        if let Some(img) = self.image.take()
            && self.owns_image_asset
        {
            img.remove_asset(cx);
        }
        self.owns_image_asset = false;
        cx.notify();
    }

    /// Closes the lightbox and restores focus to the control that was focused before opening
    /// (`005` / F1+D5). Returns `true` if a live `WeakFocusHandle` was restored.
    pub fn close_and_restore_focus(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let prior = self.restore_focus.take();
        self.close(cx);
        if let Some(handle) = prior.and_then(|w| w.upgrade()) {
            handle.focus(window, cx);
            true
        } else {
            false
        }
    }

    fn set_zoom(&mut self, zoom: usize, cx: &mut Context<Self>) {
        if self.zoom != zoom || self.pan != Default::default() {
            self.zoom = zoom;
            self.pan = Default::default();
            cx.notify();
        }
    }
}

impl Render for LibraryLightbox {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if !self.open {
            return div().absolute().into_any_element();
        }
        let Some(focus) = self.focus.as_ref() else {
            return div().absolute().into_any_element();
        };
        let theme = cx.global::<GpuiTheme>().clone();
        let viewport = window.viewport_size();
        let vw = f32::from(viewport.width).max(320.);
        let vh = f32::from(viewport.height).max(240.);
        let factor = [1.0_f32, 1.35, 1.8, 2.4][self.zoom.min(3)];
        let box_w = ((vw - 96.).max(200.)) * factor;
        let box_h = ((vh - 140.).max(160.)) * factor;
        let open_path = self.resolved_path.clone();
        let reveal_path = self.resolved_path.clone();

        let overlay = div()
            .id("library-darkroom-lightbox")
            .track_focus(focus)
            .occlude()
            .relative()
            .w(viewport.width)
            .h(viewport.height)
            .overflow_hidden()
            .bg(gpui::rgba(0x07080be8))
            .on_key_down(cx.listener(|view, ev: &gpui::KeyDownEvent, window, cx| {
                cx.stop_propagation();
                match ev.keystroke.key.as_str() {
                    "escape" => {
                        let _ = view.close_and_restore_focus(window, cx);
                    }
                    "0" => view.set_zoom(0, cx),
                    "+" | "=" => view.set_zoom((view.zoom + 1).min(3), cx),
                    "-" => view.set_zoom(view.zoom.saturating_sub(1), cx),
                    _ => {}
                }
            }))
            .on_scroll(cx.listener(|view, ev: &gpui::ScrollEvent, _, cx| {
                cx.stop_propagation();
                let dy = ev.delta.pixel_delta(px(20.)).y;
                if dy > px(0.) {
                    view.set_zoom((view.zoom + 1).min(3), cx);
                } else if dy < px(0.) {
                    view.set_zoom(view.zoom.saturating_sub(1), cx);
                }
            }))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|view, e: &gpui::MouseDownEvent, _, cx| {
                    view.drag = Some(e.position - view.pan);
                    cx.stop_propagation();
                }),
            )
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|view, _, _, _| view.drag = None),
            )
            .on_mouse_move(cx.listener(move |view, e: &gpui::MouseMoveEvent, _, cx| {
                if e.pressed_button != Some(MouseButton::Left) {
                    view.drag = None;
                    return;
                }
                if let Some(from) = view.drag {
                    let mut pan = e.position - from;
                    let dx = px(((box_w - vw) / 2. + 48.).max(0.));
                    let dy = px(((box_h - vh) / 2. + 64.).max(0.));
                    pan.x = pan.x.clamp(-dx, dx);
                    pan.y = pan.y.clamp(-dy, dy);
                    if pan != view.pan {
                        view.pan = pan;
                        cx.notify();
                    }
                }
            }))
            .when_some(self.image.clone(), |el, image| {
                el.child(
                    img(image)
                        .absolute()
                        .left(px((vw - box_w) / 2.) + self.pan.x)
                        .top(px((vh - box_h) / 2. + 24.) + self.pan.y)
                        .w(px(box_w))
                        .h(px(box_h))
                        .object_fit(ObjectFit::Contain),
                )
            })
            .when(self.image.is_none(), |el| {
                el.child(
                    div()
                        .absolute()
                        .top(px(vh / 2.))
                        .w_full()
                        .flex()
                        .justify_center()
                        .text_size(theme.fonts.ui_sm())
                        .text_color(gpui::rgb(0xededef))
                        .child(if self.loading {
                            "正在异步解码原图…"
                        } else {
                            "图片文件缺失或暂不支持解码"
                        }),
                )
            })
            // Floating darkroom toolbar
            .child(
                div()
                    .absolute()
                    .top(px(16.))
                    .left(px(20.))
                    .right(px(20.))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(10.))
                    .child(
                        div()
                            .max_w(px(360.))
                            .px(px(12.))
                            .py(px(7.))
                            .rounded(px(10.))
                            .bg(theme.raised)
                            .border_1()
                            .border_color(theme.line_strong)
                            .shadow(theme.sh_floating.clone())
                            .flex()
                            .flex_col()
                            .gap(px(2.))
                            .child(
                                div()
                                    .text_size(theme.fonts.caption())
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(theme.text)
                                    .truncate()
                                    .child(self.title.clone()),
                            )
                            .child(
                                div()
                                    .font(theme.fonts.mono_font.clone())
                                    .text_size(theme.fonts.micro_label())
                                    .text_color(theme.text_faint)
                                    .truncate()
                                    .child(self.display_path.clone()),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(4.))
                            .bg(theme.raised)
                            .border_1()
                            .border_color(theme.line_strong)
                            .rounded(px(10.))
                            .p(px(4.))
                            .shadow(theme.sh_floating.clone())
                            .text_size(theme.fonts.meta())
                            .text_color(theme.text)
                            .children(["适配", "135%", "180%", "240%"].into_iter().enumerate().map(
                                |(i, label)| {
                                    div()
                                        .id(("lib-lightbox-zoom", i))
                                        .cursor_pointer()
                                        .rounded(px(6.))
                                        .px(px(8.))
                                        .py(px(5.))
                                        .when(i == self.zoom, |el| el.bg(theme.active))
                                        .hover(|s| s.bg(theme.hover))
                                        .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                            cx.stop_propagation()
                                        })
                                        .on_click(cx.listener(move |view, _, _, cx| {
                                            cx.stop_propagation();
                                            view.set_zoom(i, cx);
                                        }))
                                        .child(label)
                                },
                            ))
                            .when_some(open_path, |bar, path| {
                                bar.child(
                                    div()
                                        .id("lib-lightbox-open-os")
                                        .cursor_pointer()
                                        .rounded(px(6.))
                                        .px(px(8.))
                                        .py(px(5.))
                                        .hover(|s| s.bg(theme.hover))
                                        .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                            cx.stop_propagation()
                                        })
                                        .on_click(move |_, _, cx| {
                                            cx.stop_propagation();
                                            let _ = open_file_in_os(&path);
                                        })
                                        .child("直接打开"),
                                )
                            })
                            .when_some(reveal_path, |bar, path| {
                                bar.child(
                                    div()
                                        .id("lib-lightbox-reveal-os")
                                        .cursor_pointer()
                                        .rounded(px(6.))
                                        .px(px(8.))
                                        .py(px(5.))
                                        .hover(|s| s.bg(theme.hover))
                                        .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                            cx.stop_propagation()
                                        })
                                        .on_click(move |_, _, cx| {
                                            cx.stop_propagation();
                                            let _ = reveal_file_in_os(&path);
                                        })
                                        .child("所在位置"),
                                )
                            })
                            .child(
                                div()
                                    .id("lib-lightbox-close")
                                    .cursor_pointer()
                                    .rounded(px(6.))
                                    .px(px(8.))
                                    .py(px(5.))
                                    .hover(|s| s.bg(theme.hover))
                                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                        cx.stop_propagation()
                                    })
                                    .on_click(cx.listener(|view, _, window, cx| {
                                        cx.stop_propagation();
                                        let _ = view.close_and_restore_focus(window, cx);
                                    }))
                                    .child("关闭 · Esc"),
                            ),
                    ),
            );

        gpui::deferred(
            gpui::anchored()
                .position(gpui::point(px(0.), px(0.)))
                .child(overlay),
        )
        .with_priority(5)
        .into_any_element()
    }
}

// ============================================================================
// V3-17 CachedFilePreview & RightPanelFilesState (100% API-compatible)
// ============================================================================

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

/// Message shown in the right-panel Library tab when remote `read_files` grant is denied (`WO-119C-2`).
pub const REMOTE_FILES_PERMISSION_DENIED_MESSAGE: &str = "当前远端授权未开放文件浏览";

/// Returns `true` when an RPC error message indicates `403 permission_denied` / missing capability.
pub fn is_permission_denied_message(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    lower.contains("403")
        || lower.contains("permission_denied")
        || lower.contains("allow_read_files")
        || lower.contains("allow_read_diff")
}

/// Sanitized metadata for an actively previewed remote read-only file (`WO-119C-2`).
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(not(test), allow(dead_code))]
pub struct RemoteFilePreviewMeta {
    pub host_id: String,
    pub shared_workspace_id: String,
    pub relative_path: String,
    pub content: String,
    pub total_bytes: u64,
    pub truncated: bool,
    pub is_binary: bool,
}

/// Strictly `(host_id, shared_workspace_id)`-isolated state for remote read-only file browsing
/// and preview (`WO-119C-2`).
///
/// Switching host, switching workspace, returning to local mode, or revoking peer access clears
/// every cached directory listing and preview immediately so remote data never bleeds across hosts.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RemoteFileBrowserState {
    pub scope: Option<(String, String)>,
    pub current_dir: String,
    pub loaded_dirs: BTreeMap<String, Vec<workbench_core::peer::RemoteDirEntry>>,
    pub loading_dir: Option<String>,
    pub dir_error: Option<String>,
    pub permission_denied: bool,
    pub selected_file_path: Option<String>,
    pub preview_loading_path: Option<String>,
    pub preview_error: Option<String>,
    pub preview_file: Option<RemoteFilePreviewMeta>,
}

impl RemoteFileBrowserState {
    /// Clears all directory listings, preview state, and errors immediately.
    pub fn clear(&mut self) {
        self.scope = None;
        self.current_dir.clear();
        self.loaded_dirs.clear();
        self.loading_dir = None;
        self.dir_error = None;
        self.permission_denied = false;
        self.clear_preview();
    }

    /// Clears only the active remote file preview while keeping cached directory listings.
    pub fn clear_preview(&mut self) {
        self.selected_file_path = None;
        self.preview_loading_path = None;
        self.preview_error = None;
        self.preview_file = None;
    }

    /// Synchronizes the active `(host_id, shared_workspace_id)` scope.
    /// Returns `true` and immediately evicts all cached entries & preview whenever the scope changes.
    pub fn sync_scope(&mut self, next_scope: Option<(String, String)>) -> bool {
        let normalized = next_scope.and_then(|(h, sw)| {
            let h = h.trim().to_string();
            let sw = sw.trim().to_string();
            (!h.is_empty() && !sw.is_empty()).then_some((h, sw))
        });
        if self.scope == normalized {
            return false;
        }
        self.clear();
        self.scope = normalized;
        true
    }

    /// Evicts all remote file browser state if currently bound to `host_id` (e.g. on revoke/unpair).
    pub fn clear_if_host(&mut self, host_id: &str) -> bool {
        if self.scope.as_ref().is_some_and(|(h, _)| h == host_id) {
            self.clear();
            true
        } else {
            false
        }
    }

    pub fn matches_scope(&self, host_id: &str, shared_workspace_id: &str) -> bool {
        self.scope
            .as_ref()
            .is_some_and(|(h, sw)| h == host_id && sw == shared_workspace_id)
    }

    pub fn apply_dir_loaded(
        &mut self,
        host_id: &str,
        shared_workspace_id: &str,
        relative_path: String,
        entries: Vec<workbench_core::peer::RemoteDirEntry>,
    ) -> bool {
        if !self.matches_scope(host_id, shared_workspace_id) {
            return false;
        }
        if self.loading_dir.as_deref() == Some(relative_path.as_str()) {
            self.loading_dir = None;
        }
        self.dir_error = None;
        self.permission_denied = false;
        self.current_dir = relative_path.clone();
        self.loaded_dirs.insert(relative_path, entries);
        true
    }

    #[allow(clippy::too_many_arguments)]
    pub fn apply_file_loaded(
        &mut self,
        host_id: &str,
        shared_workspace_id: &str,
        relative_path: String,
        content: String,
        total_bytes: u64,
        truncated: bool,
        is_binary: bool,
    ) -> bool {
        if !self.matches_scope(host_id, shared_workspace_id) {
            return false;
        }
        self.preview_loading_path = None;
        self.preview_error = None;
        self.selected_file_path = Some(relative_path.clone());
        self.preview_file = Some(RemoteFilePreviewMeta {
            host_id: host_id.to_string(),
            shared_workspace_id: shared_workspace_id.to_string(),
            relative_path,
            content,
            total_bytes,
            truncated,
            is_binary,
        });
        true
    }

    pub fn apply_dir_error(
        &mut self,
        host_id: &str,
        shared_workspace_id: &str,
        message: &str,
    ) -> bool {
        if !self.matches_scope(host_id, shared_workspace_id) {
            return false;
        }
        self.loading_dir = None;
        if is_permission_denied_message(message) {
            self.permission_denied = true;
            self.dir_error = Some(REMOTE_FILES_PERMISSION_DENIED_MESSAGE.to_string());
            self.loaded_dirs.clear();
            self.clear_preview();
        } else {
            self.dir_error = Some(message.to_string());
        }
        true
    }

    pub fn apply_file_error(
        &mut self,
        host_id: &str,
        shared_workspace_id: &str,
        message: &str,
    ) -> bool {
        if !self.matches_scope(host_id, shared_workspace_id) {
            return false;
        }
        self.preview_loading_path = None;
        self.preview_file = None;
        if is_permission_denied_message(message) {
            self.permission_denied = true;
            self.preview_error = Some(REMOTE_FILES_PERMISSION_DENIED_MESSAGE.to_string());
        } else {
            self.preview_error = Some(message.to_string());
        }
        true
    }

    pub fn parent_dir(&self) -> Option<String> {
        if self.current_dir.is_empty() {
            return None;
        }
        match self.current_dir.rsplit_once('/') {
            Some((parent, _)) => Some(parent.to_string()),
            None => Some(String::new()),
        }
    }

    pub fn current_entries(&self) -> &[workbench_core::peer::RemoteDirEntry] {
        self.loaded_dirs
            .get(&self.current_dir)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }
}

/// Controller state for the right panel owned by [`WorkbenchShell`].
pub struct RightPanelFilesState {
    pub(crate) panel: super::PanelState,
    pub library: Entity<LibraryPanelState>,
    pub lightbox: Entity<LibraryLightbox>,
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
    pub remote_files: RemoteFileBrowserState,
    pub remote_preview: Option<CachedFilePreview>,
}

impl RightPanelFilesState {
    pub fn new(cx: &mut App) -> Self {
        let tree_state = cx.new(|cx| TreeState::new(cx));
        let library = cx.new(|_| LibraryPanelState::default());
        let lightbox = cx.new(|_| LibraryLightbox::default());
        Self {
            tree_state,
            library,
            lightbox,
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
            remote_files: RemoteFileBrowserState::default(),
            remote_preview: None,
        }
    }

    /// Synchronizes remote file browser scope; immediately drops cached remote entries and
    /// `TextViewState` preview when switching host, workspace, or returning to local (`WO-119C-2`).
    pub fn sync_remote_scope(&mut self, next_scope: Option<(String, String)>) -> bool {
        if self.remote_files.sync_scope(next_scope) {
            self.remote_preview = None;
            true
        } else {
            false
        }
    }

    /// Drops the active remote file preview and its cached `Entity<TextViewState>`.
    pub fn clear_remote_preview(&mut self) {
        self.remote_files.clear_preview();
        self.remote_preview = None;
    }

    /// Immediately clears remote file browser & preview caches if currently bound to `host_id`.
    pub fn clear_remote_for_host(&mut self, host_id: &str) -> bool {
        if self.remote_files.clear_if_host(host_id) {
            self.remote_preview = None;
            true
        } else {
            false
        }
    }

    /// Applies a remote `read_file` response strictly when `(host_id, shared_workspace_id)`
    /// matches the currently active remote scope.
    #[allow(clippy::too_many_arguments)]
    pub fn apply_remote_file_preview(
        &mut self,
        host_id: &str,
        shared_workspace_id: &str,
        relative_path: String,
        content: String,
        total_bytes: u64,
        truncated: bool,
        is_binary: bool,
        cx: &mut App,
    ) -> bool {
        if !self.remote_files.apply_file_loaded(
            host_id,
            shared_workspace_id,
            relative_path.clone(),
            content.clone(),
            total_bytes,
            truncated,
            is_binary,
        ) {
            return false;
        }
        let doc = FilePreviewDocument::from_remote_preview(
            relative_path,
            content,
            total_bytes,
            truncated,
            is_binary,
        );
        self.remote_preview = Some(CachedFilePreview::from_document(doc, cx));
        true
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
        self.clear_remote_preview();
    }

    /// Resets directory tree, preview, and thumbnail GPU caches when switching local workspace
    /// or activating a remote host thread (`next_root = None`).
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
        self.library.update(cx, |lib, cx| {
            lib.evict_gpu_images(cx);
        });
        self.lightbox.update(cx, |lb, cx| {
            lb.close(cx);
        });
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

    #[allow(dead_code)]
    pub fn root_skipped_ignored_dirs(&self) -> usize {
        self.loaded_dirs
            .get("")
            .map_or(0, |listing| listing.skipped_ignored_dirs)
    }

    #[allow(dead_code)]
    pub fn root_truncated(&self) -> bool {
        self.loaded_dirs
            .get("")
            .is_some_and(|listing| listing.truncated)
    }
}

// ============================================================================
// Library Tab UI Renderer (2-Col 16:10 Grid + Compact List + Inline Previews)
// ============================================================================

pub struct LibraryTabRenderProps<'a> {
    pub store: &'a workbench_core::model::WorkbenchStore,
    pub is_remote: bool,
    pub remote_host_label: Option<&'a str>,
    pub workspace_path: Option<&'a str>,
    pub panel_width: f32,
    pub files: &'a RightPanelFilesState,
    pub library_search_input: &'a Entity<gpui_component::input::InputState>,
    pub shell: WeakEntity<WorkbenchShell>,
}

/// Backward-compatible wrapper signature kept intact for any direct callers.
#[allow(dead_code)]
pub struct FilesTabRenderProps<'a> {
    pub is_remote: bool,
    pub remote_host_label: Option<&'a str>,
    pub workspace_name: Option<&'a str>,
    pub workspace_path: Option<&'a str>,
    pub files: &'a RightPanelFilesState,
    pub shell: WeakEntity<WorkbenchShell>,
}

#[allow(dead_code)]
pub fn render_files_tab(
    theme: &GpuiTheme,
    props: FilesTabRenderProps<'_>,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    if props.is_remote {
        return render_remote_blocked_state(theme, props.remote_host_label).into_any_element();
    }
    let has_preview_area = props.files.preview.is_some()
        || props.files.preview_loading_path.is_some()
        || props.files.preview_error.is_some();
    if has_preview_area {
        return render_file_preview_pane(theme, props.files, props.workspace_path, cx)
            .into_any_element();
    }
    render_no_workspace_state(theme).into_any_element()
}

/// Renders the `Library` tab (`WO-051` / `WO-017`):
/// - Media assets (`PNG/JPG/WebP/GIF/SVG/音视频`) always render in a 2-column 16:10 thumbnail
///   grid with async decoding and full-window `LibraryLightbox` preview;
/// - Non-media files (`代码 / 文档 / HTML / 其他`) always render in a compact, thumbnail-free
///   single-column list without background thumbnail or text snippet preloading;
/// - Filter chips (`全部 / 已产生 / 已引用 / 媒体 / 文件`) and inline search keep both sections
///   consistent and hide empty sections automatically.
pub fn render_library_tab(
    theme: &GpuiTheme,
    props: LibraryTabRenderProps<'_>,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    let library_entity = props.files.library.clone();
    let lightbox_entity = props.files.lightbox.clone();
    let thread_scope = props
        .store
        .active_display_thread()
        .map(|t| t.id.clone())
        .unwrap_or_else(|| "__draft__".to_string());

    // 1. If a read-only file preview is open (local or remote), render the full-height preview pane
    //    with `← 返回` navigation.
    if props.is_remote {
        let has_remote_preview = props.files.remote_preview.is_some()
            || props.files.remote_files.preview_loading_path.is_some()
            || props.files.remote_files.preview_error.is_some();
        if has_remote_preview {
            return div()
                .id("right-panel-remote-library-preview-wrap")
                .size_full()
                .p(px(12.))
                .flex()
                .flex_col()
                .child(render_remote_file_preview_pane(
                    theme,
                    props.files,
                    props.remote_host_label,
                    cx,
                ))
                .into_any_element();
        }
    } else {
        let has_preview_area = props.files.preview.is_some()
            || props.files.preview_loading_path.is_some()
            || props.files.preview_error.is_some();
        if has_preview_area {
            return div()
                .id("right-panel-library-preview-wrap")
                .size_full()
                .p(px(12.))
                .flex()
                .flex_col()
                .child(render_file_preview_pane(
                    theme,
                    props.files,
                    props.workspace_path,
                    cx,
                ))
                .into_any_element();
        }
    }

    let all_assets = collect_session_assets(props.store, props.workspace_path);

    // Snapshot state from LibraryPanelState without mutating during render.
    let (
        active_filter,
        query,
        selected_asset_key,
        stored_visible_start,
        scroll_handle,
        html_detail_key,
        last_thread_key,
    ) = {
        let lib = library_entity.read(cx);
        (
            lib.filter,
            lib.query.clone(),
            lib.selected_asset_key.clone(),
            lib.visible_start,
            lib.scroll.clone(),
            lib.html_detail_key.clone(),
            lib.last_thread_key.clone(),
        )
    };
    // Exact 16:10 thumbnail height for the media grid derived from panel width.
    let inner_w = (props.panel_width - 32.0).max(240.0);
    let col_w = ((inner_w - 10.0) / 2.0).max(112.0);
    let thumb_h = (col_w * 10.0 / 16.0).round().clamp(72.0, 156.0);
    // Compute viewport-driven `visible_start` for the media grid from actual scroll offset so
    // scrolling past item 24 advances the lazy 24-item media thumbnail prefetch window.
    let scroll_y = (-f32::from(scroll_handle.offset().y)).max(0.0);
    let est_media_row_h = thumb_h + 62.0;
    let visible_start = ((scroll_y / est_media_row_h).floor() as usize).saturating_mul(2);
    if visible_start != stored_visible_start {
        let lib_sync = library_entity.clone();
        cx.defer(move |cx| {
            lib_sync.update(cx, |lib, _| {
                lib.visible_start = visible_start;
            });
        });
    }

    // Reset thread-scoped inline HTML detail & selection when active thread changes.
    if last_thread_key.as_deref() != Some(thread_scope.as_str()) {
        let lib_for_defer = library_entity.clone();
        let next_scope = thread_scope.clone();
        cx.defer(move |cx| {
            lib_for_defer.update(cx, |lib, cx| {
                lib.last_thread_key = Some(next_scope);
                lib.html_detail_key = None;
                lib.selected_asset_key = None;
                cx.notify();
            });
        });
    }

    // 2. Inline HTML static-snapshot detail view (opened on-demand when clicking an HTML list row).
    if let Some(ref detail_key) = html_detail_key
        && let Some(asset) = all_assets.iter().find(|a| &a.key == detail_key)
    {
        return render_html_detail_view(
            theme,
            asset,
            &library_entity,
            props.is_remote,
            props.shell.clone(),
            cx,
        )
        .into_any_element();
    }

    let layout = partition_library_assets(&all_assets, active_filter, &query);

    // Schedule lazy non-blocking thumbnail loads ONLY for visible media assets (max 24/batch).
    // Non-media files (code/docs/HTML/other) never trigger background thumbnail or snippet reads.
    // Remote sessions strictly skip ALL local disk reads including attachment thumbnails.
    if !props.is_remote {
        let lib_snap = library_entity.read(cx);
        let cached_keys: BTreeSet<String> = lib_snap.thumb_cache.keys().cloned().collect();
        let prefetch = plan_media_thumb_prefetch(
            &layout.media_grid,
            visible_start,
            &cached_keys,
            &lib_snap.in_flight_thumbs,
            props.is_remote,
        );
        let mut to_load_images: Vec<(String, PathBuf)> = Vec::new();
        let mut to_load_attachments: Vec<(String, ImageAttachment)> = Vec::new();
        for item in prefetch.attachments {
            to_load_attachments.push(item);
        }
        for item in prefetch.local_images {
            to_load_images.push(item);
        }
        let _ = lib_snap;

        if !to_load_images.is_empty() || !to_load_attachments.is_empty() {
            let lib_for_defer = library_entity.clone();
            let shell_for_defer = props.shell.clone();
            cx.defer(move |cx| {
                if !to_load_attachments.is_empty() {
                    let lib_att = lib_for_defer.clone();
                    let _ = shell_for_defer.update(cx, |shell_this, cx| {
                        let resolved: Vec<(String, Option<Arc<Image>>)> = to_load_attachments
                            .into_iter()
                            .map(|(k, att)| (k, shell_this.ensure_thread_thumbnail(&att)))
                            .collect();
                        lib_att.update(cx, |lib, cx| {
                            for (k, image) in resolved {
                                let ok = image.is_some();
                                lib.thumb_cache.insert(
                                    k,
                                    CachedThumbEntry {
                                        fingerprint: None,
                                        image,
                                        html_skeleton: None,
                                        cache_hit: ok,
                                        failed: !ok,
                                        owns_gpu_asset: false,
                                    },
                                );
                            }
                            cx.notify();
                        });
                        cx.notify();
                    });
                }
                if !to_load_images.is_empty() {
                    lib_for_defer.update(cx, |lib, cx| {
                        for (k, p) in to_load_images {
                            lib.schedule_image_thumb_load(k, p, shell_for_defer.clone(), cx);
                        }
                    });
                }
            });
        }
    }

    // Sticky top header: `会话文件` + `shown / total` + inline search + 5 semantic filter chips.
    let has_library_query = !query.trim().is_empty();
    let header_bar = div()
        .id("library-head")
        .flex_shrink_0()
        .px(px(16.))
        .pt(px(14.))
        .pb(px(12.))
        .border_b_1()
        .border_color(theme.line)
        .bg(theme.panel)
        .flex()
        .flex_col()
        .gap(px(10.))
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(8.))
                .child(
                    div()
                        .text_size(theme.fonts.ui_sm())
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(theme.text)
                        .child("会话文件"),
                )
                .child(
                    div()
                        .font(theme.fonts.mono_font.clone())
                        .font_features(theme.tabular_nums())
                        .text_size(theme.fonts.meta())
                        .text_color(theme.text_faint)
                        .child(format!("{} / {}", layout.total_len(), all_assets.len())),
                ),
        )
        .child(
            div()
                .id("library-search-box")
                .h(px(32.))
                .px(px(8.))
                .rounded(theme.r_control)
                .bg(theme.inset)
                .border_1()
                .border_color(theme.line)
                .flex()
                .items_center()
                .gap(px(6.))
                .child(
                    svg()
                        .path(IconName::Search.path())
                        .size(px(13.))
                        .flex_shrink_0()
                        .text_color(theme.text_faint),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .child(
                            gpui_component::input::Input::new(props.library_search_input)
                                .appearance(false)
                                .bordered(false)
                                .text_size(theme.fonts.caption())
                                .text_color(theme.text),
                        ),
                )
                .when(has_library_query, |row| {
                    let lib_clear = library_entity.clone();
                    row.child(
                        div()
                            .id("btn-clear-library-search")
                            .size(px(20.))
                            .rounded(theme.r_chip)
                            .cursor_pointer()
                            .hover(|s| s.bg(theme.hover))
                            .flex()
                            .items_center()
                            .justify_center()
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.library_search_input.update(cx, |inp, cx| {
                                    inp.set_value("", window, cx);
                                });
                                lib_clear.update(cx, |lib, cx| {
                                    lib.query.clear();
                                    lib.visible_start = 0;
                                    cx.notify();
                                });
                                cx.notify();
                            }))
                            .child(
                                svg()
                                    .path(IconName::X.path())
                                    .size(px(11.))
                                    .text_color(theme.text_faint),
                            ),
                    )
                }),
        )
        .child(
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap(px(4.))
                .children(LibraryFilter::ALL.into_iter().enumerate().map(|(ix, f)| {
                    let active = f == active_filter;
                    let lib_click = library_entity.clone();
                    div()
                        .id(("btn-library-filter", ix))
                        .h(px(26.))
                        .px(px(8.))
                        .rounded(px(7.))
                        .border_1()
                        .border_color(if active {
                            theme.brand.opacity(0.38)
                        } else {
                            theme.line
                        })
                        .bg(if active {
                            theme.brand.opacity(0.14)
                        } else {
                            theme.panel.opacity(0.0)
                        })
                        .cursor_pointer()
                        .hover(|s| s.bg(theme.hover).text_color(theme.text))
                        .active(|s| s.bg(theme.active))
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_size(theme.fonts.meta())
                        .font_weight(if active {
                            gpui::FontWeight::SEMIBOLD
                        } else {
                            gpui::FontWeight::NORMAL
                        })
                        .text_color(if active {
                            theme.brand
                        } else {
                            theme.text_muted
                        })
                        .on_click(cx.listener(move |_, _, _, cx| {
                            lib_click.update(cx, |lib, cx| {
                                lib.filter = f;
                                lib.visible_start = 0;
                                cx.notify();
                            });
                            cx.notify();
                        }))
                        .child(f.label())
                })),
        );

    // Snapshot cached media thumbnails into owned values so `cx` is not borrowed across listeners.
    let media_thumb_snapshots: Vec<(Option<CachedThumbEntry>, bool)> = {
        let lib_read = library_entity.read(cx);
        layout
            .media_grid
            .iter()
            .map(|asset| {
                (
                    lib_read.thumb_cache.get(&asset.key).cloned(),
                    lib_read.in_flight_thumbs.contains(&asset.key),
                )
            })
            .collect()
    };

    let active_jump_scope = (
        props.store.active_display_thread().map(|t| t.id.as_str()),
        props
            .store
            .active_remote_thread
            .as_ref()
            .map(|r| r.host_id.as_str()),
    );

    let body_content: gpui::AnyElement = if layout.is_empty() {
        render_library_empty_state(
            theme,
            all_assets.is_empty(),
            has_library_query,
            active_filter,
            props.is_remote,
        )
        .into_any_element()
    } else {
        let mut sections: Vec<gpui::AnyElement> = Vec::new();

        // Section 1: Media assets -> 2-column thumbnail grid.
        if !layout.media_grid.is_empty() {
            let mut grid_rows = Vec::new();
            for (row_ix, chunk) in layout.media_grid.chunks(2).enumerate() {
                let left_idx = row_ix * 2;
                let (ref left_thumb, left_loading) = media_thumb_snapshots[left_idx];
                let left_selected = selected_asset_key.as_deref() == Some(chunk[0].key.as_str());
                let left_tile = render_media_grid_card(
                    theme,
                    chunk[0],
                    left_idx,
                    active_filter,
                    thumb_h,
                    left_thumb.as_ref(),
                    left_loading,
                    left_selected,
                    &library_entity,
                    &lightbox_entity,
                    props.is_remote,
                    active_jump_scope,
                    props.shell.clone(),
                    cx,
                );
                let right_tile = if let Some(right_asset) = chunk.get(1) {
                    let right_idx = left_idx + 1;
                    let (ref right_thumb, right_loading) = media_thumb_snapshots[right_idx];
                    let right_selected =
                        selected_asset_key.as_deref() == Some(right_asset.key.as_str());
                    render_media_grid_card(
                        theme,
                        right_asset,
                        right_idx,
                        active_filter,
                        thumb_h,
                        right_thumb.as_ref(),
                        right_loading,
                        right_selected,
                        &library_entity,
                        &lightbox_entity,
                        props.is_remote,
                        active_jump_scope,
                        props.shell.clone(),
                        cx,
                    )
                    .into_any_element()
                } else {
                    div().flex_1().min_w(px(0.)).into_any_element()
                };
                grid_rows.push(
                    div()
                        .id(("library-grid-row", row_ix))
                        .w_full()
                        .flex()
                        .flex_row()
                        .gap(px(10.))
                        .child(left_tile)
                        .child(right_tile),
                );
            }
            sections.push(
                div()
                    .id("library-media-section")
                    .w_full()
                    .flex()
                    .flex_col()
                    .gap(px(8.))
                    .when(layout.show_section_headers, |sec| {
                        sec.child(render_library_section_header(
                            theme,
                            "library-section-header-media",
                            IconName::Palette,
                            theme.brand,
                            "媒体",
                            layout.media_grid.len(),
                        ))
                    })
                    .child(
                        div()
                            .id("library-asset-grid")
                            .w_full()
                            .flex()
                            .flex_col()
                            .gap(px(10.))
                            .children(grid_rows),
                    )
                    .into_any_element(),
            );
        }

        // Section 2: Non-media files -> compact single-column list (no thumbnails).
        if !layout.file_list.is_empty() {
            sections.push(
                div()
                    .id("library-files-section")
                    .w_full()
                    .flex()
                    .flex_col()
                    .gap(px(6.))
                    .when(layout.show_section_headers, |sec| {
                        sec.child(render_library_section_header(
                            theme,
                            "library-section-header-files",
                            IconName::FileText,
                            theme.text_muted,
                            "文件",
                            layout.file_list.len(),
                        ))
                    })
                    .child(
                        div()
                            .id("library-asset-list")
                            .w_full()
                            .flex()
                            .flex_col()
                            .gap(px(2.))
                            .children(layout.file_list.iter().enumerate().map(|(ix, asset)| {
                                let is_selected =
                                    selected_asset_key.as_deref() == Some(asset.key.as_str());
                                render_file_list_row(
                                    theme,
                                    asset,
                                    ix,
                                    active_filter,
                                    is_selected,
                                    &library_entity,
                                    &lightbox_entity,
                                    props.is_remote,
                                    active_jump_scope,
                                    cx,
                                )
                            })),
                    )
                    .into_any_element(),
            );
        }

        div()
            .id("library-sections-container")
            .w_full()
            .flex()
            .flex_col()
            .gap(px(14.))
            .children(sections)
            .into_any_element()
    };

    div()
        .id("right-panel-library-tab")
        .size_full()
        .flex()
        .flex_col()
        .overflow_hidden()
        .child(header_bar)
        .child(
            div()
                .id("library-assets-scroll")
                .flex_1()
                .min_h(px(0.))
                .overflow_y_scroll()
                .track_scroll(&scroll_handle)
                .px(px(16.))
                .py(px(12.))
                .flex()
                .flex_col()
                .gap(px(12.))
                .when(props.is_remote, |col| {
                    col.child(render_remote_file_browser_section(
                        theme,
                        props.files,
                        props.remote_host_label,
                        cx,
                    ))
                })
                .when(!props.is_remote || !layout.is_empty(), |col| {
                    col.child(body_content)
                }),
        )
        .into_any_element()
}

fn render_library_section_header(
    theme: &GpuiTheme,
    id: &'static str,
    icon: IconName,
    icon_color: Hsla,
    title: &'static str,
    count: usize,
) -> impl IntoElement {
    div()
        .id(id)
        .w_full()
        .pb(px(4.))
        .border_b_1()
        .border_color(theme.line)
        .flex()
        .items_center()
        .justify_between()
        .gap(px(6.))
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(5.))
                .child(
                    svg()
                        .path(icon.path())
                        .size(px(13.))
                        .text_color(icon_color),
                )
                .child(
                    div()
                        .text_size(theme.fonts.meta())
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(theme.text_muted)
                        .child(title),
                ),
        )
        .child(
            div()
                .font(theme.fonts.mono_font.clone())
                .font_features(theme.tabular_nums())
                .text_size(theme.fonts.micro_label())
                .text_color(theme.text_faint)
                .child(format!("{count} 项")),
        )
}

#[allow(clippy::too_many_arguments)]
fn render_media_grid_card(
    theme: &GpuiTheme,
    asset: &SessionAsset,
    ix: usize,
    active_filter: LibraryFilter,
    thumb_h: f32,
    thumb_entry: Option<&CachedThumbEntry>,
    is_loading: bool,
    is_selected: bool,
    library_entity: &Entity<LibraryPanelState>,
    lightbox_entity: &Entity<LibraryLightbox>,
    is_remote: bool,
    active_jump_scope: (Option<&str>, Option<&str>),
    shell: WeakEntity<WorkbenchShell>,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement + use<> {
    let origin = asset.display_origin(active_filter);

    let preview_surface = render_media_thumbnail_surface(
        theme,
        asset,
        thumb_h,
        thumb_entry,
        is_loading,
    );

    let click_asset = asset.clone();
    let click_thumb_img = thumb_entry.and_then(|e| e.image.clone());
    let click_lib = library_entity.clone();
    let click_lb = lightbox_entity.clone();
    let click_shell = shell;

    div()
        .id(("library-grid-card", ix))
        .flex_1()
        .min_w(px(0.))
        .rounded(px(10.))
        .bg(theme.panel)
        .border_1()
        .border_color(if is_selected {
            theme.brand.opacity(0.6)
        } else {
            theme.line
        })
        .shadow(theme.sh_xs.clone())
        .overflow_hidden()
        .hover(|s| s.border_color(theme.line_strong))
        .flex()
        .flex_col()
        // 16:10 media thumbnail preview button
        .child(
            div()
                .id(("library-tile-preview", ix))
                .relative()
                .w_full()
                .h(px(thumb_h))
                .bg(theme.inset)
                .border_b_1()
                .border_color(theme.line)
                .overflow_hidden()
                .cursor_pointer()
                .on_click(cx.listener(move |this, _, window, cx| {
                    let sel_key = click_asset.key.clone();
                    click_lib.update(cx, |lib, cx| {
                        lib.selected_asset_key = Some(sel_key);
                        cx.notify();
                    });
                    open_library_asset_preview(
                        this,
                        &click_asset,
                        click_thumb_img.clone(),
                        &click_lib,
                        &click_lb,
                        is_remote,
                        click_shell.clone(),
                        window,
                        cx,
                    );
                }))
                .child(preview_surface),
        )
        // Compact card footer: filename + status pill + Direct Open / Reveal in Folder
        .child(
            div()
                .px(px(8.))
                .pt(px(6.))
                .pb(px(5.))
                .flex()
                .flex_col()
                .gap(px(3.))
                .child(
                    div()
                        .text_size(theme.fonts.meta())
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(theme.text)
                        .truncate()
                        .child(asset.name.clone()),
                )
                .child(
                    div()
                        .h(px(24.))
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(4.))
                        .child(render_origin_badge(theme, origin))
                        .child(render_asset_quick_actions(
                            theme,
                            asset,
                            ix,
                            "grid",
                            is_remote,
                            active_jump_scope,
                            cx,
                        )),
                ),
        )
}

#[allow(clippy::too_many_arguments)]
fn render_file_list_row(
    theme: &GpuiTheme,
    asset: &SessionAsset,
    ix: usize,
    active_filter: LibraryFilter,
    is_selected: bool,
    library_entity: &Entity<LibraryPanelState>,
    lightbox_entity: &Entity<LibraryLightbox>,
    is_remote: bool,
    active_jump_scope: (Option<&str>, Option<&str>),
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement + use<> {
    let origin = asset.display_origin(active_filter);
    let icon_color = match asset.kind {
        AssetKind::Image | AssetKind::Video | AssetKind::Audio => theme.brand,
        AssetKind::Html => theme.caution,
        AssetKind::Code => theme.signal(SignalPriority::Running).ink,
        AssetKind::Document | AssetKind::Other => theme.text_muted,
    };
    let meta_line = format_file_list_meta(asset);
    let diff_stats = asset.diff_stats;
    let click_asset = asset.clone();
    let click_lib = library_entity.clone();
    let click_lb = lightbox_entity.clone();
    let weak_shell = cx.weak_entity();

    div()
        .id(("library-list-row", ix))
        .w_full()
        .px(px(6.))
        .py(px(5.))
        .rounded(theme.r_control)
        .border_1()
        .border_color(if is_selected {
            theme.brand.opacity(0.35)
        } else {
            theme.panel.opacity(0.0)
        })
        .bg(if is_selected {
            theme.active
        } else {
            theme.panel.opacity(0.0)
        })
        .hover(|s| s.bg(theme.hover))
        .flex()
        .items_center()
        .gap(px(8.))
        .child(
            div()
                .id(("library-list-open", ix))
                .flex_1()
                .min_w(px(0.))
                .cursor_pointer()
                .flex()
                .items_center()
                .gap(px(8.))
                .on_click(cx.listener(move |this, _, window, cx| {
                    let sel_key = click_asset.key.clone();
                    click_lib.update(cx, |lib, cx| {
                        lib.selected_asset_key = Some(sel_key);
                        cx.notify();
                    });
                    open_library_asset_preview(
                        this,
                        &click_asset,
                        None,
                        &click_lib,
                        &click_lb,
                        is_remote,
                        weak_shell.clone(),
                        window,
                        cx,
                    );
                }))
                .child(
                    div()
                        .w(px(26.))
                        .h(px(26.))
                        .flex_shrink_0()
                        .rounded(px(6.))
                        .bg(theme.inset)
                        .border_1()
                        .border_color(theme.line)
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(
                            svg()
                                .path(asset.kind.icon_name().path())
                                .size(px(14.))
                                .text_color(icon_color),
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
                                .flex()
                                .items_center()
                                .gap(px(5.))
                                .child(
                                    div()
                                        .min_w(px(0.))
                                        .text_size(theme.fonts.caption())
                                        .font_weight(gpui::FontWeight::MEDIUM)
                                        .text_color(theme.text)
                                        .truncate()
                                        .child(asset.name.clone()),
                                )
                                .child(render_origin_badge(theme, origin))
                                .when_some(diff_stats, |row, (add, del)| {
                                    row.child(
                                        div()
                                            .flex_shrink_0()
                                            .font(theme.fonts.mono_font.clone())
                                            .font_features(theme.tabular_nums())
                                            .text_size(theme.fonts.micro_label())
                                            .text_color(theme.text_faint)
                                            .child(format!("+{add} -{del}")),
                                    )
                                }),
                        )
                        .child(
                            div()
                                .font(theme.fonts.mono_font.clone())
                                .text_size(theme.fonts.micro_label())
                                .text_color(theme.text_faint)
                                .truncate()
                                .child(meta_line),
                        ),
                ),
        )
        .child(render_asset_quick_actions(
            theme,
            asset,
            ix,
            "list",
            is_remote,
            active_jump_scope,
            cx,
        ))
}

fn render_media_thumbnail_surface(
    theme: &GpuiTheme,
    asset: &SessionAsset,
    thumb_h: f32,
    thumb_entry: Option<&CachedThumbEntry>,
    is_loading: bool,
) -> gpui::AnyElement {
    let ext_badge = asset
        .resolved_path
        .as_ref()
        .and_then(|p| p.extension())
        .and_then(|e| e.to_str())
        .or_else(|| {
            Path::new(&asset.display_path)
                .extension()
                .and_then(|e| e.to_str())
        })
        .map(|s| s.to_ascii_uppercase())
        .unwrap_or_else(|| match asset.kind {
            AssetKind::Video => "VIDEO".to_string(),
            AssetKind::Audio => "AUDIO".to_string(),
            _ => "IMG".to_string(),
        });

    if asset.kind == AssetKind::Image
        && let Some(image) = thumb_entry.and_then(|e| e.image.clone())
    {
        return div()
            .relative()
            .size_full()
            .child(
                img(image)
                    .w_full()
                    .h(px(thumb_h))
                    .object_fit(ObjectFit::Cover),
            )
            .child(render_corner_badge(theme, ext_badge))
            .into_any_element();
    }

    let placeholder_label = match asset.kind {
        AssetKind::Image => {
            if is_loading {
                "异步解码中…"
            } else {
                "媒体预览"
            }
        }
        AssetKind::Video => "视频资产",
        AssetKind::Audio => "音频资产",
        _ => "媒体预览",
    };

    div()
        .relative()
        .size_full()
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .gap(px(5.))
        .child(
            svg()
                .path(IconName::Palette.path())
                .size(px(18.))
                .text_color(theme.brand.opacity(0.8)),
        )
        .child(
            div()
                .text_size(theme.fonts.engine_badge())
                .text_color(theme.text_faint)
                .child(placeholder_label),
        )
        .child(render_corner_badge(theme, ext_badge))
        .into_any_element()
}

fn render_corner_badge(theme: &GpuiTheme, label: String) -> impl IntoElement {
    div()
        .absolute()
        .right(px(4.))
        .bottom(px(4.))
        .px(px(5.))
        .py(px(1.))
        .rounded(px(4.))
        .bg(theme.panel.opacity(0.92))
        .border_1()
        .border_color(theme.line_strong)
        .text_size(theme.fonts.engine_badge())
        .text_color(theme.text_muted)
        .child(label)
}

fn render_origin_badge(theme: &GpuiTheme, origin: AssetOrigin) -> impl IntoElement {
    let (bg, ink) = match origin {
        AssetOrigin::Generated => (theme.good.opacity(0.14), theme.good_ink),
        AssetOrigin::Modified => (theme.brand.opacity(0.16), theme.brand),
        AssetOrigin::Referenced => (theme.hover, theme.text_muted),
    };
    div()
        .px(px(5.))
        .h(px(18.))
        .rounded(px(4.))
        .bg(bg)
        .flex_shrink_0()
        .flex()
        .items_center()
        .child(
            div()
                .text_size(theme.fonts.engine_badge())
                .font_weight(gpui::FontWeight::MEDIUM)
                .text_color(ink)
                .child(origin.label()),
        )
}

fn render_asset_quick_actions(
    theme: &GpuiTheme,
    asset: &SessionAsset,
    ix: usize,
    scope: &'static str,
    is_remote: bool,
    active_jump_scope: (Option<&str>, Option<&str>),
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement + use<> {
    let (active_thread_id, active_remote_host_id) = active_jump_scope;
    let jump_source = asset
        .source
        .clone()
        .filter(|src| src.should_show_jump_button(active_thread_id, active_remote_host_id));
    let open_path = asset.resolved_path.clone();
    let reveal_path = asset.resolved_path.clone();
    let open_rel = asset
        .is_workspace_relative()
        .then(|| asset.display_path.clone());
    let name_open = asset.name.clone();
    let name_reveal = asset.name.clone();
    let btn_w = if scope == "grid" { px(22.) } else { px(24.) };

    div()
        .flex()
        .items_center()
        .gap(px(2.))
        .flex_shrink_0()
        // Action 0: Jump to source conversation & latest reply position (`WO-030`)
        .when_some(jump_source, |row, source| {
            let tip = source.tooltip_text();
            row.child(
                div()
                    .id(SharedString::from(format!("btn-asset-jump-{scope}-{ix}")))
                    .w(btn_w)
                    .h(px(22.))
                    .rounded(px(5.))
                    .cursor_pointer()
                    .hover(|s| s.bg(theme.hover).text_color(theme.brand))
                    .active(|s| s.bg(theme.active))
                    .flex()
                    .items_center()
                    .justify_center()
                    .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        cx.stop_propagation();
                        this.jump_to_library_asset_source(source.clone(), window, cx);
                    }))
                    .child(
                        svg()
                            .path(LIBRARY_JUMP_TO_SOURCE_ICON.path())
                            .size(px(13.))
                            .text_color(theme.text_muted),
                    ),
            )
        })
        // Action 1: Direct open file (OS default app, fallback to inline preview)
        .child(
            div()
                .id(SharedString::from(format!("btn-asset-open-{scope}-{ix}")))
                .w(btn_w)
                .h(px(22.))
                .rounded(px(5.))
                .cursor_pointer()
                .hover(|s| s.bg(theme.hover).text_color(theme.brand))
                .active(|s| s.bg(theme.active))
                .flex()
                .items_center()
                .justify_center()
                .on_click(cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    if is_remote {
                        this.show_toast(
                            ToastTone::Info,
                            format!("远端文件 {name_open} 无法在本机直接打开"),
                            cx,
                        );
                        return;
                    }
                    if let Some(ref p) = open_path {
                        match open_file_in_os(p) {
                            Ok(()) => this.show_toast(
                                ToastTone::Success,
                                format!("已调用系统应用打开 {name_open}"),
                                cx,
                            ),
                            Err(err) => {
                                if let Some(ref rel) = open_rel {
                                    this.open_workspace_file_preview(rel.clone(), cx);
                                } else {
                                    this.show_toast(ToastTone::Error, err, cx);
                                }
                            }
                        }
                    } else if let Some(ref rel) = open_rel {
                        this.open_workspace_file_preview(rel.clone(), cx);
                    } else {
                        this.show_toast(
                            ToastTone::Info,
                            format!("暂无本机路径可打开 {name_open}"),
                            cx,
                        );
                    }
                }))
                .child(
                    svg()
                        .path(IconName::ArrowUpRight.path())
                        .size(px(13.))
                        .text_color(theme.text_muted),
                ),
        )
        // Action 2: Reveal in OS folder (`explorer /select,<path>` on Windows, `xdg-open <parent>` on Linux)
        .child(
            div()
                .id(SharedString::from(format!("btn-asset-reveal-{scope}-{ix}")))
                .w(btn_w)
                .h(px(22.))
                .rounded(px(5.))
                .cursor_pointer()
                .hover(|s| s.bg(theme.hover).text_color(theme.brand))
                .active(|s| s.bg(theme.active))
                .flex()
                .items_center()
                .justify_center()
                .on_click(cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    if is_remote {
                        this.show_toast(
                            ToastTone::Info,
                            format!("远端文件 {name_reveal} 无法在本机定位"),
                            cx,
                        );
                        return;
                    }
                    if let Some(ref p) = reveal_path {
                        match reveal_file_in_os(p) {
                            Ok(()) => this.show_toast(
                                ToastTone::Success,
                                format!("已打开所在位置：{name_reveal}"),
                                cx,
                            ),
                            Err(err) => this.show_toast(ToastTone::Error, err, cx),
                        }
                    } else {
                        this.show_toast(
                            ToastTone::Info,
                            format!("暂无本机路径可定位 {name_reveal}"),
                            cx,
                        );
                    }
                }))
                .child(
                    svg()
                        .path(IconName::FolderOpen.path())
                        .size(px(13.))
                        .text_color(theme.text_muted),
                ),
        )
}

#[allow(clippy::too_many_arguments)]
fn open_library_asset_preview(
    shell_this: &mut WorkbenchShell,
    asset: &SessionAsset,
    cached_image: Option<Arc<Image>>,
    library_entity: &Entity<LibraryPanelState>,
    lightbox_entity: &Entity<LibraryLightbox>,
    is_remote: bool,
    shell_weak: WeakEntity<WorkbenchShell>,
    window: &mut Window,
    cx: &mut Context<WorkbenchShell>,
) {
    match asset.kind {
        AssetKind::Image => {
            if is_remote && cached_image.is_none() {
                shell_this.show_toast(ToastTone::Info, "远端媒体暂不支持本机灯箱解码", cx);
                return;
            }
            let title = asset.name.clone();
            let display_path = asset.display_path.clone();
            let resolved_path = asset.resolved_path.clone();
            lightbox_entity.update(cx, |lb, cx| {
                lb.open_path(title, display_path, resolved_path, cached_image, window, cx);
            });
            cx.notify();
        }
        AssetKind::Video | AssetKind::Audio => {
            if is_remote {
                shell_this.show_toast(
                    ToastTone::Info,
                    format!("远端媒体 {} 无法在本机直接打开", asset.name),
                    cx,
                );
                return;
            }
            if let Some(ref p) = asset.resolved_path {
                match open_file_in_os(p) {
                    Ok(()) => shell_this.show_toast(
                        ToastTone::Success,
                        format!("已调用系统应用打开 {}", asset.name),
                        cx,
                    ),
                    Err(err) => shell_this.show_toast(ToastTone::Error, err, cx),
                }
            } else {
                shell_this.show_toast(
                    ToastTone::Info,
                    format!("暂无本机路径可打开 {}", asset.name),
                    cx,
                );
            }
        }
        AssetKind::Html => {
            let key = asset.key.clone();
            let resolved = asset.resolved_path.clone();
            library_entity.update(cx, |lib, cx| {
                lib.html_detail_key = Some(key.clone());
                if !is_remote
                    && let Some(path) = resolved
                    && !lib.thumb_cache.contains_key(&key)
                {
                    lib.schedule_html_snapshot_load(key, path, false, shell_weak, cx);
                }
                cx.notify();
            });
            cx.notify();
        }
        AssetKind::Code | AssetKind::Document | AssetKind::Other => {
            if is_remote {
                if asset.is_workspace_relative() {
                    shell_this.open_remote_workspace_file_preview(asset.display_path.clone(), cx);
                } else {
                    shell_this.show_toast(
                        ToastTone::Info,
                        REMOTE_FILE_BROWSE_BLOCKED_MESSAGE,
                        cx,
                    );
                }
                return;
            }
            if asset.is_workspace_relative() {
                shell_this.open_workspace_file_preview(asset.display_path.clone(), cx);
            } else if let Some(ref p) = asset.resolved_path {
                shell_this.open_artifact_preview(p.to_string_lossy().to_string(), window, cx);
            }
        }
    }
}

fn render_html_detail_view(
    theme: &GpuiTheme,
    asset: &SessionAsset,
    library_entity: &Entity<LibraryPanelState>,
    is_remote: bool,
    shell: WeakEntity<WorkbenchShell>,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    let (snap_image, skeleton, cache_hit, loading, has_entry) = {
        let lib_read = library_entity.read(cx);
        let entry = lib_read.thumb_cache.get(&asset.key);
        (
            entry.and_then(|e| e.image.clone()),
            entry.and_then(|e| e.html_skeleton.clone()),
            entry.is_some_and(|e| e.cache_hit),
            lib_read.in_flight_thumbs.contains(&asset.key),
            entry.is_some(),
        )
    };

    let lib_back = library_entity.clone();
    let lib_refresh = library_entity.clone();
    let refresh_key = asset.key.clone();
    let refresh_path = asset.resolved_path.clone();
    let open_path = asset.resolved_path.clone();
    let reveal_path = asset.resolved_path.clone();
    let name_open = asset.name.clone();
    let name_reveal = asset.name.clone();

    div()
        .id("library-html-detail")
        .size_full()
        .flex()
        .flex_col()
        .overflow_hidden()
        .child(
            div()
                .px(px(14.))
                .py(px(10.))
                .border_b_1()
                .border_color(theme.line)
                .bg(theme.panel)
                .flex()
                .items_center()
                .justify_between()
                .gap(px(8.))
                .child(
                    div()
                        .id("btn-html-detail-back")
                        .h(px(26.))
                        .px(px(8.))
                        .rounded(theme.r_control)
                        .bg(theme.inset)
                        .border_1()
                        .border_color(theme.line)
                        .cursor_pointer()
                        .hover(|s| s.bg(theme.hover))
                        .flex()
                        .items_center()
                        .text_size(theme.fonts.meta())
                        .text_color(theme.text_muted)
                        .on_click(cx.listener(move |_, _, _, cx| {
                            lib_back.update(cx, |lib, cx| {
                                lib.html_detail_key = None;
                                cx.notify();
                            });
                            cx.notify();
                        }))
                        .child("← 返回文件库"),
                )
                .when(!is_remote && refresh_path.is_some(), |bar| {
                    let rp = refresh_path.clone().unwrap();
                    let sh = shell.clone();
                    bar.child(
                        div()
                            .id("btn-html-detail-refresh")
                            .h(px(26.))
                            .px(px(8.))
                            .rounded(theme.r_control)
                            .cursor_pointer()
                            .hover(|s| s.bg(theme.hover))
                            .flex()
                            .items_center()
                            .gap(px(4.))
                            .text_size(theme.fonts.meta())
                            .text_color(theme.text_muted)
                            .on_click(cx.listener(move |_, _, _, cx| {
                                lib_refresh.update(cx, |lib, cx| {
                                    lib.schedule_html_snapshot_load(
                                        refresh_key.clone(),
                                        rp.clone(),
                                        true,
                                        sh.clone(),
                                        cx,
                                    );
                                });
                                cx.notify();
                            }))
                            .child(
                                svg()
                                    .path(IconName::RotateCcw.path())
                                    .size(px(12.))
                                    .text_color(theme.text_muted),
                            )
                            .child("重截快照"),
                    )
                }),
        )
        .child(
            div()
                .id("library-html-detail-scroll")
                .flex_1()
                .min_h(px(0.))
                .overflow_y_scroll()
                .px(px(16.))
                .py(px(14.))
                .flex()
                .flex_col()
                .gap(px(10.))
                .child(
                    div()
                        .text_size(px(15.))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(theme.text)
                        .child(asset.name.clone()),
                )
                .child(
                    div()
                        .font(theme.fonts.mono_font.clone())
                        .text_size(theme.fonts.meta())
                        .text_color(theme.text_faint)
                        .truncate()
                        .child(asset.display_path.clone()),
                )
                .child(
                    div()
                        .w_full()
                        .rounded(px(10.))
                        .bg(theme.inset)
                        .border_1()
                        .border_color(theme.line)
                        .p(px(10.))
                        .flex()
                        .flex_col()
                        .gap(px(10.))
                        .when_some(snap_image, |box_el, image| {
                            box_el.child(
                                img(image)
                                    .w_full()
                                    .h(px(190.))
                                    .rounded(px(6.))
                                    .object_fit(ObjectFit::Contain),
                            )
                        })
                        .when_some(skeleton, |box_el, sk| {
                            box_el
                                .child(
                                    div()
                                        .text_size(theme.fonts.caption())
                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                        .text_color(theme.text)
                                        .child(sk.title),
                                )
                                .children(sk.lines.into_iter().take(6).map(|line| {
                                    div()
                                        .text_size(theme.fonts.meta())
                                        .text_color(theme.text_muted)
                                        .child(line)
                                }))
                        })
                        .when(!has_entry || loading, |box_el| {
                            box_el.child(
                                div()
                                    .text_size(theme.fonts.meta())
                                    .text_color(theme.text_faint)
                                    .child(if loading {
                                        "正在后台低优先级生成 320×200 静态快照…"
                                    } else {
                                        "无 WebView 静态预览 · 点击下方可在默认浏览器打开完整页面"
                                    }),
                            )
                        }),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(6.))
                        .child(
                            div()
                                .text_size(theme.fonts.micro_label())
                                .text_color(theme.text_faint)
                                .child(if cache_hit {
                                    "静态快照缓存命中（0ms）"
                                } else {
                                    "静态快照缓存（零 WebView）"
                                }),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(6.))
                                .when_some(open_path, |row, p| {
                                    row.child(
                                        div()
                                            .id("btn-html-detail-open-os")
                                            .h(px(28.))
                                            .px(px(9.))
                                            .rounded(theme.r_control)
                                            .bg(theme.raised)
                                            .border_1()
                                            .border_color(theme.line_strong)
                                            .cursor_pointer()
                                            .hover(|s| s.bg(theme.hover))
                                            .flex()
                                            .items_center()
                                            .gap(px(4.))
                                            .text_size(theme.fonts.meta())
                                            .text_color(theme.text)
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                match open_file_in_os(&p) {
                                                    Ok(()) => this.show_toast(
                                                        ToastTone::Success,
                                                        format!("已在浏览器打开 {name_open}"),
                                                        cx,
                                                    ),
                                                    Err(err) => {
                                                        this.show_toast(ToastTone::Error, err, cx)
                                                    }
                                                }
                                            }))
                                            .child(
                                                svg()
                                                    .path(IconName::ArrowUpRight.path())
                                                    .size(px(12.))
                                                    .text_color(theme.text_muted),
                                            )
                                            .child("直接打开"),
                                    )
                                })
                                .when_some(reveal_path, |row, p| {
                                    row.child(
                                        div()
                                            .id("btn-html-detail-reveal-os")
                                            .h(px(28.))
                                            .px(px(9.))
                                            .rounded(theme.r_control)
                                            .bg(theme.panel)
                                            .border_1()
                                            .border_color(theme.line)
                                            .cursor_pointer()
                                            .hover(|s| s.bg(theme.hover))
                                            .flex()
                                            .items_center()
                                            .gap(px(4.))
                                            .text_size(theme.fonts.meta())
                                            .text_color(theme.text_muted)
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                match reveal_file_in_os(&p) {
                                                    Ok(()) => this.show_toast(
                                                        ToastTone::Success,
                                                        format!("已打开所在位置：{name_reveal}"),
                                                        cx,
                                                    ),
                                                    Err(err) => {
                                                        this.show_toast(ToastTone::Error, err, cx)
                                                    }
                                                }
                                            }))
                                            .child(
                                                svg()
                                                    .path(IconName::FolderOpen.path())
                                                    .size(px(12.))
                                                    .text_color(theme.text_muted),
                                            )
                                            .child("所在位置"),
                                    )
                                }),
                        ),
                ),
        )
}

fn render_library_empty_state(
    theme: &GpuiTheme,
    no_assets_at_all: bool,
    has_query: bool,
    filter: LibraryFilter,
    is_remote: bool,
) -> impl IntoElement {
    let title = if no_assets_at_all {
        "当前会话暂无文件资产"
    } else if has_query {
        "未找到匹配的文件资产"
    } else {
        match filter {
            LibraryFilter::All => "当前会话暂无文件资产",
            LibraryFilter::Produced => "暂无已产生的文件",
            LibraryFilter::Referenced => "暂无已引用的文件",
            LibraryFilter::Media => "暂无图片或媒体文件",
            LibraryFilter::Files => "暂无文本或代码文件",
        }
    };
    let subtitle = if is_remote {
        "远端会话仅汇总消息与工具记录中的文件引用。"
    } else if no_assets_at_all {
        "会话中新建/修改的代码、文档、HTML 报告、媒体以及 @ 引用的文件都会自动汇集于此。"
    } else if has_query {
        "请调整搜索关键词或切换上方筛选芯片。"
    } else {
        "切换上方筛选芯片可查看其他类别的会话文件。"
    };
    div()
        .id("library-empty-state")
        .w_full()
        .px(px(16.))
        .py(px(28.))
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
                .size(px(20.))
                .text_color(theme.text_faint),
        )
        .child(
            div()
                .text_size(theme.fonts.ui_sm())
                .font_weight(gpui::FontWeight::MEDIUM)
                .text_color(theme.text_muted)
                .child(title),
        )
        .child(
            div()
                .text_size(theme.fonts.meta())
                .text_color(theme.text_faint)
                .child(subtitle),
        )
}

fn render_file_preview_pane(
    theme: &GpuiTheme,
    files: &RightPanelFilesState,
    workspace_path: Option<&str>,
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
    let resolved_disk_path = files.preview.as_ref().and_then(|p| {
        if Path::new(&p.doc.relative_path).is_absolute() {
            Some(PathBuf::from(&p.doc.relative_path))
        } else {
            workspace_path.map(|root| PathBuf::from(root).join(&p.doc.relative_path))
        }
    });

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
        // Preview header bar (`← 返回` single-column navigation + path + @ mention + OS open/reveal)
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
                                            .h(px(22.))
                                            .rounded(theme.r_chip)
                                            .bg(theme.inset)
                                            .border_1()
                                            .border_color(theme.line)
                                            .flex()
                                            .items_center()
                                            .child(
                                                div()
                                                    .text_size(theme.fonts.micro_label())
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
                                            .text_size(theme.fonts.micro_label())
                                            .text_color(theme.text_faint)
                                            .font_features(theme.tabular_nums())
                                            .child(sz),
                                    )
                                })
                                .when(is_markdown, |row| {
                                    row.child(
                                        div()
                                            .text_size(theme.fonts.micro_label())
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
                        .when_some(can_mention_rel, |row, rel| {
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
                                            .text_size(theme.fonts.meta())
                                            .font_weight(gpui::FontWeight::MEDIUM)
                                            .text_color(theme.text)
                                            .child("@ 引用"),
                                    ),
                            )
                        })
                        .when_some(resolved_disk_path.clone(), |row, p| {
                            row.child(
                                div()
                                    .id("btn-preview-open-os")
                                    .w(px(24.))
                                    .h(px(24.))
                                    .rounded(theme.r_control)
                                    .cursor_pointer()
                                    .hover(|s| s.bg(theme.hover))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if let Err(err) = open_file_in_os(&p) {
                                            this.show_toast(ToastTone::Error, err, cx);
                                        }
                                    }))
                                    .child(
                                        svg()
                                            .path(IconName::ArrowUpRight.path())
                                            .size(px(12.))
                                            .text_color(theme.text_muted),
                                    ),
                            )
                        })
                        .when_some(resolved_disk_path, |row, p| {
                            row.child(
                                div()
                                    .id("btn-preview-reveal-os")
                                    .w(px(24.))
                                    .h(px(24.))
                                    .rounded(theme.r_control)
                                    .cursor_pointer()
                                    .hover(|s| s.bg(theme.hover))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if let Err(err) = reveal_file_in_os(&p) {
                                            this.show_toast(ToastTone::Error, err, cx);
                                        }
                                    }))
                                    .child(
                                        svg()
                                            .path(IconName::FolderOpen.path())
                                            .size(px(12.))
                                            .text_color(theme.text_muted),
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

fn render_remote_file_browser_section(
    theme: &GpuiTheme,
    files: &RightPanelFilesState,
    remote_host_label: Option<&str>,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    let rf = &files.remote_files;
    let host_badge = format!("@{} · 远端只读", remote_host_label.unwrap_or("远端主机"));
    let breadcrumb = if rf.current_dir.is_empty() {
        "/".to_string()
    } else {
        format!("/{}", rf.current_dir)
    };
    let parent_dir = rf.parent_dir();
    let entries = rf.current_entries();
    let is_loading = rf.loading_dir.is_some();

    let header = div()
        .px(px(10.))
        .py(px(8.))
        .border_b_1()
        .border_color(theme.line)
        .bg(theme.panel)
        .flex()
        .flex_col()
        .gap(px(6.))
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(6.))
                .child(
                    div()
                        .px(px(6.))
                        .h(px(20.))
                        .rounded(theme.r_chip)
                        .bg(theme.brand.opacity(0.14))
                        .border_1()
                        .border_color(theme.brand.opacity(0.32))
                        .flex()
                        .items_center()
                        .child(
                            div()
                                .text_size(theme.fonts.micro_label())
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(theme.brand)
                                .child(host_badge),
                        ),
                )
                .child(
                    div()
                        .id("btn-remote-files-refresh")
                        .h(px(22.))
                        .px(px(6.))
                        .rounded(theme.r_control)
                        .cursor_pointer()
                        .hover(|s| s.bg(theme.hover))
                        .active(|s| s.bg(theme.active))
                        .flex()
                        .items_center()
                        .gap(px(4.))
                        .text_size(theme.fonts.micro_label())
                        .text_color(theme.text_muted)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.refresh_remote_workspace_dir(cx);
                        }))
                        .child(
                            svg()
                                .path(IconName::RotateCcw.path())
                                .size(px(11.))
                                .text_color(theme.text_muted),
                        )
                        .child("刷新"),
                ),
        )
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
                        .font(theme.fonts.mono_font.clone())
                        .text_size(theme.fonts.meta())
                        .text_color(theme.text_muted)
                        .truncate()
                        .child(breadcrumb),
                )
                .when_some(parent_dir, |row, parent| {
                    row.child(
                        div()
                            .id("btn-remote-files-parent")
                            .h(px(22.))
                            .px(px(7.))
                            .rounded(theme.r_control)
                            .bg(theme.inset)
                            .border_1()
                            .border_color(theme.line)
                            .cursor_pointer()
                            .hover(|s| s.bg(theme.hover))
                            .active(|s| s.bg(theme.active))
                            .flex()
                            .items_center()
                            .text_size(theme.fonts.micro_label())
                            .text_color(theme.text)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.load_remote_workspace_dir(parent.clone(), cx);
                            }))
                            .child("↑ 上级"),
                    )
                }),
        );

    let body: gpui::AnyElement = if rf.permission_denied {
        let warn_sig = theme.signal(SignalPriority::Pending);
        div()
            .id("remote-files-permission-denied")
            .p(px(14.))
            .flex()
            .flex_col()
            .items_center()
            .gap(px(6.))
            .child(
                svg()
                    .path(IconName::ShieldAlert.path())
                    .size(px(18.))
                    .text_color(warn_sig.ink),
            )
            .child(
                div()
                    .text_size(theme.fonts.ui_sm())
                    .font_weight(gpui::FontWeight::MEDIUM)
                    .text_color(theme.text)
                    .child(REMOTE_FILES_PERMISSION_DENIED_MESSAGE),
            )
            .child(
                div()
                    .text_size(theme.fonts.meta())
                    .text_color(theme.text_muted)
                    .child("当前配对授权未开启文件只读权限，已安全拦截。"),
            )
            .into_any_element()
    } else if let Some(ref err) = rf.dir_error {
        let err_sig = theme.signal(SignalPriority::Error);
        div()
            .id("remote-files-error")
            .p(px(12.))
            .flex()
            .flex_col()
            .gap(px(8.))
            .child(
                div()
                    .p(px(8.))
                    .rounded(theme.r_control)
                    .bg(err_sig.bg)
                    .border_1()
                    .border_color(err_sig.border)
                    .text_size(theme.fonts.meta())
                    .text_color(err_sig.ink)
                    .child(err.clone()),
            )
            .into_any_element()
    } else if is_loading && entries.is_empty() {
        div()
            .id("remote-files-loading")
            .p(px(14.))
            .text_size(theme.fonts.meta())
            .text_color(theme.text_muted)
            .child("正在加载远端授权工作区目录…")
            .into_any_element()
    } else if entries.is_empty() {
        div()
            .id("remote-files-empty")
            .p(px(14.))
            .text_size(theme.fonts.meta())
            .text_color(theme.text_faint)
            .child("当前远端目录为空")
            .into_any_element()
    } else {
        div()
            .id("remote-files-entry-list")
            .p(px(6.))
            .flex()
            .flex_col()
            .gap(px(2.))
            .children(entries.iter().enumerate().map(|(ix, entry)| {
                let rel = entry.relative_path.clone();
                let is_dir = entry.is_dir;
                let is_selected = rf.selected_file_path.as_deref() == Some(entry.relative_path.as_str());
                let size_text = entry.size_bytes.map(format_file_size_label);
                let icon = if is_dir {
                    IconName::Folder
                } else {
                    AssetKind::from_path(&entry.name).icon_name()
                };
                div()
                    .id(("remote-file-entry", ix))
                    .w_full()
                    .h(px(30.))
                    .px(px(8.))
                    .rounded(theme.r_control)
                    .bg(if is_selected {
                        theme.active
                    } else {
                        theme.panel.opacity(0.0)
                    })
                    .hover(|s| s.bg(theme.hover))
                    .active(|s| s.bg(theme.active))
                    .cursor_pointer()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(8.))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if is_dir {
                            this.load_remote_workspace_dir(rel.clone(), cx);
                        } else {
                            this.open_remote_workspace_file_preview(rel.clone(), cx);
                        }
                    }))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .child(
                                svg()
                                    .path(icon.path())
                                    .size(px(13.))
                                    .flex_shrink_0()
                                    .text_color(if is_dir {
                                        theme.brand
                                    } else {
                                        theme.text_muted
                                    }),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(0.))
                                    .text_size(theme.fonts.caption())
                                    .text_color(theme.text)
                                    .truncate()
                                    .child(entry.name.clone()),
                            ),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .font(theme.fonts.mono_font.clone())
                            .font_features(theme.tabular_nums())
                            .text_size(theme.fonts.micro_label())
                            .text_color(theme.text_faint)
                            .child(if is_dir {
                                "›".to_string()
                            } else {
                                size_text.unwrap_or_default()
                            }),
                    )
            }))
            .into_any_element()
    };

    div()
        .id("right-panel-remote-file-browser")
        .w_full()
        .rounded(theme.r_shell)
        .bg(theme.raised)
        .border_1()
        .border_color(theme.line)
        .overflow_hidden()
        .flex()
        .flex_col()
        .child(header)
        .child(body)
}

fn render_remote_file_preview_pane(
    theme: &GpuiTheme,
    files: &RightPanelFilesState,
    remote_host_label: Option<&str>,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    let rf = &files.remote_files;
    let header_path = files
        .remote_preview
        .as_ref()
        .map(|p| p.doc.relative_path.clone())
        .or_else(|| rf.preview_loading_path.clone())
        .or_else(|| rf.selected_file_path.clone())
        .unwrap_or_else(|| "远端文件预览".to_string());
    let host_badge = format!("@{} · 远端只读", remote_host_label.unwrap_or("远端主机"));
    let badge_label = files.remote_preview.as_ref().map(|p| p.doc.badge_label());
    let size_label = files
        .remote_preview
        .as_ref()
        .map(|p| format_file_size_label(p.doc.total_bytes));
    let can_mention_rel = files
        .remote_preview
        .as_ref()
        .filter(|p| p.doc.is_workspace_relative)
        .map(|p| p.doc.relative_path.clone());
    let is_truncated = files
        .remote_preview
        .as_ref()
        .is_some_and(|p| p.doc.truncated);

    div()
        .id("right-remote-files-preview-pane")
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
                        .id("btn-close-remote-file-preview")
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
                        .items_center()
                        .flex_shrink_0()
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.close_remote_file_preview(window, cx);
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
                                .flex_wrap()
                                .items_center()
                                .gap(px(5.))
                                .child(
                                    div()
                                        .px(px(6.))
                                        .h(px(20.))
                                        .rounded(theme.r_chip)
                                        .bg(theme.brand.opacity(0.14))
                                        .border_1()
                                        .border_color(theme.brand.opacity(0.32))
                                        .flex()
                                        .items_center()
                                        .child(
                                            div()
                                                .text_size(theme.fonts.micro_label())
                                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                                .text_color(theme.brand)
                                                .child(host_badge),
                                        ),
                                )
                                .when_some(badge_label, |row, label| {
                                    row.child(
                                        div()
                                            .px(px(6.))
                                            .h(px(20.))
                                            .rounded(theme.r_chip)
                                            .bg(theme.inset)
                                            .border_1()
                                            .border_color(theme.line)
                                            .flex()
                                            .items_center()
                                            .child(
                                                div()
                                                    .text_size(theme.fonts.micro_label())
                                                    .text_color(theme.text_muted)
                                                    .child(label),
                                            ),
                                    )
                                })
                                .when_some(size_label, |row, sz| {
                                    row.child(
                                        div()
                                            .font(theme.fonts.mono_font.clone())
                                            .text_size(theme.fonts.micro_label())
                                            .text_color(theme.text_faint)
                                            .font_features(theme.tabular_nums())
                                            .child(sz),
                                    )
                                }),
                        ),
                )
                .when_some(can_mention_rel, |bar, rel| {
                    bar.child(
                        div()
                            .id("btn-remote-preview-mention-path")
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
                            .flex_shrink_0()
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.insert_file_path_mention_to_composer(rel.clone(), window, cx);
                            }))
                            .child(
                                div()
                                    .text_size(theme.fonts.meta())
                                    .font_weight(gpui::FontWeight::MEDIUM)
                                    .text_color(theme.text)
                                    .child("@ 引用"),
                            ),
                    )
                }),
        )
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
                    .child("远端文件超过只读预览上限，已安全截断展示前段内容"),
            )
        })
        .child(
            div()
                .id("right-remote-files-preview-scroll")
                .flex_1()
                .min_h(px(0.))
                .w_full()
                .p(px(12.))
                .overflow_y_scroll()
                .child(if let Some(ref err) = rf.preview_error {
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
                } else if rf.preview_loading_path.is_some() && files.remote_preview.is_none() {
                    div()
                        .py(px(18.))
                        .text_size(px(theme.typo.caption_size))
                        .text_color(theme.text_muted)
                        .child("正在从远端主机加载只读预览…")
                        .into_any_element()
                } else if let Some(ref cached) = files.remote_preview {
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
                                    .child("不可预览的远端二进制文件"),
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
                .child("在左侧「项目」打开本地目录后，会话文件资产将自动汇集于此。"),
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

    let md_doc = read_workspace_file_preview(&root_a, "plan.md", DEFAULT_MAX_FILE_PREVIEW_BYTES)
        .expect("load markdown preview doc");
    let rs_doc = read_workspace_file_preview(&root_a, "lib.rs", DEFAULT_MAX_FILE_PREVIEW_BYTES)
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
    use workbench_core::model::{ToolCallRecord, ToolStatus, WorkbenchStore};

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

        assert!(RightPanelFilesState::is_placeholder_id("__wb_lazy__:src"));
        assert!(RightPanelFilesState::is_placeholder_id("__wb_empty__:docs"));
        assert!(!RightPanelFilesState::is_placeholder_id("src/main.rs"));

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

    #[test]
    fn wo051_html_snapshot_cache_key_changes_with_path_mtime_and_len() {
        let p1 = Path::new("/tmp/reports/v7-preview.html");
        let p2 = Path::new("/tmp/reports/other.html");
        let k_base = html_snapshot_cache_key(p1, 1_700_000_000, 123, 4096);
        assert_eq!(k_base.len(), 32);
        assert_eq!(
            k_base,
            html_snapshot_cache_key(p1, 1_700_000_000, 123, 4096)
        );
        assert_ne!(
            k_base,
            html_snapshot_cache_key(p1, 1_700_000_001, 123, 4096)
        );
        assert_ne!(
            k_base,
            html_snapshot_cache_key(p1, 1_700_000_000, 123, 4097)
        );
        assert_ne!(
            k_base,
            html_snapshot_cache_key(p2, 1_700_000_000, 123, 4096)
        );
        let cache_file =
            html_snapshot_cache_path(Path::new("/cache/thumbs"), p1, 1_700_000_000, 123, 4096);
        assert!(cache_file.to_string_lossy().ends_with(".png"));
    }

    #[test]
    fn wo_072_finder_reveals_the_file_as_one_argument() {
        let file = "/Users/dev/My Reports/预算,2026.html";
        let (bin, args) = build_reveal_command_spec(Path::new(file), RevealPlatform::MacOs);
        assert_eq!(bin, "open");
        assert_eq!(args, vec!["-R", file]);
    }

    #[test]
    fn wo051_reveal_command_spec_matches_windows_and_linux_conventions() {
        let (win_bin, win_args) =
            build_reveal_command_spec(Path::new("C:/Work/reports/preview.html"), RevealPlatform::Windows);
        assert_eq!(win_bin, "explorer.exe");
        assert_eq!(win_args, vec![r"/select,C:\Work\reports\preview.html"]);

        let (lin_bin, lin_args) =
            build_reveal_command_spec(Path::new("/home/dev/reports/preview.html"), RevealPlatform::Xdg);
        assert_eq!(lin_bin, "xdg-open");
        assert_eq!(lin_args, vec!["/home/dev/reports"]);
    }

    #[test]
    fn wo051_session_asset_aggregation_filters_and_skeleton_parser() {
        let mut store = WorkbenchStore::with_demo_data();
        if let Some(thread) = store.active_thread_mut() {
            thread.transcript.push(TranscriptItem::UserMessage {
                id: "u-wo051".into(),
                content: "请检查 @src/theme.rs 和 @assets/logo.svg 的效果".into(),
                timestamp: "10:00".into(),
                references: Vec::new(),
                annotations: Vec::new(),
                images: Vec::new(),
            });
            thread.transcript.push(TranscriptItem::ToolCall(ToolCallRecord {
                id: "t-read-wo051".into(),
                category: ToolCategory::Read,
                tool_name: "read_file".into(),
                summary: "docs/design.md".into(),
                status: ToolStatus::Succeeded,
                line_count: Some(20),
                duration_ms: Some(12),
                payload: ToolPayload::ReadResult {
                    path: "docs/design.md".into(),
                    line_range: Some("1-20".into()),
                    preview: "# 设计规范\n双列缩略图布局".into(),
                },
                expanded: false,
            }));
            thread.transcript.push(TranscriptItem::AssistantMessage {
                id: "a-wo051".into(),
                content: "已生成 `reports/layout-check.html`".into(),
                timestamp: "10:01".into(),
                blocks: Vec::new(),
                is_streaming: false,
            });
        }
        let assets = collect_session_assets(&store, Some("/repo"));
        assert!(assets.iter().any(|a| a.display_path == "src/theme.rs" && a.was_referenced));
        assert!(
            assets
                .iter()
                .any(|a| a.display_path == "assets/logo.svg" && a.kind == AssetKind::Image)
        );
        assert!(assets.iter().any(|a| {
            a.display_path == "reports/layout-check.html"
                && a.kind == AssetKind::Html
                && a.origin == AssetOrigin::Generated
        }));
        let media_only: Vec<_> = assets
            .iter()
            .filter(|a| LibraryFilter::Media.matches(a))
            .collect();
        assert!(media_only.iter().all(|a| a.kind == AssetKind::Image));

        let sk = parse_html_skeleton(
            "<html><head><title>回归报告</title><style>body{color:red}</style></head><body><h1>布局通过</h1><p>1600x900 验收完成</p></body></html>",
            "fallback.html",
        );
        assert_eq!(sk.title, "回归报告");
        assert!(sk.headings.iter().any(|h| h == "布局通过"));
        assert!(sk.lines.iter().any(|l| l.contains("1600x900")));
    }

    fn make_test_asset(
        display_path: &str,
        origin: AssetOrigin,
        was_referenced: bool,
    ) -> SessionAsset {
        let name = Path::new(display_path)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(display_path)
            .to_string();
        let kind = AssetKind::from_path(display_path);
        SessionAsset {
            key: display_path.to_ascii_lowercase(),
            name,
            display_path: display_path.to_string(),
            resolved_path: Some(PathBuf::from("/repo").join(display_path)),
            origin,
            was_referenced,
            kind,
            inline_excerpt: None,
            image_attachment: None,
            diff_stats: None,
            source: None,
        }
    }

    #[test]
    fn wo017_media_vs_non_media_classification_and_view_mode_routing() {
        for media_path in [
            "assets/hero.png",
            "photos/shot.JPG",
            "ui/preview.webp",
            "anim/demo.gif",
            "icons/logo.svg",
            "clips/capture.mp4",
            "clips/walkthrough.webm",
            "audio/voice.mp3",
            "audio/beep.wav",
        ] {
            let kind = AssetKind::from_path(media_path);
            assert!(kind.is_media(), "{media_path} must be classified as media");
            assert_eq!(kind.view_mode(), LibraryViewMode::Grid);
        }

        assert!(AssetKind::Image.supports_image_thumbnail());
        assert!(!AssetKind::Video.supports_image_thumbnail());
        assert!(!AssetKind::Audio.supports_image_thumbnail());

        for non_media_path in [
            "src/main.rs",
            "web/index.html",
            "docs/README.md",
            "notes.txt",
            "config/app.toml",
            "data/report.csv",
            "archive/blob.bin",
        ] {
            let kind = AssetKind::from_path(non_media_path);
            assert!(
                !kind.is_media(),
                "{non_media_path} must be classified as non-media file"
            );
            assert!(!kind.supports_image_thumbnail());
            assert_eq!(kind.view_mode(), LibraryViewMode::List);
        }
    }

    #[test]
    fn wo017_partition_and_filter_combinations_split_media_grid_and_file_list() {
        let assets = vec![
            make_test_asset("assets/banner.png", AssetOrigin::Generated, false),
            make_test_asset("media/demo.mp4", AssetOrigin::Referenced, true),
            make_test_asset("src/right_panel/files.rs", AssetOrigin::Modified, false),
            make_test_asset("docs/plan.md", AssetOrigin::Referenced, true),
            make_test_asset("reports/check.html", AssetOrigin::Generated, false),
        ];

        // 1. All filter: both media and non-media present -> split cleanly with section headers.
        let all = partition_library_assets(&assets, LibraryFilter::All, "");
        assert_eq!(all.media_grid.len(), 2);
        assert_eq!(all.file_list.len(), 3);
        assert!(all.show_section_headers);
        assert!(all.media_grid.iter().all(|a| a.view_mode() == LibraryViewMode::Grid));
        assert!(all.file_list.iter().all(|a| a.view_mode() == LibraryViewMode::List));

        // 2. Media filter: strictly media grid, empty file list, no redundant section header.
        let media = partition_library_assets(&assets, LibraryFilter::Media, "");
        assert_eq!(media.media_grid.len(), 2);
        assert!(media.file_list.is_empty());
        assert!(!media.show_section_headers);

        // 3. Files filter: strictly non-media list (including HTML/code/doc), empty media grid.
        let files = partition_library_assets(&assets, LibraryFilter::Files, "");
        assert!(files.media_grid.is_empty());
        assert_eq!(files.file_list.len(), 3);
        assert!(!files.show_section_headers);

        // 4. Produced filter: keeps produced media in grid and produced files in list.
        let produced = partition_library_assets(&assets, LibraryFilter::Produced, "");
        assert_eq!(produced.media_grid.len(), 1);
        assert_eq!(produced.media_grid[0].display_path, "assets/banner.png");
        assert_eq!(produced.file_list.len(), 2);
        assert!(produced.show_section_headers);

        // 5. Search query narrowing to only non-media hides media section & section headers.
        let query_code = partition_library_assets(&assets, LibraryFilter::All, "files.rs");
        assert!(query_code.media_grid.is_empty());
        assert_eq!(query_code.file_list.len(), 1);
        assert!(!query_code.show_section_headers);

        // 6. Single-category asset list hides empty section cleanly even under `All`.
        let files_only_assets = vec![
            make_test_asset("README.md", AssetOrigin::Generated, false),
            make_test_asset("src/lib.rs", AssetOrigin::Modified, false),
        ];
        let files_only = partition_library_assets(&files_only_assets, LibraryFilter::All, "");
        assert!(files_only.media_grid.is_empty());
        assert_eq!(files_only.file_list.len(), 2);
        assert!(!files_only.show_section_headers);
    }

    #[test]
    fn wo017_prefetch_only_loads_visible_media_images_and_skips_non_media_and_remote() {
        let mut img_att = make_test_asset("attachments/paste.png", AssetOrigin::Referenced, true);
        img_att.image_attachment = Some(ImageAttachment {
            id: "att-1".into(),
            rel_path: "img-abc123.png".into(),
            file_name: Some("paste.png".into()),
            mime_type: "image/png".into(),
            byte_len: 128,
            sha256: "abc123".into(),
            width: 16,
            height: 16,
        });
        let assets = vec![
            img_att,
            make_test_asset("assets/a.png", AssetOrigin::Generated, false),
            make_test_asset("assets/b.svg", AssetOrigin::Referenced, true),
            make_test_asset("clips/movie.mp4", AssetOrigin::Generated, false),
            make_test_asset("src/app.rs", AssetOrigin::Modified, false),
            make_test_asset("reports/index.html", AssetOrigin::Generated, false),
        ];

        let layout = partition_library_assets(&assets, LibraryFilter::All, "");
        let cached: BTreeSet<String> = ["assets/b.svg".to_string()].into_iter().collect();
        let in_flight: BTreeSet<String> = BTreeSet::new();

        // Local session: queues only uncached Image & attachment; Video and all non-media excluded.
        let plan = plan_media_thumb_prefetch(&layout.media_grid, 0, &cached, &in_flight, false);
        assert_eq!(plan.attachments.len(), 1);
        assert_eq!(plan.attachments[0].0, "attachments/paste.png");
        assert_eq!(plan.local_images.len(), 1);
        assert_eq!(plan.local_images[0].0, "assets/a.png");

        // Remote session: strictly zero local disk/thumbnail prefetches.
        let remote_plan =
            plan_media_thumb_prefetch(&layout.media_grid, 0, &BTreeSet::new(), &in_flight, true);
        assert!(remote_plan.attachments.is_empty());
        assert!(remote_plan.local_images.is_empty());

        // Compact list metadata formatting.
        assert_eq!(
            format_file_list_meta(&make_test_asset(
                "crates/app/src/right_panel/files.rs",
                AssetOrigin::Modified,
                false,
            )),
            "代码 · crates/app/src/right_panel"
        );
        assert_eq!(
            format_file_list_meta(&make_test_asset(
                "README.md",
                AssetOrigin::Referenced,
                true,
            )),
            "文档 · 根目录"
        );
    }

    #[test]
    fn wo_030_same_file_multiple_generations_picks_latest_turn_reply_and_falls_back_to_tool_call() {
        use crate::layout::{LibraryAssetJumpPlan, resolve_library_asset_jump_plan};
        use workbench_core::model::UnifiedDiffFile;

        let mut store = WorkbenchStore::with_demo_data();
        let active_tid = store.active_thread_id.clone().expect("active thread");
        let active_title = store
            .active_thread()
            .map(|t| t.title.clone())
            .expect("active thread title");

        let make_diff_tool = |id: &str, path: &str, raw: &str| {
            let file = UnifiedDiffFile::from_unified_diff(path, raw, true);
            TranscriptItem::ToolCall(ToolCallRecord {
                id: id.into(),
                category: ToolCategory::Edit,
                tool_name: "apply_patch".into(),
                summary: path.into(),
                status: ToolStatus::Succeeded,
                line_count: Some(2),
                duration_ms: Some(10),
                payload: ToolPayload::Diff { files: vec![file] },
                expanded: false,
            })
        };

        let media_att = ImageAttachment {
            id: "att-wo030".into(),
            rel_path: "img-wo030.png".into(),
            file_name: Some("diagram.png".into()),
            mime_type: "image/png".into(),
            byte_len: 256,
            sha256: "deadbeef".into(),
            width: 32,
            height: 32,
        };

        if let Some(thread) = store.active_thread_mut() {
            thread.transcript.clear();
            thread.turn_changes.clear();

            // Turn 1: attach media + first edit to `src/app.rs` + real write to `reports/latest.html` + reply `a1`.
            thread.transcript.push(TranscriptItem::UserMessage {
                id: "u1".into(),
                content: "请更新 @docs/guide.md 并修改 src/app.rs".into(),
                timestamp: "10:00".into(),
                references: Vec::new(),
                annotations: Vec::new(),
                images: vec![media_att],
            });
            thread.transcript.push(make_diff_tool(
                "t1-edit",
                "src/app.rs",
                "@@ -1,1 +1,2 @@\n fn a() {}\n+fn b() {}\n",
            ));
            thread.transcript.push(TranscriptItem::ToolCall(ToolCallRecord {
                id: "t1-write-html".into(),
                category: ToolCategory::Edit,
                tool_name: "write_file".into(),
                summary: "reports/latest.html".into(),
                status: ToolStatus::Succeeded,
                line_count: Some(10),
                duration_ms: Some(8),
                payload: ToolPayload::Text {
                    detail: "wrote `reports/latest.html`".into(),
                },
                expanded: false,
            }));
            thread.transcript.push(TranscriptItem::AssistantMessage {
                id: "a1".into(),
                content: "第一轮修改与报告生成完成".into(),
                timestamp: "10:01".into(),
                blocks: Vec::new(),
                is_streaming: false,
            });

            // Turn 2: second edit to `src/app.rs` with two completed assistant replies -> latest `a2-final` wins.
            // Also mentions `reports/latest.html` in plain assistant text & read-only command output —
            // MUST NOT clobber Turn 1's real write anchor `a1`!
            // Meanwhile `reports/mention_only.html` (never written by a write tool) falls back to `a2-final`.
            thread.transcript.push(TranscriptItem::UserMessage {
                id: "u2".into(),
                content: "再调整一次 src/app.rs 并复核报告".into(),
                timestamp: "10:02".into(),
                references: Vec::new(),
                annotations: Vec::new(),
                images: Vec::new(),
            });
            thread.transcript.push(make_diff_tool(
                "t2-edit",
                "src/app.rs",
                "@@ -1,2 +1,3 @@\n fn a() {}\n fn b() {}\n+fn c() {}\n",
            ));
            thread.transcript.push(TranscriptItem::ToolCall(ToolCallRecord {
                id: "t2-cmd-ls".into(),
                category: ToolCategory::Exec,
                tool_name: "run_command".into(),
                summary: "ls reports".into(),
                status: ToolStatus::Succeeded,
                line_count: Some(1),
                duration_ms: Some(5),
                payload: ToolPayload::Command {
                    command: "ls reports".into(),
                    cwd: Some("/repo".into()),
                    output: "checked `reports/latest.html`".into(),
                    exit_code: Some(0),
                },
                expanded: false,
            }));
            thread.transcript.push(TranscriptItem::AssistantMessage {
                id: "a2-mid".into(),
                content: "正在补充测试".into(),
                timestamp: "10:03".into(),
                blocks: Vec::new(),
                is_streaming: false,
            });
            thread.transcript.push(TranscriptItem::AssistantMessage {
                id: "a2-final".into(),
                content: "第二轮修改完成，已检查 `reports/latest.html`，另附 `reports/mention_only.html`".into(),
                timestamp: "10:04".into(),
                blocks: Vec::new(),
                is_streaming: false,
            });

            // Turn 3: incidental read/mention of `src/app.rs` must NOT clobber the latest generation reply `a2-final`,
            // while a referenced-only file (`docs/guide.md`) updates to its latest reference turn reply `a3`.
            thread.transcript.push(TranscriptItem::UserMessage {
                id: "u3".into(),
                content: "回看 @src/app.rs".into(),
                timestamp: "10:05".into(),
                references: Vec::new(),
                annotations: Vec::new(),
                images: Vec::new(),
            });
            thread.transcript.push(TranscriptItem::ToolCall(ToolCallRecord {
                id: "t3-read-app".into(),
                category: ToolCategory::Read,
                tool_name: "read_file".into(),
                summary: "src/app.rs".into(),
                status: ToolStatus::Succeeded,
                line_count: Some(3),
                duration_ms: Some(4),
                payload: ToolPayload::ReadResult {
                    path: "src/app.rs".into(),
                    line_range: Some("1-3".into()),
                    preview: "fn a() {}".into(),
                },
                expanded: false,
            }));
            thread.transcript.push(TranscriptItem::ToolCall(ToolCallRecord {
                id: "t3-read-guide".into(),
                category: ToolCategory::Read,
                tool_name: "read_file".into(),
                summary: "docs/guide.md".into(),
                status: ToolStatus::Succeeded,
                line_count: Some(5),
                duration_ms: Some(4),
                payload: ToolPayload::ReadResult {
                    path: "docs/guide.md".into(),
                    line_range: Some("1-5".into()),
                    preview: "# Guide".into(),
                },
                expanded: false,
            }));
            thread.transcript.push(TranscriptItem::AssistantMessage {
                id: "a3".into(),
                content: "已复核文档与源码".into(),
                timestamp: "10:06".into(),
                blocks: Vec::new(),
                is_streaming: false,
            });

            // Turn 4: file generated while assistant reply is still streaming -> fall back to tool call `t4-stream`.
            thread.transcript.push(TranscriptItem::UserMessage {
                id: "u4".into(),
                content: "生成新模块".into(),
                timestamp: "10:07".into(),
                references: Vec::new(),
                annotations: Vec::new(),
                images: Vec::new(),
            });
            thread.transcript.push(make_diff_tool(
                "t4-stream",
                "src/in_progress.rs",
                "@@ -0,0 +1,1 @@\n+pub fn pending() {}\n",
            ));
            thread.transcript.push(TranscriptItem::AssistantMessage {
                id: "a4-streaming".into(),
                content: "正在总结改动…".into(),
                timestamp: "10:08".into(),
                blocks: Vec::new(),
                is_streaming: true,
            });

            // Turn 5: file generated with no assistant reply yet -> fall back to tool call `t5-no-reply`.
            thread.transcript.push(TranscriptItem::UserMessage {
                id: "u5".into(),
                content: "导出另一份 HTML 报告".into(),
                timestamp: "10:09".into(),
                references: Vec::new(),
                annotations: Vec::new(),
                images: Vec::new(),
            });
            thread.transcript.push(TranscriptItem::ToolCall(ToolCallRecord {
                id: "t5-no-reply".into(),
                category: ToolCategory::Edit,
                tool_name: "write_file".into(),
                summary: "reports/draft.html".into(),
                status: ToolStatus::Succeeded,
                line_count: Some(10),
                duration_ms: Some(8),
                payload: ToolPayload::Text {
                    detail: "wrote `reports/draft.html`".into(),
                },
                expanded: false,
            }));
        }

        // Unsent draft-only `@` mention must have `source == None` (no dead jump button).
        store.set_draft(
            Some(&active_tid),
            "准备稍后检查 @src/only_in_draft.rs".to_string(),
        );

        let assets = collect_session_assets(&store, Some("/repo"));
        let by_path = |p: &str| {
            assets
                .iter()
                .find(|a| a.display_path == p)
                .unwrap_or_else(|| panic!("missing expected asset {p}"))
        };

        // 1. Multiple edits -> latest produced turn's latest completed reply (`a2-final`).
        let app_src = by_path("src/app.rs")
            .source
            .as_ref()
            .expect("src/app.rs must have source");
        assert_eq!(app_src.source_thread_id, active_tid);
        assert_eq!(app_src.source_host_id, None);
        assert_eq!(app_src.target_item_id.as_deref(), Some("a2-final"));
        assert_eq!(app_src.target_item_seq, Some(9));
        assert!(app_src.tooltip_text().contains(&active_title));
        // End-to-end: aggregated asset source feeds directly into jump plan -> exact row index!
        assert_eq!(
            resolve_library_asset_jump_plan(&store, false, app_src),
            LibraryAssetJumpPlan::RevealInActiveThread {
                thread_id: active_tid.clone(),
                item_id: "a2-final".into(),
                item_seq: Some(9),
                row_index: 8,
            }
        );

        // 2. P1 #2: Turn 1 real write (`t1-write-html` -> `a1`) MUST NOT be clobbered by Turn 2
        //    plain assistant text or read-only command mentioning `reports/latest.html`.
        let html_src = by_path("reports/latest.html")
            .source
            .as_ref()
            .expect("reports/latest.html must have source");
        assert_eq!(html_src.target_item_id.as_deref(), Some("a1"));
        assert_eq!(
            resolve_library_asset_jump_plan(&store, false, html_src),
            LibraryAssetJumpPlan::RevealInActiveThread {
                thread_id: active_tid.clone(),
                item_id: "a1".into(),
                item_seq: Some(4),
                row_index: 3,
            }
        );

        // 2b. Never-written HTML mentioned only in Turn 2 assistant text falls back to `a2-final`.
        let mention_html_src = by_path("reports/mention_only.html")
            .source
            .as_ref()
            .expect("reports/mention_only.html must have fallback mention source");
        assert_eq!(mention_html_src.target_item_id.as_deref(), Some("a2-final"));

        // 3. Referenced-only file -> latest reference turn reply (`a3`).
        let guide_src = by_path("docs/guide.md")
            .source
            .as_ref()
            .expect("docs/guide.md must have source");
        assert_eq!(guide_src.target_item_id.as_deref(), Some("a3"));

        // 4. Streaming turn -> falls back to generating tool call (`t4-stream`).
        let stream_src = by_path("src/in_progress.rs")
            .source
            .as_ref()
            .expect("src/in_progress.rs must have source");
        assert_eq!(stream_src.target_item_id.as_deref(), Some("t4-stream"));

        // 5. Turn without assistant reply yet -> falls back to generating tool call (`t5-no-reply`).
        let draft_html_src = by_path("reports/draft.html")
            .source
            .as_ref()
            .expect("reports/draft.html must have source");
        assert_eq!(draft_html_src.target_item_id.as_deref(), Some("t5-no-reply"));

        // 6. Attached media image in user message -> anchors to `u1`.
        let img_src = by_path("attachments/diagram.png")
            .source
            .as_ref()
            .expect("attachments/diagram.png must have source");
        assert_eq!(img_src.target_item_id.as_deref(), Some("u1"));

        // 7. Unsent draft-only mention -> `source` is `None`.
        assert_eq!(by_path("src/only_in_draft.rs").source, None);
    }

    #[test]
    fn wo_030_confirmed_file_changes_and_archived_history_close_end_to_end_jump_loop() {
        use crate::layout::{LibraryAssetJumpPlan, resolve_library_asset_jump_plan};
        use workbench_core::model::UnifiedDiffFile;

        let mut store = WorkbenchStore::with_demo_data();
        assert!(store.threads.len() >= 2);
        let tid_a = store.threads[0].id.clone();
        let tid_b = store.threads[1].id.clone();
        store.select_thread(&tid_a, None);

        let snap_diff = UnifiedDiffFile::from_unified_diff(
            "src/snapshot_only.rs",
            "@@ -0,0 +1,1 @@\n+pub fn snap() {}\n",
            true,
        );
        let arch_diff = UnifiedDiffFile::from_unified_diff(
            "src/archived_edit.rs",
            "@@ -1,1 +1,2 @@\n fn old() {}\n+fn newer() {}\n",
            true,
        );

        if let Some(thread) = store.active_thread_mut() {
            thread.turn_changes = vec![snap_diff, arch_diff.clone()];
            thread.transcript = vec![
                TranscriptItem::user("u-cur", "继续检查", "10:10"),
                TranscriptItem::assistant("a-cur", "当前页回复", "10:11", false),
            ];
            thread.archived_history_pages = vec![vec![
                TranscriptItem::user("u-old", "修改 archived_edit.rs", "09:50"),
                TranscriptItem::ToolCall(ToolCallRecord {
                    id: "t-old-diff".into(),
                    category: ToolCategory::Edit,
                    tool_name: "apply_patch".into(),
                    summary: "src/archived_edit.rs".into(),
                    status: ToolStatus::Succeeded,
                    line_count: Some(2),
                    duration_ms: Some(9),
                    payload: ToolPayload::Diff {
                        files: vec![arch_diff],
                    },
                    expanded: false,
                }),
                TranscriptItem::assistant("a-old-reply", "已完成 archived_edit 修改", "09:51", false),
            ]];
        }

        let assets = collect_session_assets(&store, Some("/repo"));

        // 1. Snapshot-only confirmed_file_changes entry gets honest thread-only provenance (no fabricated item_id/seq).
        let snap_src = assets
            .iter()
            .find(|a| a.display_path == "src/snapshot_only.rs")
            .and_then(|a| a.source.clone())
            .expect("confirmed_file_changes asset must bind honest thread provenance");
        assert_eq!(snap_src.source_thread_id, tid_a);
        assert_eq!(snap_src.target_item_id, None);
        assert_eq!(snap_src.target_item_seq, None);
        assert!(snap_src.is_valid());
        assert!(!snap_src.has_item_anchor());
        // On the already-active thread, thread-only provenance hides the jump button (no dead click).
        assert!(!snap_src.should_show_jump_button(Some(&tid_a), None));
        // On a different thread, thread-only provenance shows the jump button (switches threads).
        assert!(snap_src.should_show_jump_button(Some(&tid_b), None));
        assert!(snap_src.tooltip_text().starts_with("跳转到对应会话"));

        // Same active thread -> FocusActiveThread (no false Unavailable error).
        assert_eq!(
            resolve_library_asset_jump_plan(&store, false, &snap_src),
            LibraryAssetJumpPlan::FocusActiveThread {
                thread_id: tid_a.clone(),
            }
        );

        // 2. Confirmed change whose write tool lives in archived_history_pages resolves its real archived reply `a-old-reply`.
        let arch_src = assets
            .iter()
            .find(|a| a.display_path == "src/archived_edit.rs")
            .and_then(|a| a.source.clone())
            .expect("archived confirmed_file_changes asset must bind archived reply");
        assert_eq!(arch_src.target_item_id.as_deref(), Some("a-old-reply"));
        assert_eq!(
            resolve_library_asset_jump_plan(&store, false, &arch_src),
            LibraryAssetJumpPlan::LoadInMemoryHistoryInActiveThread {
                thread_id: tid_a.clone(),
                item_id: "a-old-reply".into(),
                item_seq: None,
            }
        );
        // After loading archived history, jump plan lands directly on `a-old-reply`.
        let prepended = store.load_earlier_history_until_item(&tid_a, "a-old-reply");
        assert_eq!(prepended, 3);
        assert_eq!(
            resolve_library_asset_jump_plan(&store, false, &arch_src),
            LibraryAssetJumpPlan::RevealInActiveThread {
                thread_id: tid_a.clone(),
                item_id: "a-old-reply".into(),
                item_seq: None,
                row_index: 2,
            }
        );

        // 3. After switching to another thread `tid_b`, jumping via the aggregated snapshot-only source
        //    switches cleanly back to `tid_a`.
        store.select_thread(&tid_b, None);
        assert_eq!(
            resolve_library_asset_jump_plan(&store, false, &snap_src),
            LibraryAssetJumpPlan::SwitchLocalThread {
                thread_id: tid_a,
                item_id: None,
                item_seq: None,
            }
        );
    }

    #[test]
    fn wo_030_jump_plan_handles_same_thread_older_history_and_cross_session_targets() {
        use crate::layout::{
            LibraryAssetJumpPlan, PendingLibraryAssetJump, resolve_library_asset_jump_plan,
        };

        let mut store = WorkbenchStore::with_demo_data();
        assert!(
            store.threads.len() >= 2,
            "demo store must contain at least two threads for cross-thread tests"
        );
        let tid_a = store.threads[0].id.clone();
        let tid_b = store.threads[1].id.clone();
        store.select_thread(&tid_a, None);

        if let Some(thread) = store.active_thread_mut() {
            thread.transcript = vec![
                TranscriptItem::user("u-10", "hello", "10:00"),
                TranscriptItem::assistant("a-11", "world", "10:01", false),
            ];
            thread.earliest_loaded_seq = Some(10);
            thread.has_older_history = true;
            thread.archived_history_pages = vec![vec![TranscriptItem::assistant(
                "a-older",
                "earlier reply",
                "09:50",
                false,
            )]];
        }
        store.active_thread_item_seqs.insert("u-10".into(), 10);
        store.active_thread_item_seqs.insert("a-11".into(), 11);

        // 1. Same active local thread, item already loaded -> immediate reveal.
        let loaded_source = AssetSourceLocation {
            source_thread_id: tid_a.clone(),
            source_host_id: None,
            source_shared_workspace_id: None,
            source_thread_title: Some("Thread A".into()),
            target_item_id: Some("a-11".into()),
            target_item_seq: Some(11),
        };
        assert_eq!(
            resolve_library_asset_jump_plan(&store, true, &loaded_source),
            LibraryAssetJumpPlan::RevealInActiveThread {
                thread_id: tid_a.clone(),
                item_id: "a-11".into(),
                item_seq: Some(11),
                row_index: 1,
            }
        );

        // 2. Same active local thread, unloaded earlier seq in SQLite mode -> LoadTranscriptUntilSeq.
        let older_source = AssetSourceLocation {
            source_thread_id: tid_a.clone(),
            source_host_id: None,
            source_shared_workspace_id: None,
            source_thread_title: Some("Thread A".into()),
            target_item_id: Some("a-older".into()),
            target_item_seq: Some(4),
        };
        assert_eq!(
            resolve_library_asset_jump_plan(&store, true, &older_source),
            LibraryAssetJumpPlan::LoadEarlierInActiveLocalThread {
                thread_id: tid_a.clone(),
                item_id: "a-older".into(),
                target_seq: 4,
                before_seq: 10,
            }
        );

        // 3. Same active local thread in pure in-memory mode -> LoadInMemoryHistoryInActiveThread.
        assert_eq!(
            resolve_library_asset_jump_plan(&store, false, &older_source),
            LibraryAssetJumpPlan::LoadInMemoryHistoryInActiveThread {
                thread_id: tid_a.clone(),
                item_id: "a-older".into(),
                item_seq: Some(4),
            }
        );

        // 4. Cross-thread jump to another local thread -> SwitchLocalThread.
        let cross_local = AssetSourceLocation {
            source_thread_id: tid_b.clone(),
            source_host_id: None,
            source_shared_workspace_id: None,
            source_thread_title: Some("Thread B".into()),
            target_item_id: Some("b-reply-9".into()),
            target_item_seq: Some(9),
        };
        assert_eq!(
            resolve_library_asset_jump_plan(&store, true, &cross_local),
            LibraryAssetJumpPlan::SwitchLocalThread {
                thread_id: tid_b,
                item_id: Some("b-reply-9".into()),
                item_seq: Some(9),
            }
        );

        // 5. Cross-thread jump to a remote host thread -> OpenRemoteThread.
        let cross_remote = AssetSourceLocation {
            source_thread_id: "remote-tid-1".into(),
            source_host_id: Some("peer-mac".into()),
            source_shared_workspace_id: Some("ws-shared".into()),
            source_thread_title: Some("Remote Session".into()),
            target_item_id: Some("rem-a-3".into()),
            target_item_seq: None,
        };
        assert_eq!(
            resolve_library_asset_jump_plan(&store, true, &cross_remote),
            LibraryAssetJumpPlan::OpenRemoteThread {
                host_id: "peer-mac".into(),
                thread_id: "remote-tid-1".into(),
                shared_workspace_id: Some("ws-shared".into()),
                item_id: Some("rem-a-3".into()),
                item_seq: None,
            }
        );

        // 6. PendingLibraryAssetJump scope matching prevents stale replay across remote/local switches.
        let pending_remote = PendingLibraryAssetJump {
            host_id: Some("peer-mac".into()),
            thread_id: "remote-tid-1".into(),
            item_id: Some("rem-a-3".into()),
        };
        assert!(pending_remote.matches_remote("peer-mac", "remote-tid-1"));
        assert!(!pending_remote.matches_remote("peer-mac", "remote-tid-2"));
        assert!(!pending_remote.matches_remote("peer-other", "remote-tid-1"));
        assert!(!pending_remote.matches_local("remote-tid-1"));
        // Closing or stream-erroring an unrelated remote A must NOT clear pending jump for remote B.
        assert!(!pending_remote.should_clear_on_rejected_operation("OpenRemoteThread(peer-other/remote-tid-9)"));
        assert!(!pending_remote.should_clear_on_rejected_operation("RemoteThreadStream(peer-mac/remote-tid-2)"));
        assert!(pending_remote.should_clear_on_rejected_operation("OpenRemoteThread(peer-mac/remote-tid-1)"));
        assert!(pending_remote.should_clear_on_rejected_operation("RemoteThreadStream(peer-mac/remote-tid-1)"));
        assert!(pending_remote.should_clear_on_rejected_operation("OpenRemoteThread"));
        assert!(!pending_remote.should_clear_on_rejected_operation("LoadTranscriptUntilSeq"));

        // 7. Missing thread in pure in-memory mode & empty thread_id -> Unavailable.
        let missing_local = AssetSourceLocation {
            source_thread_id: "deleted-thread".into(),
            source_host_id: None,
            source_shared_workspace_id: None,
            source_thread_title: None,
            target_item_id: Some("a-1".into()),
            target_item_seq: Some(1),
        };
        assert!(matches!(
            resolve_library_asset_jump_plan(&store, false, &missing_local),
            LibraryAssetJumpPlan::Unavailable(_)
        ));
        let empty_source = AssetSourceLocation {
            source_thread_id: "".into(),
            source_host_id: None,
            source_shared_workspace_id: None,
            source_thread_title: None,
            target_item_id: Some("a-1".into()),
            target_item_seq: None,
        };
        assert!(matches!(
            resolve_library_asset_jump_plan(&store, true, &empty_source),
            LibraryAssetJumpPlan::Unavailable(_)
        ));
    }

    #[test]
    fn wo_030_library_jump_button_icon_exists_in_workbench_icons_allowlist() {
        use gpui::AssetSource as _;

        for icon in [
            LIBRARY_JUMP_TO_SOURCE_ICON,
            IconName::ArrowUpRight,
            IconName::FolderOpen,
        ] {
            let path = icon.path();
            let bytes = crate::WorkbenchIcons
                .load(path.as_ref())
                .expect("WorkbenchIcons::load should not fail")
                .unwrap_or_else(|| {
                    panic!("WorkbenchIcons missing embedded SVG asset for {path}")
                });
            let svg_str = std::str::from_utf8(bytes.as_ref())
                .unwrap_or_else(|_| panic!("asset {path} must be valid UTF-8 SVG"));
            assert!(
                svg_str.contains("<svg") && svg_str.contains("</svg>"),
                "asset {path} must contain valid SVG markup"
            );
        }
    }

    #[test]
    fn wo053_strip_workspace_prefix_handles_windows_case_and_boundary() {
        // Case-insensitive match on Windows drive letter & directory casing.
        assert_eq!(
            strip_workspace_prefix("c:/repo/src/a.rs", "C:/Repo", true),
            Some("src/a.rs")
        );
        // Must respect `/` boundary so `C:/repo` never matches sibling `C:/repo2`.
        assert_eq!(
            strip_workspace_prefix("c:/repo2/src/a.rs", "C:/repo", true),
            None
        );
        // Exact root with no child path returns None.
        assert_eq!(strip_workspace_prefix("c:/repo", "C:/repo", true), None);
        // Drive root (`C:\` -> `C:`).
        assert_eq!(
            strip_workspace_prefix("c:/src/a.rs", "C:", true),
            Some("src/a.rs")
        );
        // Multi-byte UTF-8 boundary must never panic.
        assert_eq!(
            strip_workspace_prefix("c:/测a/b.rs", "C:/测试", true),
            None
        );
        // Unix mode stays case-sensitive.
        assert_eq!(
            strip_workspace_prefix("/repo/src/a.rs", "/Repo", false),
            None
        );
        assert_eq!(
            strip_workspace_prefix("/Repo/src/a.rs", "/Repo", false),
            Some("src/a.rs")
        );

        #[cfg(windows)]
        {
            let (_, display, resolved) =
                normalize_asset_path_and_resolve(r"c:\repo\src\a.rs", Some(r"C:\Repo"), false)
                    .expect("normalized asset");
            assert_eq!(display, "src/a.rs");
            assert_eq!(resolved, Some(PathBuf::from(r"c:\repo\src\a.rs")));
            let asset = make_test_asset(&display, AssetOrigin::Modified, false);
            assert!(asset.is_workspace_relative());

            let (_, outside_display, _) =
                normalize_asset_path_and_resolve(r"c:\repo2\src\a.rs", Some(r"C:\Repo"), false)
                    .expect("outside asset");
            assert_eq!(outside_display, "c:/repo2/src/a.rs");
            let outside_asset = make_test_asset(&outside_display, AssetOrigin::Modified, false);
            assert!(!outside_asset.is_workspace_relative());
        }
    }

    #[test]
    fn wo053_file_path_to_file_url_percent_encodes_utf8_and_reserved_chars() {
        let win_url = file_path_to_file_url(Path::new(
            r#"C:\Users\张三\my proj\a#b?c%d"e<f>g`h.html"#,
        ));
        assert_eq!(
            win_url,
            "file:///C:/Users/%E5%BC%A0%E4%B8%89/my%20proj/a%23b%3Fc%25d%22e%3Cf%3Eg%60h.html"
        );
        assert!(win_url.chars().all(|c| {
            c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_' | '~' | '/' | '%' | ':')
        }));

        let unix_url = file_path_to_file_url(Path::new("/home/张三/demo report/index.html"));
        assert_eq!(
            unix_url,
            "file:///home/%E5%BC%A0%E4%B8%89/demo%20report/index.html"
        );
        assert!(unix_url.chars().all(|c| {
            c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_' | '~' | '/' | '%' | ':')
        }));
    }

    #[test]
    fn wo053_reveal_command_spec_falls_back_to_parent_on_windows_comma_path() {
        let (bin, args) =
            build_reveal_command_spec(Path::new("C:/Work/a,b/report.html"), RevealPlatform::Windows);
        assert_eq!(bin, "explorer.exe");
        assert_eq!(args, vec![r"C:\Work\a,b"]);
    }
}
