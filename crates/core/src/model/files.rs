//! Pure, GPUI-free domain logic for the right-panel read-only lazy workspace file tree,
//! bounded file/Markdown Artifact preview, and path-traversal safety guards (`V3-17`).
//!
//! Strict v3 invariants:
//! - Strictly read-only: NEVER writes, edits, saves, or deletes workspace files.
//! - Strictly single-level lazy directory reads (`std::fs::read_dir` on one directory only);
//!   NEVER performs whole-repo recursive traversal and NEVER installs filesystem watchers.
//! - Strictly local-workspace only: remote host threads are hard-blocked with
//!   [`REMOTE_FILE_BROWSE_BLOCKED_MESSAGE`].
//! - Strictly bounded reads (`DEFAULT_MAX_FILE_PREVIEW_BYTES = 512 KiB`) with binary detection
//!   and canonical workspace-root confinement against `..` / symlink escapes.

use std::fmt;
use std::fs::File;
use std::io::Read as _;
use std::path::{Component, Path, PathBuf};

use crate::theme::ToolCategory;

use super::cards::{ToolCallRecord, ToolPayload};
use super::mention::is_ignored_workspace_dir;

/// Safe upper bound for single-file read-only preview (512 KiB).
pub const DEFAULT_MAX_FILE_PREVIEW_BYTES: usize = 512 * 1024;
/// Upper bound on direct entries returned for a single directory expansion.
pub const DEFAULT_MAX_DIR_CHILDREN: usize = 500;
/// Stable `DraftAnnotation::target_item_id` prefix for right-panel file/Artifact previews (`V3-17`).
pub const FILE_PREVIEW_ANNOTATION_TARGET_PREFIX: &str = "file-preview:";
/// Mandatory user-facing message displayed when a remote host thread is active (`V3-17`).
pub const REMOTE_FILE_BROWSE_BLOCKED_MESSAGE: &str = "v3 仅支持本机工作区只读文件浏览";

/// Known binary file extensions rejected immediately without decoding as text.
const KNOWN_BINARY_EXTENSIONS: &[&str] = &[
    "png", "jpg", "jpeg", "gif", "webp", "bmp", "ico", "tiff", "tif", "avif", "psd", "pdf",
    "zip", "tar", "gz", "tgz", "bz2", "xz", "7z", "rar", "zst", "exe", "dll", "pdb", "so",
    "dylib", "a", "lib", "obj", "o", "class", "jar", "wasm", "bin", "dat", "sqlite", "sqlite3",
    "db", "mp3", "wav", "ogg", "flac", "mp4", "mkv", "mov", "avi", "webm", "ttf", "otf", "woff",
    "woff2", "eot", "pyc", "pyo", "rlib", "rmeta",
];

/// Errors produced by bounded read-only workspace browsing and preview loading.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileBrowseError {
    RemoteSessionUnsupported,
    EmptyWorkspaceRoot,
    WorkspaceNotFound(String),
    InvalidRelativePath(String),
    PathEscapesWorkspace(String),
    NotFound(String),
    NotADirectory(String),
    NotAFile(String),
    Io(String),
}

impl fmt::Display for FileBrowseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::RemoteSessionUnsupported => write!(f, "{REMOTE_FILE_BROWSE_BLOCKED_MESSAGE}"),
            Self::EmptyWorkspaceRoot => write!(f, "尚未选择本机工作区"),
            Self::WorkspaceNotFound(path) => write!(f, "工作区目录不存在：{path}"),
            Self::InvalidRelativePath(path) => write!(f, "非法路径：{path}"),
            Self::PathEscapesWorkspace(path) => {
                write!(f, "路径越界，已拒绝访问工作区外位置：{path}")
            }
            Self::NotFound(path) => write!(f, "文件或目录不存在：{path}"),
            Self::NotADirectory(path) => write!(f, "目标不是目录：{path}"),
            Self::NotAFile(path) => write!(f, "目标不是普通文件：{path}"),
            Self::Io(msg) => write!(f, "读取失败：{msg}"),
        }
    }
}

impl std::error::Error for FileBrowseError {}

/// Entry kind for one direct child returned by lazy single-level directory expansion.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileTreeNodeKind {
    Directory,
    File,
}

/// One direct child inside a workspace directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileTreeEntry {
    pub relative_path: String,
    pub name: String,
    pub kind: FileTreeNodeKind,
    pub size_bytes: Option<u64>,
}

/// Result of one non-recursive single-level directory listing.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct WorkspaceDirListing {
    pub dir_relative_path: String,
    pub entries: Vec<FileTreeEntry>,
    pub skipped_ignored_dirs: usize,
    pub truncated: bool,
}

/// Classified read-only preview payload for a single file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FilePreviewContent {
    Markdown {
        raw_markdown: String,
    },
    Code {
        language: String,
        raw_code: String,
        fenced_markdown: String,
    },
    PlainText {
        raw_text: String,
        fenced_markdown: String,
    },
    Binary {
        reason: String,
    },
}

