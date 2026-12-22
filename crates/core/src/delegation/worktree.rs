//! Managed Git worktree validation, policy enforcement, and provisioning (`V3-07`).
//!
//! Security guarantees:
//! - Strictly validates `worktree` (branch) and optional `base_ref` against Git option injection
//!   (`-*`), path traversal (`..`, absolute paths, drive letters, backslashes), and control/whitespace
//!   characters before any filesystem or `git` subprocess operation.
//! - Hard-enforces `projects.worktree_policy == WorktreePolicy::Forbid` across local, CLI, Codex
//!   `dynamicTools`, and remote Peer RPC (`403 worktree_forbidden_by_project_policy`) with zero
//!   worktree creation.
//! - Provisions isolated worktrees strictly inside `<repo_root>.worktrees/` via
//!   `git worktree add -b <branch> <path> [<base_ref>]`. Never auto-merges or auto-deletes branches.

use std::fmt;
use std::path::{Component, Path, PathBuf};
use std::process::Command;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::model::{ThreadWorktreeInfo, WorktreePolicy};
use crate::store::WorkbenchDb;

/// Error code returned when a project's `worktree_policy` forbids `--worktree` (`403`).
pub const WORKTREE_FORBIDDEN_ERROR_CODE: &str = "worktree_forbidden_by_project_policy";

/// Validated worktree branch + optional base ref requested for a delegated sub-session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorktreeSpec {
    pub branch: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_ref: Option<String>,
}

/// Result of provisioning a managed Git worktree on disk.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProvisionedWorktree {
    pub path: String,
    pub branch: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_ref: Option<String>,
}

impl ProvisionedWorktree {
    pub fn to_thread_info(&self) -> ThreadWorktreeInfo {
        ThreadWorktreeInfo {
            path: self.path.clone(),
            branch: self.branch.clone(),
            base_ref: self.base_ref.clone(),
        }
    }
}

/// Typed error returned by worktree validation, policy enforcement, and Git provisioning.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorktreeError {
    /// HTTP `400`: invalid/unsafe Git branch or base ref syntax.
    InvalidRef { field: String, reason: String },
    /// HTTP `403`: target project has `worktree_policy = forbid`.
    ForbiddenByPolicy { project_id: String, message: String },
    /// HTTP `500` / `400`: Git repository or `git worktree add` failure.
    ProvisionFailed(String),
}

impl WorktreeError {
    pub const fn status_code(&self) -> u16 {
        match self {
            Self::InvalidRef { .. } => 400,
            Self::ForbiddenByPolicy { .. } => 403,
            Self::ProvisionFailed(_) => 500,
        }
    }

    pub const fn error_code(&self) -> &'static str {
        match self {
            Self::InvalidRef { .. } => "invalid_worktree_ref",
            Self::ForbiddenByPolicy { .. } => WORKTREE_FORBIDDEN_ERROR_CODE,
            Self::ProvisionFailed(_) => "worktree_provision_failed",
        }
    }
}

