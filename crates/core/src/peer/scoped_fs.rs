//! Strict workspace directory sandbox for remote file/directory access (`WO-119A-1`).
//!
//! Security guarantees:
//! - Rejects absolute paths, `..` traversal, NUL/control bytes, UNC paths (`\\...`), Windows
//!   device namespaces (`\\?\` / `\\.\`), drive-relative paths (`C:foo`), NTFS Alternate Data
//!   Streams (`:`), and Windows reserved device names (`CON`/`PRN`/`AUX`/`NUL`/`COM1..9`/`LPT1..9`).
//! - Walks every path segment from the canonicalized workspace root and rejects symlinks
//!   (`symlink_metadata().file_type().is_symlink()`) as well as Windows reparse points/junctions
//!   (`FILE_ATTRIBUTE_REPARSE_POINT`).
//! - Verifies canonical containment strictly via [`Path::components`] so sibling prefix
//!   directories (e.g. `/repo` vs `/repo-secret`) can never bypass containment.
//! - NEVER embeds host absolute paths in any remote-facing error message.

use std::fmt;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

#[cfg(windows)]
use std::os::windows::fs::MetadataExt;

#[cfg(windows)]
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;

/// Validated, workspace-confined path returned by [`resolve_scoped_workspace_path`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScopedPath {
    canonical_root: PathBuf,
    canonical_path: PathBuf,
    relative_path: String,
}

impl ScopedPath {
    pub fn canonical_root(&self) -> &Path {
        &self.canonical_root
    }

    pub fn canonical_path(&self) -> &Path {
        &self.canonical_path
    }

    pub fn relative_path(&self) -> &str {
        &self.relative_path
    }
}

/// Sanitized error returned by workspace directory sandbox operations.
///
/// Every variant's [`Display`] and [`Self::remote_message`] strictly omits host filesystem paths.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScopedFsError {
    InvalidPath {
        code: &'static str,
        reason: &'static str,
    },
    PathEscapesRoot,
    SymlinkOrReparseForbidden,
    NotFound,
    NotAFile,
    NotADirectory,
    TooLarge {
        max_bytes: usize,
    },
    IoError,
}

impl ScopedFsError {
    pub const fn error_code(&self) -> &'static str {
        match self {
            Self::InvalidPath { code, .. } => code,
            Self::PathEscapesRoot => "path_escapes_root",
            Self::SymlinkOrReparseForbidden => "symlink_forbidden",
            Self::NotFound => "not_found",
            Self::NotAFile => "not_a_file",
            Self::NotADirectory => "not_a_directory",
            Self::TooLarge { .. } => "file_too_large",
            Self::IoError => "fs_io_error",
        }
    }

    /// Returns a strictly sanitized message safe to return to a remote peer (zero host paths).
    pub fn remote_message(&self) -> String {
        self.to_string()
    }
}

impl fmt::Display for ScopedFsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidPath { code, reason } => write!(f, "{code}: {reason}"),
            Self::PathEscapesRoot => {
                f.write_str("path_escapes_root: path escapes the authorized workspace root")
            }
            Self::SymlinkOrReparseForbidden => f.write_str(
                "symlink_forbidden: symlinks and reparse points are not permitted inside remote workspace scope",
            ),
            Self::NotFound => f.write_str("not_found: requested workspace entry does not exist"),
            Self::NotAFile => f.write_str("not_a_file: requested workspace entry is not a file"),
            Self::NotADirectory => {
                f.write_str("not_a_directory: requested workspace entry is not a directory")
            }
            Self::TooLarge { max_bytes } => {
                write!(f, "file_too_large: read limit exceeds {max_bytes} bytes")
            }
            Self::IoError => f.write_str("fs_io_error: scoped filesystem operation failed"),
        }
    }
}

impl std::error::Error for ScopedFsError {}

/// Bounded file read result returned by [`read_scoped_file_bounded`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScopedFileRead {
    pub relative_path: String,
    pub bytes: Vec<u8>,
    pub total_bytes: u64,
    pub truncated: bool,
}

/// Single direct child entry returned by [`list_scoped_dir_entries`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScopedDirEntry {
    pub name: String,
    pub relative_path: String,
    pub is_dir: bool,
    pub size_bytes: Option<u64>,
}

/// Non-recursive directory listing returned by [`list_scoped_dir_entries`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScopedDirListing {
    pub relative_path: String,
    pub entries: Vec<ScopedDirEntry>,
    pub truncated: bool,
}

