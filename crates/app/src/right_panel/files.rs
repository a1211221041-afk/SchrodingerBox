//! Right-panel `Library` asset gallery (`WO-051`) & `V3-17` read-only file preview primitives:
//! - Automatic session asset aggregation (generated/modified files, `@` mentions, read tools,
//!   attached images, and generated HTML/report artifacts) with 4 filter chips (`全部 / 已产生 /
//!   已引用 / 媒体`) and `网格` (2-column 16:10 thumbnails) / `列表` toggle.
//! - Zero-WebView async HTML static snapshot cache keyed by `(path, mtime, len)` under system
//!   cache `thumbs/<hash>.png` via low-priority headless Edge/Chromium (`320×200`), with an
//!   immediate structural HTML skeleton fallback that never blocks the UI thread.
//! - Async raster/SVG thumbnail loading + full-window darkroom lightbox, mini code/Markdown
//!   preview tiles, and cross-platform "直接打开文件" / "打开所在位置" actions.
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

/// Top filter chips in the `Library` tab (`全部 / 已产生 / 已引用 / 媒体`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LibraryFilter {
    #[default]
    All,
    Produced,
    Referenced,
    Media,
}

impl LibraryFilter {
    pub const ALL: [Self; 4] = [Self::All, Self::Produced, Self::Referenced, Self::Media];

    pub const fn label(self) -> &'static str {
        match self {
            Self::All => "全部",
            Self::Produced => "已产生",
            Self::Referenced => "已引用",
            Self::Media => "媒体",
        }
    }

    pub fn matches(self, asset: &SessionAsset) -> bool {
        match self {
            Self::All => true,
            Self::Produced => asset.origin != AssetOrigin::Referenced,
            Self::Referenced => asset.was_referenced,
            Self::Media => asset.kind == AssetKind::Image,
        }
    }
}

/// Display layout mode for the `Library` asset gallery (`网格` default, `列表` compact).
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

/// Coarse rendering category controlling how a Library thumbnail tile is drawn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AssetKind {
    Image,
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
            Self::Image => IconName::Palette,
            Self::Html => IconName::Globe,
            Self::Code => IconName::Code,
            Self::Document | Self::Other => IconName::FileText,
        }
    }

    pub const fn short_type_tag(self) -> &'static str {
        match self {
            Self::Image => "媒体",
            Self::Html => "HTML",
            Self::Code => "代码",
            Self::Document => "文档",
            Self::Other => "文件",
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
}