/// Loaded read-only file or Markdown Artifact preview ready for right-panel `TextView` rendering.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FilePreviewDocument {
    pub workspace_root: String,
    /// Workspace-relative POSIX path when `is_workspace_relative == true`, or canonical absolute
    /// path for trusted out-of-workspace agy brain Markdown artifacts.
    pub relative_path: String,
    pub display_name: String,
    pub is_workspace_relative: bool,
    pub total_bytes: u64,
    pub truncated: bool,
    pub content: FilePreviewContent,
}

impl FilePreviewDocument {
    /// Stable annotation target ID matching `DraftAnnotation::target_item_id`.
    pub fn annotation_target_id(&self) -> String {
        format!("{FILE_PREVIEW_ANNOTATION_TARGET_PREFIX}{}", self.relative_path)
    }

    /// Markdown text passed to `TextViewState::markdown` (raw Markdown for `.md`, fenced code for
    /// code/plain-text files so `gpui-component` `syntect` highlights code automatically).
    pub fn text_view_markdown(&self) -> Option<&str> {
        match &self.content {
            FilePreviewContent::Markdown { raw_markdown } => Some(raw_markdown.as_str()),
            FilePreviewContent::Code {
                fenced_markdown, ..
            } => Some(fenced_markdown.as_str()),
            FilePreviewContent::PlainText {
                fenced_markdown, ..
            } => Some(fenced_markdown.as_str()),
            FilePreviewContent::Binary { .. } => None,
        }
    }

    pub fn is_markdown(&self) -> bool {
        matches!(self.content, FilePreviewContent::Markdown { .. })
    }

    pub fn is_binary(&self) -> bool {
        matches!(self.content, FilePreviewContent::Binary { .. })
    }

    pub fn badge_label(&self) -> String {
        match &self.content {
            FilePreviewContent::Markdown { .. } => "Markdown".to_string(),
            FilePreviewContent::Code { language, .. } => language.clone(),
            FilePreviewContent::PlainText { .. } => "纯文本".to_string(),
            FilePreviewContent::Binary { .. } => "二进制".to_string(),
        }
    }

    /// Constructs a read-only preview document directly from remote Peer RPC text without ever
    /// accessing the controller's local filesystem (`WO-119C-2`).
    pub fn from_remote_preview(
        relative_path: String,
        content: String,
        total_bytes: u64,
        truncated: bool,
        is_binary: bool,
    ) -> Self {
        let display_name = Path::new(&relative_path)
            .file_name()
            .and_then(|n| n.to_str())
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| relative_path.clone());
        let preview_content = if is_binary {
            FilePreviewContent::Binary {
                reason: format!(
                    "远端二进制文件，不支持只读文本预览（{}）",
                    format_file_size_label(total_bytes)
                ),
            }
        } else if is_markdown_path(&relative_path) {
            FilePreviewContent::Markdown {
                raw_markdown: content,
            }
        } else if let Some(lang) = infer_syntect_language_for_path(&relative_path) {
            let fenced_markdown = wrap_code_as_markdown_fence(lang, &content);
            FilePreviewContent::Code {
                language: lang.to_string(),
                raw_code: content,
                fenced_markdown,
            }
        } else {
            let fenced_markdown = wrap_code_as_markdown_fence("text", &content);
            FilePreviewContent::PlainText {
                raw_text: content,
                fenced_markdown,
            }
        };
        Self {
            workspace_root: String::new(),
            relative_path,
            display_name,
            is_workspace_relative: true,
            total_bytes,
            truncated,
            content: preview_content,
        }
    }
}

/// Extracts the previewed file path from a `file-preview:<path>` annotation target ID.
pub fn parse_file_preview_annotation_target(target_item_id: &str) -> Option<&str> {
    target_item_id
        .strip_prefix(FILE_PREVIEW_ANNOTATION_TARGET_PREFIX)
        .filter(|rest| !rest.trim().is_empty())
}

/// Formats a compact human-readable file byte size (`128 B`, `4.2 KiB`, `1.5 MiB`).
pub fn format_file_size_label(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    if bytes < 1024 {
        format!("{bytes} B")
    } else if (bytes as f64) < MIB {
        format!("{:.1} KiB", bytes as f64 / KIB)
    } else {
        format!("{:.2} MiB", bytes as f64 / MIB)
    }
}

/// Returns `true` when `path` ends with a Markdown document extension (`.md`, `.markdown`, `.mdx`).
pub fn is_markdown_path(path: &str) -> bool {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return false;
    }
    let ext = Path::new(trimmed)
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase());
    matches!(ext.as_deref(), Some("md" | "markdown" | "mdx"))
}