impl fmt::Display for WorktreeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidRef { field, reason } => {
                write!(f, "invalid worktree field '{field}': {reason}")
            }
            Self::ForbiddenByPolicy { message, .. } => f.write_str(message),
            Self::ProvisionFailed(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for WorktreeError {}

/// Strictly validates a Git branch name or base ref against option injection (`-*`), path
/// traversal (`..`, absolute paths, drive letters), control characters, and illegal ref syntax.
pub fn validate_git_ref_arg(field: &str, raw: &str) -> Result<String, WorktreeError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 128 {
        return Err(WorktreeError::InvalidRef {
            field: field.to_string(),
            reason: "must be between 1 and 128 characters".to_string(),
        });
    }
    if trimmed.starts_with('-') {
        return Err(WorktreeError::InvalidRef {
            field: field.to_string(),
            reason: format!("'{trimmed}' must not start with '-' (Git option injection rejected)"),
        });
    }
    if trimmed.starts_with('/')
        || trimmed.starts_with('\\')
        || trimmed.starts_with('.')
        || trimmed.starts_with('~')
        || trimmed.ends_with('/')
        || trimmed.ends_with('.')
        || trimmed.ends_with(".lock")
    {
        return Err(WorktreeError::InvalidRef {
            field: field.to_string(),
            reason: format!("'{trimmed}' has forbidden leading/trailing path or ref characters"),
        });
    }
    if trimmed == "@" {
        return Err(WorktreeError::InvalidRef {
            field: field.to_string(),
            reason: "'@' is not a valid ref name".to_string(),
        });
    }
    if trimmed.contains("..")
        || trimmed.contains('\\')
        || trimmed.contains(':')
        || trimmed.contains("//")
        || trimmed.contains("/.")
        || trimmed.contains("@{")
        || trimmed.contains('\0')
    {
        return Err(WorktreeError::InvalidRef {
            field: field.to_string(),
            reason: format!("'{trimmed}' contains forbidden path traversal or ref sequence"),
        });
    }
    if trimmed.bytes().any(|b| {
        b.is_ascii_control()
            || b.is_ascii_whitespace()
            || matches!(b, b'~' | b'^' | b'?' | b'*' | b'[' | b']')
    }) {
        return Err(WorktreeError::InvalidRef {
            field: field.to_string(),
            reason: format!("'{trimmed}' contains forbidden whitespace, control, or glob character"),
        });
    }
    for segment in trimmed.split('/') {
        if segment.is_empty()
            || segment == "."
            || segment == ".."
            || segment.starts_with('.')
            || segment.starts_with('-')
            || segment.ends_with(".lock")
        {
            return Err(WorktreeError::InvalidRef {
                field: field.to_string(),
                reason: format!("'{trimmed}' contains invalid ref path segment '{segment}'"),
            });
        }
    }
    Ok(trimmed.to_string())
}

/// Validates an optional `(worktree_branch, worktree_base_ref)` pair.
///
/// Rejects `base_ref` supplied without `branch`, and validates both refs via [`validate_git_ref_arg`].
pub fn validate_worktree_spec_parts(
    raw_branch: Option<&str>,
    raw_base_ref: Option<&str>,
) -> Result<Option<WorktreeSpec>, WorktreeError> {
    let branch_present = raw_branch.map(str::trim).filter(|s| !s.is_empty());
    let base_present = raw_base_ref.map(str::trim).filter(|s| !s.is_empty());

    match (branch_present, base_present) {
        (None, None) => Ok(None),
        (None, Some(_)) => Err(WorktreeError::InvalidRef {
            field: "worktree_base_ref".to_string(),
            reason: "cannot specify base_ref without a worktree branch".to_string(),
        }),
        (Some(raw_br), maybe_base) => {
            let branch = validate_git_ref_arg("worktree_branch", raw_br)?;
            let base_ref = match maybe_base {
                Some(raw_base) => Some(validate_git_ref_arg("worktree_base_ref", raw_base)?),
                None => None,
            };
            Ok(Some(WorktreeSpec { branch, base_ref }))
        }
    }
}

/// Parses and strictly validates optional worktree fields from JSON tool/CLI arguments.
///
/// Supports aliases:
/// - Branch: `worktree`, `worktree_branch`
/// - Base ref: `worktree_base_ref`, `base_ref`, `worktree_base`
pub fn parse_delegate_worktree_spec(arguments: &Value) -> Result<Option<WorktreeSpec>, WorktreeError> {
    let raw_branch = extract_optional_string_field(arguments, "worktree")?
        .or(extract_optional_string_field(arguments, "worktree_branch")?);
    let raw_base = extract_optional_string_field(arguments, "worktree_base_ref")?
        .or(extract_optional_string_field(arguments, "base_ref")?)
        .or(extract_optional_string_field(arguments, "worktree_base")?);

    // Explicitly reject empty string values when the key is supplied as a non-null string.
    if raw_branch.as_deref().is_some_and(|s| s.trim().is_empty()) {
        return Err(WorktreeError::InvalidRef {
            field: "worktree".to_string(),
            reason: "must not be empty when specified".to_string(),
        });
    }
    if raw_base.as_deref().is_some_and(|s| s.trim().is_empty()) {
        return Err(WorktreeError::InvalidRef {
            field: "worktree_base_ref".to_string(),
            reason: "must not be empty when specified".to_string(),
        });
    }

    validate_worktree_spec_parts(raw_branch.as_deref(), raw_base.as_deref())
}