impl SessionAsset {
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
    #[cfg(not(windows))]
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
            b' ' => encoded.push_str("%20"),
            b'#' => encoded.push_str("%23"),
            b'?' => encoded.push_str("%3F"),
            b'%' => encoded.push_str("%25"),
            b'"' => encoded.push_str("%22"),
            b'<' => encoded.push_str("%3C"),
            b'>' => encoded.push_str("%3E"),
            _ => encoded.push(b as char),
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
            #[cfg(not(windows))]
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

/// Pure testable command spec builder for "打开所在位置" across Windows & Linux.
pub fn build_reveal_command_spec(path: &Path, is_windows: bool) -> (String, Vec<String>) {
    if is_windows {
        let cleaned = strip_windows_verbatim_prefix(path.to_path_buf());
        let win_path = cleaned.to_string_lossy().replace('/', "\\");
        (
            "explorer.exe".to_string(),
            vec![format!("/select,{win_path}")],
        )
    } else {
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
        let mut child = std::process::Command::new("xdg-open")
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

/// Reveals a local file in Windows Explorer (`explorer /select,<path>`) or opens its parent
/// directory on Linux (`xdg-open <parent_dir>`).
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

    #[cfg(windows)]
    {
        let (bin, args) = build_reveal_command_spec(&target, true);
        std::process::Command::new(bin)
            .args(args)
            .spawn()
            .map_err(|e| format!("打开所在位置失败：{e}"))?;
        Ok(())
    }
    #[cfg(not(windows))]
    {
        let (bin, args) = build_reveal_command_spec(&target, false);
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
        let root_norm = root.replace('\\', "/");
        let root_trim = root_norm.trim_end_matches('/');
        let abs_norm = abs.to_string_lossy().replace('\\', "/");
        if let Some(rel) = abs_norm
            .strip_prefix(root_trim)
            .and_then(|s| s.strip_prefix('/'))
        {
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

/// Automatically aggregates all produced and referenced file assets in the current session.
pub fn collect_session_assets(
    store: &workbench_core::model::WorkbenchStore,
    workspace_root: Option<&str>,
) -> Vec<SessionAsset> {
    let is_remote = store.active_remote_thread.is_some();
    let mut order: Vec<String> = Vec::new();
    let mut map: BTreeMap<String, SessionAsset> = BTreeMap::new();

    let mut upsert = |raw_path: &str,
                      origin: AssetOrigin,
                      was_referenced: bool,
                      excerpt: Option<String>,
                      diff_stats: Option<(usize, usize)>,
                      image_attachment: Option<ImageAttachment>| {
        let Some((key, display_path, resolved_path)) =
            normalize_asset_path_and_resolve(raw_path, workspace_root, is_remote)
        else {
            return;
        };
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
                },
            );
        }
    };

    if let Some(thread) = store.active_display_thread() {
        // 1. Confirmed turn/diff file changes (highest-signal produced files).
        for file in thread.confirmed_file_changes() {
            upsert(
                &file.path,
                diff_file_origin(&file),
                false,
                excerpt_from_diff_file(&file),
                Some((file.additions, file.deletions)),
                None,
            );
        }

        // 2. Chronological transcript scan (tool calls, user @ mentions, images, assistant outputs).
        for item in &thread.transcript {
            match item {
                TranscriptItem::UserMessage {
                    content, images, ..
                } => {
                    for mention in extract_at_file_mentions(content) {
                        upsert(&mention, AssetOrigin::Referenced, true, None, None, None);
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
                                );
                            }
                        }
                    }
                    ToolPayload::ReadResult { path, preview, .. } => {
                        let excerpt = (!preview.trim().is_empty()).then(|| preview.clone());
                        upsert(path, AssetOrigin::Referenced, true, excerpt, None, None);
                    }
                    ToolPayload::Text { detail } => {
                        let is_edit =
                            rec.category == ToolCategory::Edit && rec.status.is_succeeded();
                        let is_read = rec.category == ToolCategory::Read;
                        if let Some(art_path) = extract_markdown_artifact_path(rec) {
                            let orig = if is_edit {
                                AssetOrigin::Generated
                            } else {
                                AssetOrigin::Referenced
                            };
                            upsert(&art_path, orig, !is_edit, None, None, None);
                        }
                        if is_edit || is_read {
                            for cand in extract_explicit_file_paths(&rec.summary)
                                .into_iter()
                                .chain(extract_explicit_file_paths(detail))
                            {
                                let orig = if is_edit {
                                    let lower = rec.tool_name.to_ascii_lowercase();
                                    if lower.contains("write")
                                        || lower.contains("create")
                                        || lower.contains("new")
                                    {
                                        AssetOrigin::Generated
                                    } else {
                                        AssetOrigin::Modified
                                    }
                                } else {
                                    AssetOrigin::Referenced
                                };
                                upsert(&cand, orig, is_read, None, None, None);
                            }
                        }
                    }
                    ToolPayload::Command { output, .. } if rec.status.is_succeeded() => {
                        for cand in extract_explicit_file_paths(output) {
                            let kind = AssetKind::from_path(&cand);
                            if matches!(kind, AssetKind::Html | AssetKind::Image) {
                                upsert(&cand, AssetOrigin::Generated, false, None, None, None);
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
                        if exists_locally || matches!(kind, AssetKind::Html | AssetKind::Image) {
                            let origin = if matches!(kind, AssetKind::Html | AssetKind::Image) {
                                AssetOrigin::Generated
                            } else {
                                AssetOrigin::Referenced
                            };
                            upsert(
                                &cand,
                                origin,
                                origin == AssetOrigin::Referenced,
                                None,
                                None,
                                None,
                            );
                        }
                    }
                }
                _ => {}
            }
        }
    }

    // 3. Active composer draft `@` mentions & image attachments.
    let draft_key = store.active_composer_draft_key();
    for mention in extract_at_file_mentions(store.draft_for(draft_key.as_deref())) {
        upsert(&mention, AssetOrigin::Referenced, true, None, None, None);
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
        );
    }