/// Infers a `gpui-component` `syntect` language token for `path`, or `None` for plain text.
pub fn infer_syntect_language_for_path(path: &str) -> Option<&'static str> {
    let p = Path::new(path.trim());
    if let Some(name) = p.file_name().and_then(|n| n.to_str()) {
        let lower_name = name.to_ascii_lowercase();
        match lower_name.as_str() {
            "dockerfile" => return Some("dockerfile"),
            "makefile" | "gnumakefile" => return Some("make"),
            "cargo.lock" => return Some("toml"),
            "cmakelists.txt" => return Some("cmake"),
            ".gitignore" | ".gitattributes" | ".editorconfig" => return Some("ini"),
            _ => {}
        }
    }

    let ext = p.extension()?.to_str()?.to_ascii_lowercase();
    let lang = match ext.as_str() {
        "rs" => "rust",
        "toml" => "toml",
        "ts" | "mts" | "cts" => "ts",
        "tsx" => "tsx",
        "js" | "mjs" | "cjs" => "js",
        "jsx" => "jsx",
        "py" | "pyi" => "python",
        "json" => "json",
        "jsonc" => "jsonc",
        "yaml" | "yml" => "yaml",
        "sh" | "bash" | "zsh" => "bash",
        "ps1" | "psm1" | "psd1" => "powershell",
        "bat" | "cmd" => "batch",
        "go" => "go",
        "c" | "h" => "c",
        "cc" | "cpp" | "cxx" | "hpp" | "hh" | "hxx" => "cpp",
        "cs" => "csharp",
        "java" => "java",
        "kt" | "kts" => "kotlin",
        "swift" => "swift",
        "rb" => "ruby",
        "php" => "php",
        "html" | "htm" => "html",
        "css" => "css",
        "scss" | "sass" => "scss",
        "less" => "less",
        "sql" => "sql",
        "xml" | "svg" | "xaml" | "csproj" | "plist" => "xml",
        "lua" => "lua",
        "zig" => "zig",
        "diff" | "patch" => "diff",
        "ini" | "cfg" | "conf" | "env" => "ini",
        "graphql" | "gql" => "graphql",
        "proto" => "protobuf",
        "dockerfile" => "dockerfile",
        "cmake" => "cmake",
        "vue" => "html",
        "svelte" => "html",
        _ => return None,
    };
    Some(lang)
}

/// Wraps source code or plain text in a collision-free Markdown fenced code block so
/// `gpui_component::text::TextView` routes it through the `syntect` syntax highlighter.
pub fn wrap_code_as_markdown_fence(language: &str, code: &str) -> String {
    let mut max_run = 0usize;
    let mut current_run = 0usize;
    for ch in code.chars() {
        if ch == '`' {
            current_run += 1;
            max_run = max_run.max(current_run);
        } else {
            current_run = 0;
        }
    }
    let fence_len = (max_run + 1).max(3);
    let fence: String = "`".repeat(fence_len);
    let normalized = code.replace("\r\n", "\n");
    let trailing_newline = if normalized.ends_with('\n') { "" } else { "\n" };
    format!("{fence}{language}\n{normalized}{trailing_newline}{fence}")
}

/// Normalizes a relative path under a workspace root and rejects any parent traversal (`..`),
/// absolute prefix/root, or NUL character. Returns `""` for the workspace root itself when
/// `allow_empty` is `true`.
fn sanitize_relative_path(raw: &str, allow_empty: bool) -> Result<String, FileBrowseError> {
    if raw.contains('\0') {
        return Err(FileBrowseError::InvalidRelativePath(raw.to_string()));
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "." || trimmed == "./" || trimmed == ".\\" {
        if allow_empty {
            return Ok(String::new());
        }
        return Err(FileBrowseError::InvalidRelativePath(raw.to_string()));
    }

    let replaced = trimmed.replace('\\', "/");
    if replaced.starts_with('/') || replaced.starts_with("//") {
        return Err(FileBrowseError::PathEscapesWorkspace(raw.to_string()));
    }

    let mut segments: Vec<String> = Vec::new();
    for comp in Path::new(&replaced).components() {
        match comp {
            Component::CurDir => {}
            Component::Normal(seg) => {
                let s = seg.to_string_lossy();
                if s.is_empty() || s.contains('\0') {
                    return Err(FileBrowseError::InvalidRelativePath(raw.to_string()));
                }
                segments.push(s.to_string());
            }
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(FileBrowseError::PathEscapesWorkspace(raw.to_string()));
            }
        }
    }

    if segments.is_empty() {
        if allow_empty {
            Ok(String::new())
        } else {
            Err(FileBrowseError::InvalidRelativePath(raw.to_string()))
        }
    } else {
        Ok(segments.join("/"))
    }
}

/// Resolves a workspace-relative path against `root`, strictly rejecting `..` traversal,
/// absolute prefixes, and symlink escapes outside canonical `root`.
pub fn resolve_workspace_path(
    root: &Path,
    relative_path: &str,
    allow_root: bool,
) -> Result<(PathBuf, String), FileBrowseError> {
    if root.as_os_str().is_empty() {
        return Err(FileBrowseError::EmptyWorkspaceRoot);
    }
    if !root.is_dir() {
        return Err(FileBrowseError::WorkspaceNotFound(
            root.to_string_lossy().to_string(),
        ));
    }
    let norm_rel = sanitize_relative_path(relative_path, allow_root)?;
    let canon_root = std::fs::canonicalize(root)
        .map_err(|e| FileBrowseError::Io(format!("规范化工作区路径失败：{e}")))?;

    let joined = if norm_rel.is_empty() {
        root.to_path_buf()
    } else {
        root.join(&norm_rel)
    };
    if !joined.exists() {
        return Err(FileBrowseError::NotFound(if norm_rel.is_empty() {
            root.to_string_lossy().to_string()
        } else {
            norm_rel
        }));
    }
    let canon_target = std::fs::canonicalize(&joined)
        .map_err(|e| FileBrowseError::Io(format!("规范化目标路径失败：{e}")))?;
    if !canon_target.starts_with(&canon_root) {
        return Err(FileBrowseError::PathEscapesWorkspace(
            relative_path.to_string(),
        ));
    }
    Ok((canon_target, norm_rel))
}