fn extract_optional_string_field(
    arguments: &Value,
    key: &str,
) -> Result<Option<String>, WorktreeError> {
    match arguments.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(WorktreeError::InvalidRef {
            field: key.to_string(),
            reason: "must be a string".to_string(),
        }),
    }
}

/// Checks `projects.worktree_policy` (including registered ancestor directories) in SQLite and
/// hard-rejects `WorktreePolicy::Forbid` (`V3-07` / `WO-061`).
pub fn ensure_worktree_allowed(
    db: &WorkbenchDb,
    project_id: &str,
) -> Result<(), WorktreeError> {
    let policy = db
        .resolve_effective_worktree_policy_for_project(project_id)
        .map_err(|err| WorktreeError::ProvisionFailed(format!("failed to read worktree_policy: {err}")))?;
    if policy == Some(WorktreePolicy::Forbid) {
        return Err(WorktreeError::ForbiddenByPolicy {
            project_id: project_id.to_string(),
            message: format!(
                "403 {WORKTREE_FORBIDDEN_ERROR_CODE}: project '{project_id}' (or an ancestor directory) has worktree_policy=forbid; --worktree is prohibited"
            ),
        });
    }
    Ok(())
}

/// Checks effective `worktree_policy` for any target filesystem path `target_cwd` (including all
/// registered ancestor directories) and hard-rejects `WorktreePolicy::Forbid` (`WO-061`).
pub fn ensure_worktree_allowed_for_path(
    db: &WorkbenchDb,
    target_cwd: &str,
) -> Result<(), WorktreeError> {
    let policy = db
        .resolve_effective_worktree_policy_for_path(target_cwd)
        .map_err(|err| WorktreeError::ProvisionFailed(format!("failed to resolve worktree_policy: {err}")))?;
    if policy == Some(WorktreePolicy::Forbid) {
        return Err(WorktreeError::ForbiddenByPolicy {
            project_id: target_cwd.to_string(),
            message: format!(
                "403 {WORKTREE_FORBIDDEN_ERROR_CODE}: path '{target_cwd}' (or an ancestor directory) has worktree_policy=forbid; worktree creation is prohibited"
            ),
        });
    }
    Ok(())
}

fn sanitize_cmd_safe_inline(raw: &str) -> String {
    raw.chars()
        .filter(|c| !matches!(c, '\r' | '\n' | '|' | '&' | '<' | '>' | '%' | '^' | '!' | '"'))
        .collect()
}