    let mut assets: Vec<SessionAsset> = order
        .into_iter()
        .filter_map(|key| map.remove(&key))
        .collect();
    // Surface visual / produced assets cleanly first (images & HTML first, then generated/modified, then referenced).
    assets.sort_by_key(|a| {
        let visual_rank = match a.kind {
            AssetKind::Image => 0u8,
            AssetKind::Html => 1,
            AssetKind::Code => 2,
            AssetKind::Document => 3,
            AssetKind::Other => 4,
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

#[derive(Clone)]
pub struct CachedSnippetEntry {
    pub fingerprint: Option<(u64, u32, u64)>,
    pub lines: Vec<String>,
    pub heading: Option<String>,
}

/// Interactive state for the v7.2 right panel (`Library` + `上下文`), owned as a GPUI `Entity`
/// inside [`RightPanelFilesState`] so interactions and async snapshot loads work cleanly within
/// `right_panel/{mod.rs, files.rs}` without touching `layout/*`.
#[derive(Default)]
pub struct LibraryPanelState {
    pub active_tab: RightPanelV7Tab,
    pub synced_core_tab: Option<RightPanelTab>,
    pub filter: LibraryFilter,
    pub view_mode: LibraryViewMode,
    pub user_chose_view_mode: bool,
    pub query: String,
    pub selected_asset_key: Option<String>,
    pub visible_start: usize,
    pub scroll: gpui::ScrollHandle,
    pub html_detail_key: Option<String>,
    pub last_thread_key: Option<String>,
    pub dismissed_context_keys: BTreeMap<String, BTreeSet<String>>,
    pub thumb_cache: BTreeMap<String, CachedThumbEntry>,
    pub snippet_cache: BTreeMap<String, CachedSnippetEntry>,
    pub in_flight_thumbs: BTreeSet<String>,
    pub in_flight_snippets: BTreeSet<String>,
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
        self.snippet_cache.clear();
        self.in_flight_thumbs.clear();
        self.in_flight_snippets.clear();
        self.active_html_captures = 0;
        self.tasks.clear();
        self.html_detail_key = None;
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

    pub fn schedule_text_snippet_load(
        &mut self,
        asset_key: String,
        path: PathBuf,
        is_doc: bool,
        shell: WeakEntity<WorkbenchShell>,
        cx: &mut Context<Self>,
    ) {
        if self.in_flight_snippets.contains(&asset_key) {
            return;
        }
        let fp = file_cache_fingerprint(&path);
        if let Some(existing) = self.snippet_cache.get(&asset_key)
            && existing.fingerprint == fp
        {
            return;
        }
        self.in_flight_snippets.insert(asset_key.clone());
        let task_key = format!("snip:{asset_key}");
        let key_cb = asset_key.clone();
        let task = cx.spawn(async move |weak, cx| {
            let parsed = cx
                .background_executor()
                .spawn(async move {
                    let fp = file_cache_fingerprint(&path);
                    let raw = std::fs::read(&path).ok()?;
                    let slice = &raw[..raw.len().min(MAX_SNIPPET_READ_BYTES)];
                    if slice.contains(&0) {
                        return Some((fp, None, Vec::new()));
                    }
                    let text = String::from_utf8_lossy(slice);
                    let (heading, lines) = extract_preview_snippet(&text, is_doc);
                    Some((fp, heading, lines))
                })
                .await;

            let _ = weak.update(cx, |this, cx| {
                this.in_flight_snippets.remove(&key_cb);
                this.tasks.remove(&format!("snip:{key_cb}"));
                let (fp, heading, lines) = parsed.unwrap_or((None, None, Vec::new()));
                this.snippet_cache.insert(
                    key_cb,
                    CachedSnippetEntry {
                        fingerprint: fp,
                        lines,
                        heading,
                    },
                );
                cx.notify();
            });
            let _ = shell.update(cx, |_, cx| cx.notify());
        });
        self.tasks.insert(task_key, task);
    }
}

fn extract_preview_snippet(text: &str, is_doc: bool) -> (Option<String>, Vec<String>) {
    if is_doc {
        let mut non_empty = text.lines().map(str::trim).filter(|l| !l.is_empty());
        let heading = non_empty.next().map(|first| {
            first
                .trim_start_matches('#')
                .trim()
                .chars()
                .take(48)
                .collect::<String>()
        });
        let lines = non_empty
            .take(4)
            .map(|l| l.chars().take(68).collect::<String>())
            .collect();
        (heading, lines)
    } else {
        let lines = text
            .lines()
            .skip_while(|l| l.trim().is_empty())
            .take(5)
            .map(|l| {
                l.replace('\t', "  ")
                    .chars()
                    .take(64)
                    .collect::<String>()
            })
            .collect();
        (None, lines)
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

/// Renders the v7.2 `Library` tab: dual-column 16:10 thumbnail gallery, compact list toggle,
/// 4 filter chips, async HTML snapshot cache & skeleton cards, image darkroom lightbox, and
/// inline code/Markdown preview with V3-11 annotation support.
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

    // 1. If a read-only Markdown/code file preview is open (e.g. from clicking a Library tile or
    //    clicking `[预览]` on a Markdown Artifact), render the full-height preview pane with
    //    `← 返回文件库` navigation.
    let has_preview_area = props.files.preview.is_some()
        || props.files.preview_loading_path.is_some()
        || props.files.preview_error.is_some();
    if has_preview_area && !props.is_remote {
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

    let all_assets = collect_session_assets(props.store, props.workspace_path);

    // Snapshot state from LibraryPanelState without mutating during render.
    let (
        active_filter,
        stored_view_mode,
        user_chose_view_mode,
        query,
        stored_visible_start,
        scroll_handle,
        html_detail_key,
        last_thread_key,
    ) = {
        let lib = library_entity.read(cx);
        (
            lib.filter,
            lib.view_mode,
            lib.user_chose_view_mode,
            lib.query.clone(),
            lib.visible_start,
            lib.scroll.clone(),
            lib.html_detail_key.clone(),
            lib.last_thread_key.clone(),
        )
    };
    // E4: Default to List view below 400 DIP unless the user explicitly toggled Grid/List.
    let view_mode = if props.panel_width < 400.0 && !user_chose_view_mode {
        LibraryViewMode::List
    } else {
        stored_view_mode
    };
    // Exact 16:10 thumbnail height derived from panel width.
    let inner_w = (props.panel_width - 32.0).max(240.0);
    let col_w = ((inner_w - 10.0) / 2.0).max(112.0);
    let thumb_h = (col_w * 10.0 / 16.0).round().clamp(72.0, 156.0);
    // E4: Compute viewport-driven `visible_start` from actual scroll offset so scrolling past
    // item 24 advances the lazy 24-item prefetch window.
    let scroll_y = (-f32::from(scroll_handle.offset().y)).max(0.0);
    let est_row_h = if view_mode == LibraryViewMode::Grid {
        thumb_h + 62.0
    } else {
        52.0
    };
    let visible_start = if view_mode == LibraryViewMode::Grid {
        ((scroll_y / est_row_h).floor() as usize).saturating_mul(2)
    } else {
        (scroll_y / est_row_h).floor() as usize
    };
    if visible_start != stored_visible_start {
        let lib_sync = library_entity.clone();
        cx.defer(move |cx| {
            lib_sync.update(cx, |lib, _| {
                lib.visible_start = visible_start;
            });
        });
    }

    // Reset thread-scoped inline HTML detail when active thread changes (deferred cleanly).
    if last_thread_key.as_deref() != Some(thread_scope.as_str()) {
        let lib_for_defer = library_entity.clone();
        let next_scope = thread_scope.clone();
        cx.defer(move |cx| {
            lib_for_defer.update(cx, |lib, cx| {
                lib.last_thread_key = Some(next_scope);
                lib.html_detail_key = None;
                cx.notify();
            });
        });
    }

    // 2. Inline HTML static-snapshot detail view (matching v7 `inlineReport(a)`).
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

    let q_lower = query.trim().to_ascii_lowercase();
    let filtered: Vec<&SessionAsset> = all_assets
        .iter()
        .filter(|a| {
            active_filter.matches(a)
                && (q_lower.is_empty()
                    || a.name.to_ascii_lowercase().contains(&q_lower)
                    || a.display_path.to_ascii_lowercase().contains(&q_lower))
        })
        .collect();

    // Schedule lazy non-blocking background loads around the current viewport window (max 24/batch, E4).
    // Remote sessions strictly skip ALL local disk reads including attachment thumbnails.
    if !props.is_remote {
        let lib_snap = library_entity.read(cx);
        let mut to_load_images: Vec<(String, PathBuf)> = Vec::new();
        let mut to_load_attachments: Vec<(String, ImageAttachment)> = Vec::new();
        let mut to_load_html: Vec<(String, PathBuf)> = Vec::new();
        let mut to_load_snippets: Vec<(String, PathBuf, bool)> = Vec::new();
        let window_start = visible_start.saturating_sub(2).min(filtered.len());

        for asset in filtered.iter().skip(window_start).take(24) {
            if let Some(ref att) = asset.image_attachment {
                if !lib_snap.thumb_cache.contains_key(&asset.key)
                    && !lib_snap.in_flight_thumbs.contains(&asset.key)
                {
                    to_load_attachments.push((asset.key.clone(), att.clone()));
                }
                continue;
            }
            if view_mode != LibraryViewMode::Grid {
                continue;
            }
            let Some(ref path) = asset.resolved_path else {
                continue;
            };
            match asset.kind {
                AssetKind::Image => {
                    if !lib_snap.thumb_cache.contains_key(&asset.key)
                        && !lib_snap.in_flight_thumbs.contains(&asset.key)
                    {
                        to_load_images.push((asset.key.clone(), path.clone()));
                    }
                }
                AssetKind::Html => {
                    if !lib_snap.thumb_cache.contains_key(&asset.key)
                        && !lib_snap.in_flight_thumbs.contains(&asset.key)
                        && lib_snap.active_html_captures + to_load_html.len()
                            < MAX_CONCURRENT_HTML_CAPTURES
                    {
                        to_load_html.push((asset.key.clone(), path.clone()));
                    }
                }
                AssetKind::Code | AssetKind::Document => {
                    if asset.inline_excerpt.is_none()
                        && !lib_snap.snippet_cache.contains_key(&asset.key)
                        && !lib_snap.in_flight_snippets.contains(&asset.key)
                    {
                        to_load_snippets.push((
                            asset.key.clone(),
                            path.clone(),
                            asset.kind == AssetKind::Document,
                        ));
                    }
                }
                AssetKind::Other => {}
            }
        }
        let _ = lib_snap;

        if !to_load_images.is_empty()
            || !to_load_attachments.is_empty()
            || !to_load_html.is_empty()
            || !to_load_snippets.is_empty()
        {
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
                if !to_load_images.is_empty()
                    || !to_load_html.is_empty()
                    || !to_load_snippets.is_empty()
                {
                    lib_for_defer.update(cx, |lib, cx| {
                        for (k, p) in to_load_images {
                            lib.schedule_image_thumb_load(k, p, shell_for_defer.clone(), cx);
                        }
                        for (k, p) in to_load_html {
                            lib.schedule_html_snapshot_load(
                                k,
                                p,
                                false,
                                shell_for_defer.clone(),
                                cx,
                            );
                        }
                        for (k, p, is_doc) in to_load_snippets {
                            lib.schedule_text_snippet_load(
                                k,
                                p,
                                is_doc,
                                shell_for_defer.clone(),
                                cx,
                            );
                        }
                    });
                }
            });
        }
    }

    // Sticky top header: `会话文件` + `shown / total` + inline search + 4 filter chips + `网格 / 列表` switch.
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
                        .child(format!("{} / {}", filtered.len(), all_assets.len())),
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
                .items_center()
                .gap(px(4.))
                .children(LibraryFilter::ALL.into_iter().enumerate().map(|(ix, f)| {
                    let active = f == active_filter;
                    let lib_click = library_entity.clone();
                    div()
                        .id(("btn-library-filter", ix))
                        .h(px(26.))
                        .px(px(7.))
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
                                cx.notify();
                            });
                            cx.notify();
                        }))
                        .child(f.label())
                }))
                .child(div().flex_1())
                .child(render_view_mode_switch(theme, view_mode, &library_entity, cx)),
        );

    // Snapshot cached thumbs/snippets into owned values so `cx` is not borrowed across child listeners.
    let asset_cache_snapshots: Vec<(Option<CachedThumbEntry>, Option<CachedSnippetEntry>, bool)> = {
        let lib_read = library_entity.read(cx);
        filtered
            .iter()
            .map(|asset| {
                (
                    lib_read.thumb_cache.get(&asset.key).cloned(),
                    lib_read.snippet_cache.get(&asset.key).cloned(),
                    lib_read.in_flight_thumbs.contains(&asset.key),
                )
            })
            .collect()
    };

    let body_content: gpui::AnyElement = if filtered.is_empty() {
        render_library_empty_state(theme, all_assets.is_empty(), active_filter, props.is_remote)
            .into_any_element()
    } else if view_mode == LibraryViewMode::Grid {
        let mut grid_rows = Vec::new();
        for (row_ix, chunk) in filtered.chunks(2).enumerate() {
            let left_idx = row_ix * 2;
            let (ref left_thumb, ref left_snip, left_loading) = asset_cache_snapshots[left_idx];
            let left_tile = render_grid_asset_card(
                theme,
                chunk[0],
                left_idx,
                active_filter,
                thumb_h,
                left_thumb.as_ref(),
                left_snip.as_ref(),
                left_loading,
                &library_entity,
                &lightbox_entity,
                props.is_remote,
                props.shell.clone(),
                cx,
            );
            let right_tile = if let Some(right_asset) = chunk.get(1) {
                let right_idx = left_idx + 1;
                let (ref right_thumb, ref right_snip, right_loading) =
                    asset_cache_snapshots[right_idx];
                render_grid_asset_card(
                    theme,
                    right_asset,
                    right_idx,
                    active_filter,
                    thumb_h,
                    right_thumb.as_ref(),
                    right_snip.as_ref(),
                    right_loading,
                    &library_entity,
                    &lightbox_entity,
                    props.is_remote,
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
        div()
            .id("library-asset-grid")
            .w_full()
            .flex()
            .flex_col()
            .gap(px(10.))
            .children(grid_rows)
            .into_any_element()
    } else {
        div()
            .id("library-asset-list")
            .w_full()
            .flex()
            .flex_col()
            .children(filtered.iter().enumerate().map(|(ix, asset)| {
                let thumb_img = asset_cache_snapshots[ix]
                    .0
                    .as_ref()
                    .and_then(|e| e.image.clone());
                render_list_asset_row(
                    theme,
                    asset,
                    ix,
                    active_filter,
                    thumb_img,
                    &library_entity,
                    &lightbox_entity,
                    props.is_remote,
                    cx,
                )
            }))
            .into_any_element()
    };

    div()
        .id("right-panel-library-tab")
        .size_full()
        .flex()
        .flex_col()
        .overflow_hidden()
        .child(header_bar)
        .when(props.is_remote, |col| {
            let sig = theme.signal(SignalPriority::Pending);
            col.child(
                div()
                    .px(px(14.))
                    .py(px(6.))
                    .bg(sig.bg)
                    .border_b_1()
                    .border_color(sig.border)
                    .text_size(theme.fonts.micro_label())
                    .text_color(sig.ink)
                    .child(match props.remote_host_label {
                        Some(host) => format!("远端会话（{host}）· 仅展示会话记录，已禁用本机磁盘读取"),
                        None => REMOTE_FILE_BROWSE_BLOCKED_MESSAGE.to_string(),
                    }),
            )
        })
        .child(
            div()
                .id("library-assets-scroll")
                .flex_1()
                .min_h(px(0.))
                .overflow_y_scroll()
                .track_scroll(&scroll_handle)
                .px(px(16.))
                .py(px(12.))
                .child(body_content),
        )
        .into_any_element()
}

fn render_view_mode_switch(
    theme: &GpuiTheme,
    view_mode: LibraryViewMode,
    library_entity: &Entity<LibraryPanelState>,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    let lib_grid = library_entity.clone();
    let lib_list = library_entity.clone();
    let is_grid = view_mode == LibraryViewMode::Grid;

    let grid_glyph = |color: Hsla| {
        div()
            .w(px(12.))
            .h(px(12.))
            .flex()
            .flex_col()
            .justify_between()
            .child(
                div()
                    .flex()
                    .justify_between()
                    .child(div().size(px(5.)).rounded(px(1.5)).border_1().border_color(color))
                    .child(div().size(px(5.)).rounded(px(1.5)).border_1().border_color(color)),
            )
            .child(
                div()
                    .flex()
                    .justify_between()
                    .child(div().size(px(5.)).rounded(px(1.5)).border_1().border_color(color))
                    .child(div().size(px(5.)).rounded(px(1.5)).border_1().border_color(color)),
            )
    };

    let list_glyph = |color: Hsla| {
        div()
            .w(px(12.))
            .h(px(11.))
            .flex()
            .flex_col()
            .justify_between()
            .child(div().w_full().h(px(1.5)).rounded(px(1.)).bg(color))
            .child(div().w_full().h(px(1.5)).rounded(px(1.)).bg(color))
            .child(div().w(px(9.)).h(px(1.5)).rounded(px(1.)).bg(color))
    };

    div()
        .id("library-view-switch")
        .p(px(2.))
        .rounded(px(8.))
        .bg(theme.inset)
        .border_1()
        .border_color(theme.line)
        .flex()
        .items_center()
        .gap(px(2.))
        .flex_shrink_0()
        .child(
            div()
                .id("btn-library-view-grid")
                .w(px(26.))
                .h(px(22.))
                .rounded(px(5.))
                .cursor_pointer()
                .when(is_grid, |b| {
                    b.bg(theme.raised)
                        .border_1()
                        .border_color(theme.line)
                        .shadow(theme.sh_xs.clone())
                })
                .hover(|s| s.bg(theme.hover))
                .flex()
                .items_center()
                .justify_center()
                .on_click(cx.listener(move |_, _, _, cx| {
                    lib_grid.update(cx, |lib, cx| {
                        lib.view_mode = LibraryViewMode::Grid;
                        lib.user_chose_view_mode = true;
                        cx.notify();
                    });
                    cx.notify();
                }))
                .child(grid_glyph(if is_grid {
                    theme.text
                } else {
                    theme.text_muted
                })),
        )
        .child(
            div()
                .id("btn-library-view-list")
                .w(px(26.))
                .h(px(22.))
                .rounded(px(5.))
                .cursor_pointer()
                .when(!is_grid, |b| {
                    b.bg(theme.raised)
                        .border_1()
                        .border_color(theme.line)
                        .shadow(theme.sh_xs.clone())
                })
                .hover(|s| s.bg(theme.hover))
                .flex()
                .items_center()
                .justify_center()
                .on_click(cx.listener(move |_, _, _, cx| {
                    lib_list.update(cx, |lib, cx| {
                        lib.view_mode = LibraryViewMode::List;
                        lib.user_chose_view_mode = true;
                        cx.notify();
                    });
                    cx.notify();
                }))
                .child(list_glyph(if !is_grid {
                    theme.text
                } else {
                    theme.text_muted
                })),
        )
}

#[allow(clippy::too_many_arguments)]
fn render_grid_asset_card(
    theme: &GpuiTheme,
    asset: &SessionAsset,
    ix: usize,
    active_filter: LibraryFilter,
    thumb_h: f32,
    thumb_entry: Option<&CachedThumbEntry>,
    snippet_entry: Option<&CachedSnippetEntry>,
    is_loading: bool,
    library_entity: &Entity<LibraryPanelState>,
    lightbox_entity: &Entity<LibraryLightbox>,
    is_remote: bool,
    shell: WeakEntity<WorkbenchShell>,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement + use<> {
    let origin = asset.display_origin(active_filter);

    let preview_surface = render_tile_preview_surface(
        theme,
        asset,
        thumb_h,
        thumb_entry,
        snippet_entry,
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
        .border_color(theme.line)
        .shadow(theme.sh_xs.clone())
        .overflow_hidden()
        .hover(|s| s.border_color(theme.line_strong))
        .flex()
        .flex_col()
        // 16:10 thumbnail preview button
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
                            cx,
                        )),
                ),
        )
}