/// Reads ONLY the direct children of `dir_relative_path` inside `root` (strictly non-recursive,
/// zero directory watchers). Skips symlinks and noisy directories (`.git`, `target`, `node_modules`,
/// `.workorders`, etc.).
pub fn list_workspace_dir_children(
    root: &Path,
    dir_relative_path: &str,
) -> Result<WorkspaceDirListing, FileBrowseError> {
    let (target_dir, norm_dir) = resolve_workspace_path(root, dir_relative_path, true)?;
    if !target_dir.is_dir() {
        return Err(FileBrowseError::NotADirectory(norm_dir));
    }

    let read_dir = std::fs::read_dir(&target_dir)
        .map_err(|e| FileBrowseError::Io(format!("读取目录失败：{e}")))?;

    let mut entries = Vec::new();
    let mut skipped_ignored_dirs = 0usize;

    for item in read_dir {
        let Ok(entry) = item else {
            continue;
        };
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        // Never follow symlinks when browsing the tree to prevent cycles or workspace escapes.
        if ft.is_symlink() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        if name.trim().is_empty() {
            continue;
        }
        let child_rel = if norm_dir.is_empty() {
            name.clone()
        } else {
            format!("{norm_dir}/{name}")
        };

        if ft.is_dir() {
            if is_ignored_workspace_dir(&name) {
                skipped_ignored_dirs += 1;
                continue;
            }
            entries.push(FileTreeEntry {
                relative_path: child_rel,
                name,
                kind: FileTreeNodeKind::Directory,
                size_bytes: None,
            });
        } else if ft.is_file() {
            let size_bytes = entry.metadata().ok().map(|m| m.len());
            entries.push(FileTreeEntry {
                relative_path: child_rel,
                name,
                kind: FileTreeNodeKind::File,
                size_bytes,
            });
        }
    }

    entries.sort_by(|a, b| {
        let rank_a = matches!(a.kind, FileTreeNodeKind::File);
        let rank_b = matches!(b.kind, FileTreeNodeKind::File);
        rank_a
            .cmp(&rank_b)
            .then_with(|| a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase()))
            .then_with(|| a.name.cmp(&b.name))
    });

    let truncated = entries.len() > DEFAULT_MAX_DIR_CHILDREN;
    if truncated {
        entries.truncate(DEFAULT_MAX_DIR_CHILDREN);
    }

    Ok(WorkspaceDirListing {
        dir_relative_path: norm_dir,
        entries,
        skipped_ignored_dirs,
        truncated,
    })
}

/// Reads a single file under `root` for read-only preview with strict path confinement,
/// `max_bytes` truncation (default 512 KiB), and binary detection.
pub fn read_workspace_file_preview(
    root: &Path,
    relative_path: &str,
    max_bytes: usize,
) -> Result<FilePreviewDocument, FileBrowseError> {
    let (canon_target, norm_rel) = resolve_workspace_path(root, relative_path, false)?;
    read_resolved_file_preview(
        &canon_target,
        root.to_string_lossy().to_string(),
        norm_rel,
        true,
        max_bytes,
    )
}