/// Formats a single-line, `cmd.exe`-safe worktree prohibition instruction listing all `forbid`
/// directories related to the active workspace (`WO-061`). Returns `None` when `forbid_dirs` is empty.
pub fn format_worktree_forbid_instructions(forbid_dirs: &[String]) -> Option<String> {
    let cleaned: Vec<String> = forbid_dirs
        .iter()
        .map(|d| sanitize_cmd_safe_inline(d.trim()))
        .filter(|d| !d.is_empty())
        .collect();
    if cleaned.is_empty() {
        return None;
    }
    let joined = cleaned.join(", ");
    Some(format!(
        "[WORKTREE POLICY FORBID] Worktree creation is STRICTLY FORBIDDEN for the following directories and all of their subdirectories: [{joined}]. You MUST NOT run `sb-cli delegate start --worktree` or `git worktree add` (including `git -C ... worktree add`) inside these directories or their subdirectories. If the user asks to create a worktree there, refuse immediately and state that the directory is forbidden by the project's Worktree policy."
    ))
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ShellToken {
    Word(String),
    Sep,
}

fn tokenize_shell_words_and_seps(input: &str) -> Vec<ShellToken> {
    let mut tokens = Vec::new();
    let mut buf = String::new();
    let mut quote: Option<char> = None;
    let chars: Vec<char> = input.chars().collect();
    let mut i = 0;

    let flush_word = |buf: &mut String, tokens: &mut Vec<ShellToken>| {
        if !buf.is_empty() {
            tokens.push(ShellToken::Word(std::mem::take(buf)));
        }
    };

    while i < chars.len() {
        let ch = chars[i];
        if let Some(q) = quote {
            if ch == q {
                quote = None;
            } else if ch == '\\' && q == '"' && i + 1 < chars.len() && matches!(chars[i + 1], '"' | '\\') {
                i += 1;
                buf.push(chars[i]);
            } else {
                buf.push(ch);
            }
            i += 1;
            continue;
        }
        match ch {
            '\'' | '"' => {
                quote = Some(ch);
                i += 1;
            }
            '&' => {
                flush_word(&mut buf, &mut tokens);
                if i + 1 < chars.len() && chars[i + 1] == '&' {
                    i += 1;
                }
                tokens.push(ShellToken::Sep);
                i += 1;
            }
            '|' => {
                flush_word(&mut buf, &mut tokens);
                if i + 1 < chars.len() && chars[i + 1] == '|' {
                    i += 1;
                }
                tokens.push(ShellToken::Sep);
                i += 1;
            }
            ';' | '\n' | '\r' => {
                flush_word(&mut buf, &mut tokens);
                tokens.push(ShellToken::Sep);
                i += 1;
            }
            c if c.is_whitespace() => {
                flush_word(&mut buf, &mut tokens);
                i += 1;
            }
            other => {
                buf.push(other);
                i += 1;
            }
        }
    }
    flush_word(&mut buf, &mut tokens);
    tokens
}

fn resolve_command_path(base: Option<&str>, raw: &str) -> String {
    let trimmed = raw.trim().trim_matches(['"', '\'']);
    if trimmed.is_empty() {
        return String::new();
    }
    let p = Path::new(trimmed);
    let is_win_abs = trimmed.len() >= 2
        && trimmed.as_bytes()[0].is_ascii_alphabetic()
        && trimmed.as_bytes()[1] == b':';
    if p.is_absolute() || is_win_abs || trimmed.starts_with(r"\\") {
        return trimmed.to_string();
    }
    match base.map(str::trim).filter(|b| !b.is_empty()) {
        Some(b) => Path::new(b).join(p).to_string_lossy().into_owned(),
        None => trimmed.to_string(),
    }
}

fn command_basename_lower(raw: &str) -> String {
    let unquoted = raw.trim().trim_matches(['"', '\'']);
    unquoted
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(unquoted)
        .to_ascii_lowercase()
}

fn collect_git_worktree_add_targets(
    statement: &[String],
    initial_cwd: Option<&str>,
) -> Vec<String> {
    if statement.is_empty() {
        return Vec::new();
    }
    let cmd_base = command_basename_lower(&statement[0]);
    if matches!(cmd_base.as_str(), "git" | "git.exe") {
        let mut git_cwd = initial_cwd.map(str::to_string);
        let mut candidates: Vec<String> = Vec::new();
        let mut i = 1usize;
        while i < statement.len() {
            let arg = statement[i].as_str();
            if arg == "-C" {
                if i + 1 < statement.len() {
                    let next_dir = resolve_command_path(git_cwd.as_deref(), &statement[i + 1]);
                    if !next_dir.is_empty() {
                        candidates.push(next_dir.clone());
                        git_cwd = Some(next_dir);
                    }
                    i += 2;
                    continue;
                }
                i += 1;
                continue;
            }
            if let Some(rest) = arg.strip_prefix("-C")
                && !rest.is_empty()
            {
                let next_dir = resolve_command_path(git_cwd.as_deref(), rest);
                if !next_dir.is_empty() {
                    candidates.push(next_dir.clone());
                    git_cwd = Some(next_dir);
                }
                i += 1;
                continue;
            }
            if arg == "--git-dir" || arg == "--work-tree" {
                if i + 1 < statement.len() {
                    let raw_dir = statement[i + 1].trim_end_matches(['/', '\\']);
                    let trimmed = if arg == "--git-dir" {
                        raw_dir
                            .strip_suffix("/.git")
                            .or_else(|| raw_dir.strip_suffix(r"\.git"))
                            .unwrap_or(raw_dir)
                    } else {
                        raw_dir
                    };
                    let resolved = resolve_command_path(git_cwd.as_deref(), trimmed);
                    if !resolved.is_empty() {
                        candidates.push(resolved);
                    }
                    i += 2;
                    continue;
                }
                i += 1;
                continue;
            }
            if let Some(val) = arg
                .strip_prefix("--git-dir=")
                .or_else(|| arg.strip_prefix("--work-tree="))
            {
                let raw_dir = val.trim_end_matches(['/', '\\']);
                let trimmed = if arg.starts_with("--git-dir=") {
                    raw_dir
                        .strip_suffix("/.git")
                        .or_else(|| raw_dir.strip_suffix(r"\.git"))
                        .unwrap_or(raw_dir)
                } else {
                    raw_dir
                };
                let resolved = resolve_command_path(git_cwd.as_deref(), trimmed);
                if !resolved.is_empty() {
                    candidates.push(resolved);
                }
                i += 1;
                continue;
            }
            if matches!(
                arg,
                "-c" | "--config-env" | "--exec-path" | "--namespace" | "--super-prefix"
            ) {
                i += 2;
                continue;
            }
            if arg.starts_with('-') {
                i += 1;
                continue;
            }
            // Subcommand reached.
            if arg == "worktree" {
                let mut j = i + 1;
                while j < statement.len() && statement[j].starts_with('-') {
                    j += 1;
                }
                if j < statement.len() && statement[j] == "add" {
                    if let Some(ref cwd) = git_cwd
                        && !cwd.trim().is_empty()
                    {
                        candidates.push(cwd.clone());
                    }
                    let mut k = j + 1;
                    while k < statement.len() {
                        let sub_arg = statement[k].as_str();
                        if matches!(sub_arg, "-b" | "-B" | "--reason") {
                            k += 2;
                            continue;
                        }
                        if sub_arg.starts_with('-') {
                            k += 1;
                            continue;
                        }
                        // First positional argument to `git worktree add` is `<path>`.
                        let wt_path = resolve_command_path(git_cwd.as_deref(), sub_arg);
                        if !wt_path.is_empty() {
                            candidates.push(wt_path);
                        }
                        break;
                    }
                    return candidates;
                }
            }
            break;
        }
        return Vec::new();
    }

    // Also block `sb-cli delegate start --worktree` (and legacy `workbench-cli`) invoked via shell.
    if (cmd_base.contains("sb-cli")
        || cmd_base.contains("sb_cli_path")
        || cmd_base.contains("workbench-cli")
        || cmd_base.contains("workbench_cli_path"))
        && statement.windows(2).any(|w| w[0] == "delegate" && w[1] == "start")
        && statement
            .iter()
            .any(|a| a == "--worktree" || a.starts_with("--worktree="))
    {
        return initial_cwd
            .map(|c| vec![c.to_string()])
            .unwrap_or_default();
    }

    Vec::new()
}

fn scan_command_for_forbidden_worktree_targets(
    db: &WorkbenchDb,
    command_text: &str,
    initial_cwd: Option<&str>,
    depth: u8,
) -> Option<String> {
    if depth > 3 || command_text.trim().is_empty() {
        return None;
    }
    let tokens = tokenize_shell_words_and_seps(command_text);
    let mut current_cwd = initial_cwd
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    for raw_stmt in tokens.split(|t| *t == ShellToken::Sep) {
        let stmt: Vec<String> = raw_stmt
            .iter()
            .filter_map(|t| match t {
                ShellToken::Word(w) => Some(w.clone()),
                ShellToken::Sep => None,
            })
            .collect();
        if stmt.is_empty() {
            continue;
        }
        let head = command_basename_lower(&stmt[0]);
        if matches!(
            head.as_str(),
            "cd" | "chdir" | "set-location" | "sl" | "push-location" | "pushd"
        ) {
            if let Some(dir_arg) = stmt
                .iter()
                .skip(1)
                .find(|a| !a.eq_ignore_ascii_case("/d") && !a.starts_with('-'))
            {
                let next_dir = resolve_command_path(current_cwd.as_deref(), dir_arg);
                if !next_dir.is_empty() {
                    current_cwd = Some(next_dir);
                }
            }
            continue;
        }

        // Unwrap `powershell -Command "..."` / `pwsh -c "..."` / `cmd /c "..."` / `bash -c "..."`
        if matches!(
            head.as_str(),
            "powershell" | "powershell.exe" | "pwsh" | "pwsh.exe" | "cmd" | "cmd.exe" | "bash" | "sh"
        ) {
            for idx in 1..stmt.len().saturating_sub(1) {
                let flag = stmt[idx].to_ascii_lowercase();
                if matches!(flag.as_str(), "-c" | "-command" | "/c")
                    && let Some(hit) = scan_command_for_forbidden_worktree_targets(
                        db,
                        &stmt[idx + 1],
                        current_cwd.as_deref(),
                        depth + 1,
                    )
                {
                    return Some(hit);
                }
            }
        }

        let candidates = collect_git_worktree_add_targets(&stmt, current_cwd.as_deref());
        for cand in candidates {
            if db
                .resolve_effective_worktree_policy_for_path(&cand)
                .ok()
                .flatten()
                == Some(WorktreePolicy::Forbid)
            {
                return Some(format!(
                    "403 {WORKTREE_FORBIDDEN_ERROR_CODE}: 目录 '{cand}'（或其祖先目录）已被 Worktree 策略禁止（forbid），已拦截 worktree 创建命令"
                ));
            }
        }
    }
    None
}

/// Inspects a shell command approval payload and returns an explicit rejection reason when the
/// command runs `git ... worktree add` (or `sb-cli delegate start --worktree`) targeting a
/// directory governed by `WorktreePolicy::Forbid` (`WO-061`).
pub fn detect_forbidden_git_worktree_add_command(
    db: &WorkbenchDb,
    command_text: &str,
    request_cwd: Option<&str>,
    thread_cwd: Option<&str>,
) -> Option<String> {
    let base_cwd = request_cwd
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| thread_cwd.map(str::trim).filter(|s| !s.is_empty()));
    scan_command_for_forbidden_worktree_targets(db, command_text, base_cwd, 0)
        .or_else(|| {
            if request_cwd.is_some() && thread_cwd.is_some() && request_cwd != thread_cwd {
                scan_command_for_forbidden_worktree_targets(db, command_text, thread_cwd, 0)
            } else {
                None
            }
        })
}