#[allow(clippy::too_many_arguments)]
fn render_list_asset_row(
    theme: &GpuiTheme,
    asset: &SessionAsset,
    ix: usize,
    active_filter: LibraryFilter,
    click_thumb_img: Option<Arc<Image>>,
    library_entity: &Entity<LibraryPanelState>,
    lightbox_entity: &Entity<LibraryLightbox>,
    is_remote: bool,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement + use<> {
    let origin = asset.display_origin(active_filter);
    let icon_color = match asset.kind {
        AssetKind::Image => theme.brand,
        AssetKind::Html => theme.caution,
        AssetKind::Code => theme.signal(SignalPriority::Running).ink,
        AssetKind::Document | AssetKind::Other => theme.text_muted,
    };
    let click_asset = asset.clone();
    let click_lib = library_entity.clone();
    let click_lb = lightbox_entity.clone();
    let weak_shell = cx.weak_entity();

    div()
        .id(("library-list-row", ix))
        .w_full()
        .py(px(9.))
        .border_b_1()
        .border_color(theme.line)
        .flex()
        .items_center()
        .gap(px(10.))
        .child(
            div()
                .id(("library-list-open", ix))
                .flex_1()
                .min_w(px(0.))
                .cursor_pointer()
                .rounded(theme.r_control)
                .hover(|s| s.bg(theme.hover))
                .p(px(2.))
                .flex()
                .items_center()
                .gap(px(10.))
                .on_click(cx.listener(move |this, _, window, cx| {
                    open_library_asset_preview(
                        this,
                        &click_asset,
                        click_thumb_img.clone(),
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
                        .w(px(32.))
                        .h(px(36.))
                        .flex_shrink_0()
                        .rounded(px(7.))
                        .bg(theme.panel)
                        .border_1()
                        .border_color(theme.line)
                        .shadow(theme.sh_xs.clone())
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(
                            svg()
                                .path(asset.kind.icon_name().path())
                                .size(px(16.))
                                .text_color(icon_color),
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
                                .flex()
                                .items_center()
                                .gap(px(6.))
                                .child(
                                    div()
                                        .min_w(px(0.))
                                        .text_size(theme.fonts.caption())
                                        .font_weight(gpui::FontWeight::MEDIUM)
                                        .text_color(theme.text)
                                        .truncate()
                                        .child(asset.name.clone()),
                                )
                                .child(render_origin_badge(theme, origin)),
                        )
                        .child(
                            div()
                                .font(theme.fonts.mono_font.clone())
                                .text_size(theme.fonts.micro_label())
                                .text_color(theme.text_faint)
                                .truncate()
                                .child(asset.display_path.clone()),
                        ),
                ),
        )
        .child(render_asset_quick_actions(
            theme, asset, ix, "list", is_remote, cx,
        ))
}

fn render_tile_preview_surface(
    theme: &GpuiTheme,
    asset: &SessionAsset,
    thumb_h: f32,
    thumb_entry: Option<&CachedThumbEntry>,
    snippet_entry: Option<&CachedSnippetEntry>,
    is_loading: bool,
) -> gpui::AnyElement {
    match asset.kind {
        AssetKind::Image => {
            if let Some(image) = thumb_entry.and_then(|e| e.image.clone()) {
                return div()
                    .relative()
                    .size_full()
                    .child(
                        img(image)
                            .w_full()
                            .h(px(thumb_h))
                            .object_fit(ObjectFit::Cover),
                    )
                    .child(render_corner_badge(
                        theme,
                        asset
                            .resolved_path
                            .as_ref()
                            .and_then(|p| p.extension())
                            .and_then(|e| e.to_str())
                            .map(|s| s.to_ascii_uppercase())
                            .unwrap_or_else(|| "IMG".to_string()),
                    ))
                    .into_any_element();
            }
            div()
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
                        .child(if is_loading { "异步解码中…" } else { "媒体预览" }),
                )
                .into_any_element()
        }
        AssetKind::Html => {
            if let Some(image) = thumb_entry.and_then(|e| e.image.clone()) {
                return div()
                    .relative()
                    .size_full()
                    .child(
                        img(image)
                            .w_full()
                            .h(px(thumb_h))
                            .object_fit(ObjectFit::Cover),
                    )
                    .child(render_corner_badge(theme, "静态快照缓存".to_string()))
                    .into_any_element();
            }
            // Immediate refined HTML structural skeleton card (zero WebView, never blocks UI).
            let skeleton = thumb_entry.and_then(|e| e.html_skeleton.as_ref());
            let title = skeleton
                .map(|s| s.title.clone())
                .unwrap_or_else(|| asset.name.clone());
            let sub_lines: Vec<String> = skeleton
                .map(|s| {
                    s.headings
                        .iter()
                        .chain(s.lines.iter())
                        .take(3)
                        .cloned()
                        .collect()
                })
                .unwrap_or_default();
            let badge_label = if is_loading {
                "快照生成中"
            } else {
                "HTML 骨架"
            };
            div()
                .relative()
                .size_full()
                .p(px(7.))
                .flex()
                .flex_col()
                .gap(px(4.))
                // Mini browser bar chrome
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(3.))
                        .pb(px(3.))
                        .border_b_1()
                        .border_color(theme.line)
                        .child(div().size(px(5.)).rounded_full().bg(theme.bad.opacity(0.65)))
                        .child(
                            div()
                                .size(px(5.))
                                .rounded_full()
                                .bg(theme.caution.opacity(0.65)),
                        )
                        .child(div().size(px(5.)).rounded_full().bg(theme.good.opacity(0.65)))
                        .child(
                            div()
                                .ml(px(4.))
                                .flex_1()
                                .min_w(px(0.))
                                .text_size(theme.fonts.engine_badge())
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(theme.brand)
                                .truncate()
                                .child(title),
                        ),
                )
                .when(sub_lines.is_empty(), |card| {
                    card.child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(5.))
                            .pt(px(3.))
                            .child(
                                div()
                                    .w(gpui::relative(0.82))
                                    .h(px(6.))
                                    .rounded(px(3.))
                                    .bg(theme.raised),
                            )
                            .child(
                                div()
                                    .w(gpui::relative(0.64))
                                    .h(px(6.))
                                    .rounded(px(3.))
                                    .bg(theme.raised),
                            )
                            .child(
                                div()
                                    .w(gpui::relative(0.48))
                                    .h(px(6.))
                                    .rounded(px(3.))
                                    .bg(theme.raised),
                            ),
                    )
                })
                .children(sub_lines.into_iter().map(|line| {
                    div()
                        .text_size(theme.fonts.engine_badge())
                        .text_color(theme.text_muted)
                        .truncate()
                        .child(line)
                }))
                .child(render_corner_badge(theme, badge_label.to_string()))
                .into_any_element()
        }
        AssetKind::Code => {
            let lines: Vec<String> = snippet_entry
                .map(|s| s.lines.clone())
                .filter(|l| !l.is_empty())
                .or_else(|| {
                    asset
                        .inline_excerpt
                        .as_deref()
                        .map(|t| extract_preview_snippet(t, false).1)
                })
                .unwrap_or_default();

            if lines.is_empty() {
                return render_minimal_path_placeholder(theme, asset.kind, "仅记录路径")
                    .into_any_element();
            }

            div()
                .relative()
                .size_full()
                .px(px(6.))
                .py(px(6.))
                .font(theme.fonts.mono_font.clone())
                .text_size(theme.fonts.engine_badge())
                .line_height(px(14.))
                .flex()
                .flex_col()
                .gap(px(1.))
                .overflow_hidden()
                .children(lines.into_iter().take(5).enumerate().map(|(ln, line)| {
                    let line_color = classify_mini_code_line_color(theme, &line);
                    div()
                        .w_full()
                        .flex()
                        .items_center()
                        .gap(px(5.))
                        .overflow_hidden()
                        .child(
                            div()
                                .w(px(12.))
                                .flex_shrink_0()
                                .text_color(theme.text_ghost)
                                .child(format!("{}", ln + 1)),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.))
                                .text_color(line_color)
                                .truncate()
                                .child(line),
                        )
                }))
                .when_some(asset.diff_stats, |tile, (add, del)| {
                    tile.child(render_corner_badge(theme, format!("+{add} -{del}")))
                })
                .into_any_element()
        }
        AssetKind::Document => {
            let (heading, lines) = if let Some(snip) = snippet_entry
                && (snip.heading.is_some() || !snip.lines.is_empty())
            {
                (snip.heading.clone(), snip.lines.clone())
            } else if let Some(ref excerpt) = asset.inline_excerpt {
                extract_preview_snippet(excerpt, true)
            } else {
                (None, Vec::new())
            };

            if heading.is_none() && lines.is_empty() {
                return render_minimal_path_placeholder(theme, asset.kind, "仅记录路径")
                    .into_any_element();
            }

            div()
                .size_full()
                .px(px(8.))
                .py(px(6.))
                .flex()
                .flex_col()
                .gap(px(3.))
                .overflow_hidden()
                .child(
                    div()
                        .pb(px(3.))
                        .border_b_1()
                        .border_color(theme.line_strong)
                        .text_size(theme.fonts.micro_label())
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(theme.brand)
                        .truncate()
                        .child(heading.unwrap_or_else(|| asset.name.clone())),
                )
                .children(lines.into_iter().take(3).map(|line| {
                    div()
                        .text_size(theme.fonts.engine_badge())
                        .text_color(theme.text_muted)
                        .truncate()
                        .child(line)
                }))
                .into_any_element()
        }
        AssetKind::Other => {
            render_minimal_path_placeholder(theme, asset.kind, asset.kind.short_type_tag())
                .into_any_element()
        }
    }
}