/// Reads a Markdown Artifact or workspace file triggered from a tool card `[预览]` action (`V3-17`).
///
/// Security boundary:
/// - Relative paths MUST resolve inside `workspace_root` (rejects `..` escapes).
/// - Absolute paths inside `workspace_root` are normalized to workspace-relative paths.
/// - Absolute paths outside `workspace_root` are permitted ONLY for `.md`/`.markdown` files inside
///   agy's own artifact brain directory (`.gemini/antigravity-cli/brain/` or `.gemini/antigravity/brain/`).
pub fn read_artifact_markdown_preview(
    workspace_root: Option<&Path>,
    raw_path: &str,
    max_bytes: usize,
) -> Result<FilePreviewDocument, FileBrowseError> {
    let trimmed = raw_path.trim().trim_matches('"').trim_matches('`');
    if trimmed.is_empty() || trimmed.contains('\0') {
        return Err(FileBrowseError::InvalidRelativePath(raw_path.to_string()));
    }
    let candidate = Path::new(trimmed);
    let looks_absolute = candidate.is_absolute()
        || trimmed.starts_with('/')
        || trimmed.starts_with('\\')
        || (trimmed.len() >= 2 && trimmed.as_bytes()[1] == b':');

    if !looks_absolute {
        let Some(root) = workspace_root else {
            return Err(FileBrowseError::EmptyWorkspaceRoot);
        };
        return read_workspace_file_preview(root, trimmed, max_bytes);
    }

    // Reject explicit `..` components even on absolute artifact paths.
    if candidate
        .components()
        .any(|c| matches!(c, Component::ParentDir))
    {
        return Err(FileBrowseError::PathEscapesWorkspace(raw_path.to_string()));
    }
    if !candidate.exists() {
        return Err(FileBrowseError::NotFound(trimmed.to_string()));
    }
    let canon_target = std::fs::canonicalize(candidate)
        .map_err(|e| FileBrowseError::Io(format!("规范化文档路径失败：{e}")))?;

    // If inside the active workspace, normalize to workspace-relative path so `@` citations work.
    if let Some(root) = workspace_root
        && root.is_dir()
        && let Ok(canon_root) = std::fs::canonicalize(root)
        && let Ok(rel) = canon_target.strip_prefix(&canon_root)
        && let Some(norm_rel) = sanitize_relative_path(&rel.to_string_lossy(), false).ok()
    {
        return read_resolved_file_preview(
            &canon_target,
            root.to_string_lossy().to_string(),
            norm_rel,
            true,
            max_bytes,
        );
    }

    // Outside workspace: strictly allow ONLY agy's `.gemini/.../brain/.../*.md` artifacts.
    if is_markdown_path(trimmed) && is_trusted_agy_artifact_path(&canon_target) {
        let display_path = strip_windows_verbatim_prefix(&canon_target.to_string_lossy());
        return read_resolved_file_preview(
            &canon_target,
            workspace_root
                .map(|r| r.to_string_lossy().to_string())
                .unwrap_or_default(),
            display_path,
            false,
            max_bytes,
        );
    }

    Err(FileBrowseError::PathEscapesWorkspace(raw_path.to_string()))
}

fn is_trusted_agy_artifact_path(canon_path: &Path) -> bool {
    let parts: Vec<String> = canon_path
        .components()
        .filter_map(|c| match c {
            Component::Normal(s) => Some(s.to_string_lossy().to_ascii_lowercase()),
            _ => None,
        })
        .collect();
    parts.windows(3).any(|w| {
        w[0] == ".gemini"
            && (w[1] == "antigravity-cli" || w[1] == "antigravity")
            && w[2] == "brain"
    })
}

fn strip_windows_verbatim_prefix(path: &str) -> String {
    path.strip_prefix(r"\\?\")
        .unwrap_or(path)
        .replace('\\', "/")
}

pub(crate) fn is_known_binary_extension(path: &Path) -> bool {
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return false;
    };
    KNOWN_BINARY_EXTENSIONS
        .iter()
        .any(|bin| bin.eq_ignore_ascii_case(ext))
}

pub(crate) fn looks_like_binary_bytes(bytes: &[u8]) -> bool {
    let probe = &bytes[..bytes.len().min(8192)];
    if probe.is_empty() {
        return false;
    }
    if probe.contains(&0) {
        return true;
    }
    let suspicious = probe
        .iter()
        .filter(|&&b| b < 0x09 || (b > 0x0D && b < 0x20) || b == 0x7F)
        .count();
    suspicious * 10 > probe.len()
}

pub(crate) fn decode_bounded_utf8(bytes: &[u8]) -> Option<String> {
    if let Ok(valid) = std::str::from_utf8(bytes) {
        return Some(valid.to_string());
    }
    // Trim incomplete trailing UTF-8 sequence caused by byte truncation.
    let mut end = bytes.len();
    for back in 1..=4usize {
        if end >= back && std::str::from_utf8(&bytes[..end - back]).is_ok() {
            end -= back;
            return Some(
                std::str::from_utf8(&bytes[..end])
                    .expect("checked valid UTF-8 prefix")
                    .to_string(),
            );
        }
    }
    // Check replacement ratio: high invalid UTF-8 density means binary file.
    let lossy = String::from_utf8_lossy(bytes);
    let total_chars = lossy.chars().count();
    if total_chars == 0 {
        return Some(String::new());
    }
    let replacements = lossy.chars().filter(|&c| c == '\u{FFFD}').count();
    if replacements * 10 > total_chars {
        None
    } else {
        Some(lossy.into_owned())
    }
}