/// Computes the managed sibling worktree root directory `<repo_root>.worktrees`.
pub fn managed_worktrees_root(repo_root: &Path) -> Result<PathBuf, WorktreeError> {
    let file_name = repo_root
        .file_name()
        .and_then(|n| n.to_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            WorktreeError::ProvisionFailed(format!(
                "cannot derive managed worktrees directory for repository root '{}'",
                repo_root.display()
            ))
        })?;
    let parent = repo_root.parent().ok_or_else(|| {
        WorktreeError::ProvisionFailed(format!(
            "repository root '{}' has no parent directory for sibling .worktrees storage",
            repo_root.display()
        ))
    })?;
    Ok(parent.join(format!("{file_name}.worktrees")))
}

fn sanitize_worktree_dir_name(branch: &str) -> String {
    let mut out = String::with_capacity(branch.len());
    for ch in branch.chars() {
        if ch == '/' {
            out.push_str("__");
        } else if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.') {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    let trimmed = out.trim_matches('.');
    if trimmed.is_empty() {
        "worktree".to_string()
    } else {
        trimmed.to_string()
    }
}

fn strip_windows_verbatim_prefix(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
        let raw = path.to_string_lossy();
        if let Some(unc) = raw.strip_prefix(r"\\?\UNC\") {
            return PathBuf::from(format!(r"\\{unc}"));
        }
        if let Some(stripped) = raw.strip_prefix(r"\\?\") {
            return PathBuf::from(stripped);
        }
    }
    path
}