fn classify_mini_code_line_color(theme: &GpuiTheme, line: &str) -> Hsla {
    let t = line.trim_start();
    if t.starts_with("//") || t.starts_with('#') || t.starts_with("--") {
        theme.text_faint
    } else if t.starts_with("pub ")
        || t.starts_with("fn ")
        || t.starts_with("struct ")
        || t.starts_with("enum ")
        || t.starts_with("impl ")
        || t.starts_with("use ")
        || t.starts_with("let ")
        || t.starts_with("const ")
        || t.starts_with("export ")
        || t.starts_with("import ")
        || t.starts_with("CREATE ")
    {
        theme.signal(SignalPriority::Running).ink
    } else if t.contains('"') || t.contains('\'') {
        theme.good_ink
    } else {
        theme.text_muted
    }
}

fn render_minimal_path_placeholder(
    theme: &GpuiTheme,
    kind: AssetKind,
    label: &'static str,
) -> impl IntoElement {
    div()
        .size_full()
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .gap(px(4.))
        .child(
            svg()
                .path(kind.icon_name().path())
                .size(px(16.))
                .text_color(theme.text_faint),
        )
        .child(
            div()
                .text_size(theme.fonts.engine_badge())
                .text_color(theme.text_faint)
                .child(label),
        )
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
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement + use<> {
    let open_path = asset.resolved_path.clone();
    let reveal_path = asset.resolved_path.clone();
    let open_rel = asset
        .is_workspace_relative()
        .then(|| asset.display_path.clone());
    let name_open = asset.name.clone();
    let name_reveal = asset.name.clone();

    div()
        .flex()
        .items_center()
        .gap(px(2.))
        .flex_shrink_0()
        // Action 1: Direct open file (OS default app, fallback to inline preview)
        .child(
            div()
                .id(SharedString::from(format!("btn-asset-open-{scope}-{ix}")))
                .w(px(24.))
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
                .w(px(24.))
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
                shell_this.show_toast(
                    ToastTone::Info,
                    REMOTE_FILE_BROWSE_BLOCKED_MESSAGE,
                    cx,
                );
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
    filter: LibraryFilter,
    is_remote: bool,
) -> impl IntoElement {
    let title = if no_assets_at_all {
        "当前会话暂无文件资产"
    } else {
        match filter {
            LibraryFilter::All => "当前会话暂无文件资产",
            LibraryFilter::Produced => "暂无已产生的文件",
            LibraryFilter::Referenced => "暂无已引用的文件",
            LibraryFilter::Media => "暂无图片或媒体文件",
        }
    };
    let subtitle = if is_remote {
        "远端会话仅汇总消息与工具记录中的文件引用。"
    } else if no_assets_at_all {
        "会话中新建/修改的代码、生成的 HTML 报告、图片以及 @ 引用的文件都会自动汇集于此。"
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
    fn wo051_reveal_command_spec_matches_windows_and_linux_conventions() {
        let (win_bin, win_args) =
            build_reveal_command_spec(Path::new("C:/Work/reports/preview.html"), true);
        assert_eq!(win_bin, "explorer.exe");
        assert_eq!(win_args, vec![r"/select,C:\Work\reports\preview.html"]);

        let (lin_bin, lin_args) =
            build_reveal_command_spec(Path::new("/home/dev/reports/preview.html"), false);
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
}