fn read_resolved_file_preview(
    canon_target: &Path,
    workspace_root: String,
    relative_path: String,
    is_workspace_relative: bool,
    max_bytes: usize,
) -> Result<FilePreviewDocument, FileBrowseError> {
    let meta = std::fs::metadata(canon_target)
        .map_err(|e| FileBrowseError::Io(format!("读取文件元数据失败：{e}")))?;
    if !meta.is_file() {
        return Err(FileBrowseError::NotAFile(relative_path));
    }

    let total_bytes = meta.len();
    let display_name = canon_target
        .file_name()
        .and_then(|n| n.to_str())
        .map(str::to_string)
        .unwrap_or_else(|| relative_path.clone());

    if is_known_binary_extension(canon_target) {
        return Ok(FilePreviewDocument {
            workspace_root,
            relative_path,
            display_name,
            is_workspace_relative,
            total_bytes,
            truncated: false,
            content: FilePreviewContent::Binary {
                reason: format!(
                    "二进制文件，不支持只读文本预览（{}）",
                    format_file_size_label(total_bytes)
                ),
            },
        });
    }

    let limit = max_bytes.max(1);
    let mut file =
        File::open(canon_target).map_err(|e| FileBrowseError::Io(format!("打开文件失败：{e}")))?;
    let mut buf = Vec::with_capacity((total_bytes as usize).min(limit + 1));
    file.by_ref()
        .take((limit + 1) as u64)
        .read_to_end(&mut buf)
        .map_err(|e| FileBrowseError::Io(format!("读取文件内容失败：{e}")))?;

    let truncated = buf.len() > limit || total_bytes > limit as u64;
    if buf.len() > limit {
        buf.truncate(limit);
    }

    if looks_like_binary_bytes(&buf) {
        return Ok(FilePreviewDocument {
            workspace_root,
            relative_path,
            display_name,
            is_workspace_relative,
            total_bytes,
            truncated: false,
            content: FilePreviewContent::Binary {
                reason: format!(
                    "检测到二进制内容，不支持只读文本预览（{}）",
                    format_file_size_label(total_bytes)
                ),
            },
        });
    }

    let Some(text) = decode_bounded_utf8(&buf) else {
        return Ok(FilePreviewDocument {
            workspace_root,
            relative_path,
            display_name,
            is_workspace_relative,
            total_bytes,
            truncated: false,
            content: FilePreviewContent::Binary {
                reason: format!(
                    "非 UTF-8 二进制文件，不支持只读文本预览（{}）",
                    format_file_size_label(total_bytes)
                ),
            },
        });
    };

    let content = if is_markdown_path(&relative_path) {
        FilePreviewContent::Markdown { raw_markdown: text }
    } else if let Some(language) = infer_syntect_language_for_path(&relative_path) {
        let fenced_markdown = wrap_code_as_markdown_fence(language, &text);
        FilePreviewContent::Code {
            language: language.to_string(),
            raw_code: text,
            fenced_markdown,
        }
    } else {
        let fenced_markdown = wrap_code_as_markdown_fence("text", &text);
        FilePreviewContent::PlainText {
            raw_text: text,
            fenced_markdown,
        }
    };

    Ok(FilePreviewDocument {
        workspace_root,
        relative_path,
        display_name,
        is_workspace_relative,
        total_bytes,
        truncated,
        content,
    })
}

/// Extracts the previewable Markdown file path from a succeeded edit/write tool card (`V3-17`).
///
/// Matches `agy`, `Codex`, and `Pi` file-creation / file-edit tool cards ONLY when:
/// - `record.category == ToolCategory::Edit`
/// - `record.status.is_succeeded()`
/// - A `.md` / `.markdown` / `.mdx` file path is present in `ToolPayload::Diff` or `record.summary`.
pub fn extract_markdown_artifact_path(record: &ToolCallRecord) -> Option<String> {
    if record.category != ToolCategory::Edit || !record.status.is_succeeded() {
        return None;
    }

    if let ToolPayload::Diff { files } = &record.payload
        && let Some(file) = files.iter().find(|f| is_markdown_path(&f.path))
    {
        return Some(file.path.trim().to_string());
    }

    extract_markdown_path_from_summary(&record.summary)
}