fn is_windows_reserved_device_name(segment: &str) -> bool {
    let base = segment.split('.').next().unwrap_or(segment);
    let upper = base.to_ascii_uppercase();
    matches!(
        upper.as_str(),
        "CON"
            | "CONIN$"
            | "CONOUT$"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM0"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT0"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

fn is_symlink_or_reparse(meta: &fs::Metadata) -> bool {
    if meta.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return true;
        }
    }
    false
}

fn canonical_path_is_within_root(canonical_root: &Path, canonical_target: &Path) -> bool {
    let mut root_comps = canonical_root.components();
    let mut target_comps = canonical_target.components();
    loop {
        match (root_comps.next(), target_comps.next()) {
            (Some(r), Some(t)) => {
                if r != t {
                    return false;
                }
            }
            (None, _) => return true,
            (Some(_), None) => return false,
        }
    }
}

/// Validates and splits a remote workspace-relative path into clean single-level segments.
fn validate_and_split_relative_path(raw: &str) -> Result<Vec<String>, ScopedFsError> {
    if raw.contains('\0') {
        return Err(ScopedFsError::InvalidPath {
            code: "nul_byte_forbidden",
            reason: "path must not contain NUL bytes",
        });
    }
    if raw.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err(ScopedFsError::InvalidPath {
            code: "control_char_forbidden",
            reason: "path must not contain control characters",
        });
    }

    if raw.starts_with(r"\\?\")
        || raw.starts_with(r"\\.\")
        || raw.starts_with("//?/")
        || raw.starts_with("//./")
    {
        return Err(ScopedFsError::InvalidPath {
            code: "device_namespace_forbidden",
            reason: "Windows device namespace paths are forbidden",
        });
    }
    if raw.starts_with(r"\\") || raw.starts_with("//") {
        return Err(ScopedFsError::InvalidPath {
            code: "unc_path_forbidden",
            reason: "UNC paths are forbidden",
        });
    }
    if raw.starts_with('/') || raw.starts_with('\\') || Path::new(raw).is_absolute() {
        return Err(ScopedFsError::InvalidPath {
            code: "absolute_path_forbidden",
            reason: "absolute paths are forbidden",
        });
    }
    if raw.contains(':') {
        return Err(ScopedFsError::InvalidPath {
            code: "colon_or_ads_forbidden",
            reason: "drive prefixes and NTFS alternate data streams are forbidden",
        });
    }

    if raw.is_empty() || raw == "." {
        return Ok(Vec::new());
    }

    // Reject duplicate separators inside the path to eliminate mixed-separator ambiguity.
    let normalized_seps = raw.replace('\\', "/");
    let trimmed_trailing = normalized_seps.strip_suffix('/').unwrap_or(&normalized_seps);
    if trimmed_trailing.is_empty() {
        return Err(ScopedFsError::InvalidPath {
            code: "absolute_path_forbidden",
            reason: "absolute paths are forbidden",
        });
    }

    let mut segments = Vec::new();
    for seg in trimmed_trailing.split('/') {
        if seg.is_empty() {
            return Err(ScopedFsError::InvalidPath {
                code: "empty_segment_forbidden",
                reason: "path must not contain empty segments",
            });
        }
        if seg == "." {
            continue;
        }
        if seg == ".." {
            return Err(ScopedFsError::PathEscapesRoot);
        }
        if seg.ends_with(' ') || seg.ends_with('.') {
            return Err(ScopedFsError::InvalidPath {
                code: "trailing_dot_or_space_forbidden",
                reason: "path segments must not end with a space or dot",
            });
        }
        if is_windows_reserved_device_name(seg) {
            return Err(ScopedFsError::InvalidPath {
                code: "reserved_device_name_forbidden",
                reason: "Windows reserved device names are forbidden",
            });
        }
        segments.push(seg.to_string());
    }

    Ok(segments)
}

/// Resolves `relative_path` strictly within `workspace_root`, rejecting every traversal,
/// absolute/UNC/device/ADS/reserved-name trick, symlink/reparse point, and sibling-prefix escape.
pub fn resolve_scoped_workspace_path(
    workspace_root: &Path,
    relative_path: &str,
) -> Result<ScopedPath, ScopedFsError> {
    if workspace_root.as_os_str().is_empty() {
        return Err(ScopedFsError::NotFound);
    }

    let segments = validate_and_split_relative_path(relative_path)?;

    let root_meta = fs::metadata(workspace_root).map_err(|err| match err.kind() {
        std::io::ErrorKind::NotFound => ScopedFsError::NotFound,
        _ => ScopedFsError::IoError,
    })?;
    if !root_meta.is_dir() {
        return Err(ScopedFsError::NotADirectory);
    }
    let canonical_root = fs::canonicalize(workspace_root).map_err(|_| ScopedFsError::IoError)?;

    let mut cursor = canonical_root.clone();
    for seg in &segments {
        cursor.push(seg);
        let seg_meta = fs::symlink_metadata(&cursor).map_err(|err| match err.kind() {
            std::io::ErrorKind::NotFound => ScopedFsError::NotFound,
            _ => ScopedFsError::IoError,
        })?;
        if is_symlink_or_reparse(&seg_meta) {
            return Err(ScopedFsError::SymlinkOrReparseForbidden);
        }
    }

    let canonical_path = fs::canonicalize(&cursor).map_err(|err| match err.kind() {
        std::io::ErrorKind::NotFound => ScopedFsError::NotFound,
        _ => ScopedFsError::IoError,
    })?;

    if !canonical_path_is_within_root(&canonical_root, &canonical_path)
        || !canonical_path.starts_with(&canonical_root)
    {
        return Err(ScopedFsError::PathEscapesRoot);
    }

    let final_meta = fs::symlink_metadata(&canonical_path).map_err(|_| ScopedFsError::IoError)?;
    if is_symlink_or_reparse(&final_meta) {
        return Err(ScopedFsError::SymlinkOrReparseForbidden);
    }

    Ok(ScopedPath {
        canonical_root,
        canonical_path,
        relative_path: segments.join("/"),
    })
}

/// Reads up to `max_bytes` from a workspace-confined regular file without ever following symlinks
/// or exposing host paths in error messages.
pub fn read_scoped_file_bounded(
    workspace_root: &Path,
    relative_path: &str,
    max_bytes: usize,
) -> Result<ScopedFileRead, ScopedFsError> {
    if relative_path.is_empty() || relative_path == "." {
        return Err(ScopedFsError::NotAFile);
    }
    let scoped = resolve_scoped_workspace_path(workspace_root, relative_path)?;
    let meta = fs::symlink_metadata(scoped.canonical_path()).map_err(|_| ScopedFsError::IoError)?;
    if is_symlink_or_reparse(&meta) {
        return Err(ScopedFsError::SymlinkOrReparseForbidden);
    }
    if !meta.file_type().is_file() {
        return Err(ScopedFsError::NotAFile);
    }

    let file = fs::File::open(scoped.canonical_path()).map_err(|err| match err.kind() {
        std::io::ErrorKind::NotFound => ScopedFsError::NotFound,
        _ => ScopedFsError::IoError,
    })?;
    let opened_meta = file.metadata().map_err(|_| ScopedFsError::IoError)?;
    if !opened_meta.file_type().is_file() {
        return Err(ScopedFsError::NotAFile);
    }

    let total_bytes = opened_meta.len();
    let read_cap = max_bytes.saturating_add(1);
    let mut buf = Vec::with_capacity(read_cap.min(64 * 1024));
    file.take(read_cap as u64)
        .read_to_end(&mut buf)
        .map_err(|_| ScopedFsError::IoError)?;

    let truncated = buf.len() > max_bytes;
    if truncated {
        buf.truncate(max_bytes);
    }

    Ok(ScopedFileRead {
        relative_path: scoped.relative_path().to_string(),
        bytes: buf,
        total_bytes,
        truncated,
    })
}

/// Lists direct children of a workspace-confined directory (non-recursive), automatically skipping
/// symlinks and Windows reparse points.
pub fn list_scoped_dir_entries(
    workspace_root: &Path,
    relative_path: &str,
    max_entries: usize,
) -> Result<ScopedDirListing, ScopedFsError> {
    let scoped = resolve_scoped_workspace_path(workspace_root, relative_path)?;
    let meta = fs::symlink_metadata(scoped.canonical_path()).map_err(|_| ScopedFsError::IoError)?;
    if is_symlink_or_reparse(&meta) {
        return Err(ScopedFsError::SymlinkOrReparseForbidden);
    }
    if !meta.file_type().is_dir() {
        return Err(ScopedFsError::NotADirectory);
    }

    let read_dir = fs::read_dir(scoped.canonical_path()).map_err(|_| ScopedFsError::IoError)?;
    let mut entries = Vec::new();
    for item in read_dir {
        let Ok(entry) = item else {
            continue;
        };
        let Ok(child_meta) = fs::symlink_metadata(entry.path()) else {
            continue;
        };
        if is_symlink_or_reparse(&child_meta) {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        if name.is_empty() || is_windows_reserved_device_name(&name) {
            continue;
        }
        let child_rel = if scoped.relative_path().is_empty() {
            name.clone()
        } else {
            format!("{}/{name}", scoped.relative_path())
        };
        if child_meta.file_type().is_dir() {
            entries.push(ScopedDirEntry {
                name,
                relative_path: child_rel,
                is_dir: true,
                size_bytes: None,
            });
        } else if child_meta.file_type().is_file() {
            entries.push(ScopedDirEntry {
                name,
                relative_path: child_rel,
                is_dir: false,
                size_bytes: Some(child_meta.len()),
            });
        }
    }

    entries.sort_by(|a, b| {
        b.is_dir
            .cmp(&a.is_dir)
            .then_with(|| a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase()))
            .then_with(|| a.name.cmp(&b.name))
    });

    let truncated = entries.len() > max_entries;
    if truncated {
        entries.truncate(max_entries);
    }

    Ok(ScopedDirListing {
        relative_path: scoped.relative_path().to_string(),
        entries,
        truncated,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wo_119a_scoped_fs_rejects_all_malicious_path_syntaxes_without_leaking_root() {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let base = std::env::temp_dir().join(format!(
            "wb-scoped-fs-unit-{}-{now}",
            std::process::id()
        ));
        let root = base.join("ws");
        let sibling = base.join("ws-secret");
        fs::create_dir_all(root.join("src")).unwrap();
        fs::create_dir_all(&sibling).unwrap();
        fs::write(root.join("src").join("main.rs"), b"fn main() {}\n").unwrap();
        fs::write(sibling.join("top_secret.txt"), b"SECRET").unwrap();

        let root_str = root.to_string_lossy().to_string();
        let base_str = base.to_string_lossy().to_string();

        // Valid relative read & dir listing succeed.
        let resolved = resolve_scoped_workspace_path(&root, "src/main.rs").expect("valid path");
        assert_eq!(resolved.relative_path(), "src/main.rs");
        let read = read_scoped_file_bounded(&root, "src/main.rs", 6).expect("bounded read");
        assert_eq!(read.bytes, b"fn mai");
        assert!(read.truncated);
        let listing = list_scoped_dir_entries(&root, "", 50).expect("list root");
        assert_eq!(listing.entries.len(), 1);
        assert_eq!(listing.entries[0].name, "src");

        // Adversarial inputs MUST all be rejected and NEVER leak host paths.
        let bad_paths = [
            "/etc/passwd",
            r"\Windows\System32",
            r"C:\Windows\System32",
            "C:foo.txt",
            "src/../../ws-secret/top_secret.txt",
            "../ws-secret/top_secret.txt",
            "..",
            r"\\server\share\secret.txt",
            r"\\?\C:\secret.txt",
            r"\\.\PhysicalDrive0",
            "src/main.rs:hidden_stream",
            "CON",
            "prn.txt",
            "AUX",
            "nul.rs",
            "COM1",
            "com9.log",
            "LPT1",
            "lpt9.dat",
            "src/main.rs\0.txt",
            "src/trailing_dot.",
            "src/trailing_space ",
        ];
        for bad in bad_paths {
            let err = resolve_scoped_workspace_path(&root, bad)
                .expect_err(&format!("path '{bad}' must be rejected"));
            let msg = err.remote_message();
            assert!(
                !msg.contains(&root_str) && !msg.contains(&base_str),
                "error for '{bad}' leaked host path: {msg}"
            );
        }

        // Direct component containment check explicitly rejects sibling prefix `/ws-secret`.
        let canon_root = fs::canonicalize(&root).unwrap();
        let canon_sibling = fs::canonicalize(sibling.join("top_secret.txt")).unwrap();
        assert!(!canonical_path_is_within_root(&canon_root, &canon_sibling));

        let _ = fs::remove_dir_all(&base);
    }
}