/// Provisions an isolated managed Git worktree under `<repo_root>.worktrees/<branch_dir>` via
/// `git worktree add -b <branch> <path> [<base_ref>]`.
///
/// Strictly:
/// - Re-validates `spec.branch` and `spec.base_ref`.
/// - Confirms the target path stays strictly inside `<repo_root>.worktrees`.
/// - Never auto-merges or auto-deletes branches.
pub fn provision_managed_worktree(
    repo_root: &Path,
    spec: &WorktreeSpec,
) -> Result<ProvisionedWorktree, WorktreeError> {
    let branch = validate_git_ref_arg("worktree_branch", &spec.branch)?;
    let base_ref = match spec.base_ref.as_deref() {
        Some(raw) => Some(validate_git_ref_arg("worktree_base_ref", raw)?),
        None => None,
    };

    if !repo_root.is_dir() {
        return Err(WorktreeError::ProvisionFailed(format!(
            "project path '{}' does not exist or is not a directory",
            repo_root.display()
        )));
    }

    let canonical_root = strip_windows_verbatim_prefix(
        std::fs::canonicalize(repo_root).unwrap_or_else(|_| repo_root.to_path_buf()),
    );
    let managed_root = managed_worktrees_root(&canonical_root)?;
    std::fs::create_dir_all(&managed_root).map_err(|err| {
        WorktreeError::ProvisionFailed(format!(
            "failed to create managed worktrees directory '{}': {err}",
            managed_root.display()
        ))
    })?;

    let dir_name = sanitize_worktree_dir_name(&branch);
    let target_dir = managed_root.join(&dir_name);
    if target_dir
        .components()
        .any(|c| matches!(c, Component::ParentDir))
        || !target_dir.starts_with(&managed_root)
    {
        return Err(WorktreeError::ProvisionFailed(format!(
            "resolved worktree directory '{}' escaped managed root '{}'",
            target_dir.display(),
            managed_root.display()
        )));
    }
    if target_dir.exists() {
        return Err(WorktreeError::ProvisionFailed(format!(
            "managed worktree target directory '{}' already exists",
            target_dir.display()
        )));
    }

    let target_str = target_dir.to_string_lossy().to_string();
    let mut cmd = Command::new("git");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    cmd.current_dir(&canonical_root)
        .arg("worktree")
        .arg("add")
        .arg("-b")
        .arg(&branch)
        .arg(&target_str);
    if let Some(ref base) = base_ref {
        cmd.arg(base);
    }

    let output = cmd.output().map_err(|err| {
        WorktreeError::ProvisionFailed(format!("failed to invoke git worktree add: {err}"))
    })?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
        let detail = if !stderr.is_empty() {
            stderr
        } else if !stdout.is_empty() {
            stdout
        } else {
            format!("exit status {}", output.status)
        };
        return Err(WorktreeError::ProvisionFailed(format!(
            "git worktree add -b '{branch}' failed: {detail}"
        )));
    }

    let final_path = strip_windows_verbatim_prefix(
        std::fs::canonicalize(&target_dir).unwrap_or(target_dir),
    )
    .to_string_lossy()
    .to_string();

    Ok(ProvisionedWorktree {
        path: final_path,
        branch,
        base_ref,
    })
}