fn extract_markdown_path_from_summary(summary: &str) -> Option<String> {
    let mut s = summary.trim();
    for prefix in ["修改 ", "编辑 ", "写入 ", "创建 ", "更新 ", "Write ", "Edit "] {
        if let Some(rest) = s.strip_prefix(prefix) {
            s = rest.trim();
            break;
        }
    }
    if let Some((head, _)) = s.split_once(" 等 ") {
        s = head.trim();
    }
    let cleaned = s
        .trim_matches(|c| matches!(c, '"' | '\'' | '`' | '(' | ')'))
        .trim();
    if is_markdown_path(cleaned) {
        Some(cleaned.to_string())
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::cards::{ToolStatus, UnifiedDiffFile};
    use crate::model::mention::format_file_mention_token;

    fn temp_workspace(tag: &str) -> PathBuf {
        let unique = format!(
            "wb-v3-17-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        );
        let dir = std::env::temp_dir().join(unique);
        std::fs::create_dir_all(&dir).expect("create temp workspace");
        dir
    }

    #[test]
    fn lazy_dir_listing_reads_single_level_skips_noise_and_blocks_traversal() {
        let root = temp_workspace("lazy-dir");
        std::fs::create_dir_all(root.join("src/nested/deep")).unwrap();
        std::fs::create_dir_all(root.join(".git/objects")).unwrap();
        std::fs::create_dir_all(root.join("target/debug")).unwrap();
        std::fs::create_dir_all(root.join("node_modules/pkg")).unwrap();
        std::fs::write(root.join("README.md"), "# Root").unwrap();
        std::fs::write(root.join("src/main.rs"), "fn main() {}").unwrap();
        std::fs::write(root.join("src/nested/deep/hidden.rs"), "pub fn x() {}").unwrap();

        // 1. Root listing returns ONLY direct children (never recurses into src/nested/deep)
        //    and skips noisy dirs (.git, target, node_modules).
        let top = list_workspace_dir_children(&root, "").expect("list root");
        assert_eq!(top.dir_relative_path, "");
        assert_eq!(top.skipped_ignored_dirs, 3);
        let top_paths: Vec<&str> = top.entries.iter().map(|e| e.relative_path.as_str()).collect();
        assert_eq!(top_paths, vec!["src", "README.md"]);
        assert_eq!(top.entries[0].kind, FileTreeNodeKind::Directory);
        assert_eq!(top.entries[1].kind, FileTreeNodeKind::File);

        // 2. Expanding `src` reads ONLY `src`'s direct children (`src/nested`, `src/main.rs`).
        let src = list_workspace_dir_children(&root, "src").expect("list src");
        let src_paths: Vec<&str> = src.entries.iter().map(|e| e.relative_path.as_str()).collect();
        assert_eq!(src_paths, vec!["src/nested", "src/main.rs"]);

        // 3. Path traversal attempts (`..`, absolute paths, Windows drive prefixes) are rejected.
        assert!(matches!(
            list_workspace_dir_children(&root, "../"),
            Err(FileBrowseError::PathEscapesWorkspace(_))
        ));
        assert!(matches!(
            read_workspace_file_preview(&root, "src/../../Cargo.toml", DEFAULT_MAX_FILE_PREVIEW_BYTES),
            Err(FileBrowseError::PathEscapesWorkspace(_))
        ));
        assert!(matches!(
            read_workspace_file_preview(&root, "/etc/passwd", DEFAULT_MAX_FILE_PREVIEW_BYTES),
            Err(FileBrowseError::PathEscapesWorkspace(_))
        ));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn file_preview_enforces_size_limit_binary_guard_and_syntect_fencing() {
        let root = temp_workspace("preview-guards");
        // Oversized code file (> 1 KiB when tested with 1024 cap)
        let big_code = "fn hello() {\n    let s = \"```tick```\";\n}\n".repeat(40);
        std::fs::write(root.join("big.rs"), &big_code).unwrap();
        // Binary file with NUL bytes
        std::fs::write(root.join("blob.dat"), [0x7F, b'E', b'L', b'F', 0x00, 0x01, 0x02]).unwrap();
        // Unknown extension containing NUL bytes
        std::fs::write(root.join("mystery.txt"), b"abc\0def\0ghi").unwrap();
        // Markdown doc
        std::fs::write(root.join("plan.md"), "# Plan\n\n- Step 1\n").unwrap();

        let big_preview = read_workspace_file_preview(&root, "big.rs", 1024).expect("preview big.rs");
        assert!(big_preview.truncated);
        assert_eq!(big_preview.total_bytes, big_code.len() as u64);
        match &big_preview.content {
            FilePreviewContent::Code {
                language,
                raw_code,
                fenced_markdown,
            } => {
                assert_eq!(language, "rust");
                assert!(raw_code.len() <= 1024);
                // Must choose 4 backticks because content contains ```
                assert!(fenced_markdown.starts_with("````rust\n"));
                assert!(fenced_markdown.ends_with("\n````"));
            }
            other => panic!("expected Code preview, got {other:?}"),
        }

        let bin_ext =
            read_workspace_file_preview(&root, "blob.dat", DEFAULT_MAX_FILE_PREVIEW_BYTES)
                .expect("binary ext preview");
        assert!(bin_ext.is_binary());
        assert!(bin_ext.text_view_markdown().is_none());

        let bin_nul =
            read_workspace_file_preview(&root, "mystery.txt", DEFAULT_MAX_FILE_PREVIEW_BYTES)
                .expect("binary NUL preview");
        assert!(bin_nul.is_binary());
        assert!(bin_nul.text_view_markdown().is_none());

        let md_preview =
            read_workspace_file_preview(&root, "plan.md", DEFAULT_MAX_FILE_PREVIEW_BYTES)
                .expect("markdown preview");
        assert!(md_preview.is_markdown());
        assert!(!md_preview.truncated);
        assert_eq!(md_preview.text_view_markdown(), Some("# Plan\n\n- Step 1\n"));
        assert_eq!(md_preview.annotation_target_id(), "file-preview:plan.md");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn markdown_artifact_tool_card_detection_and_mention_token_format() {
        let agy_write_md = ToolCallRecord {
            id: "tool-md-1".into(),
            category: ToolCategory::Edit,
            tool_name: "write_file".into(),
            summary: "docs/v3-plan.md".into(),
            status: ToolStatus::Succeeded,
            line_count: None,
            duration_ms: Some(42),
            payload: ToolPayload::Text {
                detail: "wrote docs/v3-plan.md".into(),
            },
            expanded: false,
        };
        assert_eq!(
            extract_markdown_artifact_path(&agy_write_md),
            Some("docs/v3-plan.md".to_string())
        );

        let codex_diff_md = ToolCallRecord {
            id: "tool-md-2".into(),
            category: ToolCategory::Edit,
            tool_name: "edit".into(),
            summary: "修改 src/lib.rs 等 2 个文件".into(),
            status: ToolStatus::Succeeded,
            line_count: None,
            duration_ms: None,
            payload: ToolPayload::Diff {
                files: vec![
                    UnifiedDiffFile::from_whole_file_change("src/lib.rs", "pub fn a() {}", true, true),
                    UnifiedDiffFile::from_whole_file_change("docs/design.md", "# Design", true, true),
                ],
            },
            expanded: false,
        };
        assert_eq!(
            extract_markdown_artifact_path(&codex_diff_md),
            Some("docs/design.md".to_string())
        );

        // Running / failed / non-markdown / read-only tools must NOT surface `[预览]`.
        let mut running_md = agy_write_md.clone();
        running_md.status = ToolStatus::Running;
        assert_eq!(extract_markdown_artifact_path(&running_md), None);

        let mut failed_md = agy_write_md.clone();
        failed_md.status = ToolStatus::Failed;
        assert_eq!(extract_markdown_artifact_path(&failed_md), None);

        let rs_edit = ToolCallRecord {
            summary: "crates/app/src/main.rs".into(),
            ..agy_write_md.clone()
        };
        assert_eq!(extract_markdown_artifact_path(&rs_edit), None);

        let read_md = ToolCallRecord {
            category: ToolCategory::Read,
            ..agy_write_md
        };
        assert_eq!(extract_markdown_artifact_path(&read_md), None);

        // Right-click `@` mention path reuses V3-15 format (`@relative/path ` or `@"with space.md" `).
        assert_eq!(
            format_file_mention_token("docs/v3-plan.md"),
            "@docs/v3-plan.md "
        );
        assert_eq!(
            format_file_mention_token(r"docs\my plan.md"),
            "@\"docs/my plan.md\" "
        );
    }

    #[test]
    fn artifact_preview_confines_paths_and_annotation_packing_preserves_file_source() {
        use crate::model::annotations::{DraftAnnotation, format_prompt_with_annotations};

        let root = temp_workspace("artifact-confine");
        let outside = temp_workspace("artifact-outside");
        let agy_brain = outside.join(".gemini/antigravity-cli/brain/conv-1");
        std::fs::create_dir_all(root.join("docs")).unwrap();
        std::fs::create_dir_all(&agy_brain).unwrap();
        std::fs::write(root.join("docs/spec.md"), "# Spec\n\nDetails.\n").unwrap();
        std::fs::write(outside.join("secret.md"), "# Secret").unwrap();
        std::fs::write(agy_brain.join("plan.md"), "# Agy Artifact Plan").unwrap();

        // 1. Workspace relative & absolute paths inside workspace normalize to workspace-relative.
        let rel_doc = read_artifact_markdown_preview(
            Some(&root),
            "docs/spec.md",
            DEFAULT_MAX_FILE_PREVIEW_BYTES,
        )
        .expect("workspace relative artifact");
        assert!(rel_doc.is_workspace_relative);
        assert_eq!(rel_doc.relative_path, "docs/spec.md");

        let abs_in_ws = read_artifact_markdown_preview(
            Some(&root),
            &root.join("docs/spec.md").to_string_lossy(),
            DEFAULT_MAX_FILE_PREVIEW_BYTES,
        )
        .expect("workspace absolute artifact");
        assert!(abs_in_ws.is_workspace_relative);
        assert_eq!(abs_in_ws.relative_path, "docs/spec.md");

        // 2. Arbitrary out-of-workspace markdown path MUST be rejected.
        assert!(matches!(
            read_artifact_markdown_preview(
                Some(&root),
                &outside.join("secret.md").to_string_lossy(),
                DEFAULT_MAX_FILE_PREVIEW_BYTES,
            ),
            Err(FileBrowseError::PathEscapesWorkspace(_))
        ));

        // 3. Trusted agy `.gemini/antigravity-cli/brain/.../*.md` artifact IS allowed read-only.
        let brain_doc = read_artifact_markdown_preview(
            Some(&root),
            &agy_brain.join("plan.md").to_string_lossy(),
            DEFAULT_MAX_FILE_PREVIEW_BYTES,
        )
        .expect("trusted agy brain artifact");
        assert!(!brain_doc.is_workspace_relative);
        assert!(brain_doc.is_markdown());

        // 4. Annotation packing tags file-preview annotations with escaped `source="..."`.
        let ann = DraftAnnotation::new(
            "ann-file-1",
            rel_doc.annotation_target_id(),
            0..6,
            "# Spec",
            "把这段改成表格",
        );
        let packed = format_prompt_with_annotations("请按批注更新计划书", &[ann]);
        assert!(packed.contains("source=\"docs/spec.md\""), "{packed}");
        assert!(packed.contains("# Spec"), "{packed}");
        assert!(packed.contains("把这段改成表格"), "{packed}");

        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&outside);
    }
}
