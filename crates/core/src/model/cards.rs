//! Pure, GPUI-free domain models for M0-08 (rounded tool call cards & unified diffs),
//! M0-09 (inline approval & structured question cards with single-resolution semantics),
//! and M0-11 (right-panel confirmed file changes & process memory readings).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::theme::ToolCategory;

use super::PendingInteractionKind;

pub(crate) mod tool_category_serde {
    use serde::{Deserialize, Deserializer, Serializer};

    use crate::theme::ToolCategory;

    pub fn serialize<S>(category: &ToolCategory, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let code = match category {
            ToolCategory::Read => "read",
            ToolCategory::Edit => "edit",
            ToolCategory::Exec => "exec",
            ToolCategory::Web => "web",
            ToolCategory::Agent => "agent",
        };
        serializer.serialize_str(code)
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<ToolCategory, D::Error>
    where
        D: Deserializer<'de>,
    {
        let code = String::deserialize(deserializer)?;
        match code.as_str() {
            "read" => Ok(ToolCategory::Read),
            "edit" => Ok(ToolCategory::Edit),
            "exec" => Ok(ToolCategory::Exec),
            "web" => Ok(ToolCategory::Web),
            "agent" => Ok(ToolCategory::Agent),
            other => Err(serde::de::Error::custom(format!(
                "unknown ToolCategory '{other}'"
            ))),
        }
    }
}

/// Collapses embedded `\r`, `\n`, `\t`, and repeated whitespace into a single line
/// so fixed-height collapsed tool card headers never wrap or vertically clip.
pub fn sanitize_single_line_summary(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len().min(256));
    for word in raw.split_whitespace() {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(word);
    }
    out
}

/// Classification of a large payload stored out-of-line in SQLite `payload_blobs`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PayloadBlobKind {
    CommandOutput,
    UnifiedDiff,
    ReadPreview,
    TextDetail,
}

impl PayloadBlobKind {
    pub const fn code(self) -> &'static str {
        match self {
            Self::CommandOutput => "command_output",
            Self::UnifiedDiff => "unified_diff",
            Self::ReadPreview => "read_preview",
            Self::TextDetail => "text_detail",
        }
    }

    pub fn from_code(code: &str) -> Option<Self> {
        match code {
            "command_output" => Some(Self::CommandOutput),
            "unified_diff" => Some(Self::UnifiedDiff),
            "read_preview" => Some(Self::ReadPreview),
            "text_detail" => Some(Self::TextDetail),
            _ => None,
        }
    }
}

/// Lightweight metadata describing an out-of-line large payload blob in SQLite.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PayloadBlobMeta {
    pub item_id: String,
    pub thread_id: String,
    pub kind: PayloadBlobKind,
    pub byte_len: usize,
    pub line_count: usize,
}

/// On-demand slice specification for reading a portion of a large command output or unified Diff.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PayloadSliceRange {
    /// Byte range `[offset, offset + limit)` snapped to valid UTF-8 character boundaries.
    Bytes { offset: usize, limit: usize },
    /// 0-indexed line range `[start_line, start_line + line_count)`.
    Lines {
        start_line: usize,
        line_count: usize,
    },
}

/// One slice returned on demand from SQLite `payload_blobs`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PayloadSlice {
    pub item_id: String,
    pub thread_id: String,
    pub kind: PayloadBlobKind,
    pub content: String,
    pub range: PayloadSliceRange,
    /// Next byte offset (for `Bytes`) or next 0-based line index (for `Lines`).
    pub next_cursor: usize,
    pub total_bytes: usize,
    pub total_lines: usize,
    pub has_more: bool,
}

/// Execution lifecycle state of a single tool invocation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ToolStatus {
    Running,
    Succeeded,
    Failed,
}

impl ToolStatus {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Running => "执行中",
            Self::Succeeded => "已完成",
            Self::Failed => "失败",
        }
    }

    pub const fn is_running(self) -> bool {
        matches!(self, Self::Running)
    }

    pub const fn is_succeeded(self) -> bool {
        matches!(self, Self::Succeeded)
    }

    pub const fn is_failed(self) -> bool {
        matches!(self, Self::Failed)
    }
}

/// Line classification inside a unified diff hunk.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DiffLineKind {
    Context,
    Added,
    Removed,
}

/// One rendered line inside a [`DiffHunk`], preserving original old/new line numbers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffLine {
    pub kind: DiffLineKind,
    pub old_line: Option<u32>,
    pub new_line: Option<u32>,
    pub content: String,
}

/// A contiguous hunk (`@@ -a,b +c,d @@`) inside a [`UnifiedDiffFile`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffHunk {
    pub header: String,
    pub lines: Vec<DiffLine>,
}

/// Structured unified diff for a single workspace file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnifiedDiffFile {
    pub path: String,
    pub hunks: Vec<DiffHunk>,
    pub additions: usize,
    pub deletions: usize,
    /// Only `true` when confirmed by a completed tool/harness event; unconfirmed previews
    /// (e.g. pending file-change approvals or failed edits) are excluded from the right panel.
    pub confirmed: bool,
}

impl UnifiedDiffFile {
    /// Parses standard unified diff text (with `@@ -old,len +new,len @@` hunk headers)
    /// into structured hunks with exact old/new line numbers and `+N -M` counts.
    pub fn from_unified_diff(
        path: impl Into<String>,
        raw_diff: &str,
        confirmed: bool,
    ) -> Self {
        let mut hunks = Vec::new();
        let mut current_hunk: Option<DiffHunk> = None;
        let mut old_cursor: u32 = 1;
        let mut new_cursor: u32 = 1;
        let mut additions = 0usize;
        let mut deletions = 0usize;

        for raw_line in raw_diff.lines() {
            let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
            if current_hunk.is_none()
                && (line.starts_with("--- ")
                    || line.starts_with("+++ ")
                    || line.starts_with("diff --git"))
            {
                continue;
            }
            if line.starts_with("@@ ") {
                if let Some(hunk) = current_hunk.take() {
                    hunks.push(hunk);
                }
                let (o, n) = parse_hunk_start_lines(line).unwrap_or((1, 1));
                old_cursor = o;
                new_cursor = n;
                current_hunk = Some(DiffHunk {
                    header: line.to_string(),
                    lines: Vec::new(),
                });
                continue;
            }
            if line.starts_with(r"\ No newline at end of file") {
                continue;
            }

            let hunk = current_hunk.get_or_insert_with(|| DiffHunk {
                header: "@@ -1,0 +1,0 @@".to_string(),
                lines: Vec::new(),
            });

            if let Some(rest) = line.strip_prefix('+') {
                additions += 1;
                hunk.lines.push(DiffLine {
                    kind: DiffLineKind::Added,
                    old_line: None,
                    new_line: Some(new_cursor),
                    content: rest.to_string(),
                });
                new_cursor += 1;
            } else if let Some(rest) = line.strip_prefix('-') {
                deletions += 1;
                hunk.lines.push(DiffLine {
                    kind: DiffLineKind::Removed,
                    old_line: Some(old_cursor),
                    new_line: None,
                    content: rest.to_string(),
                });
                old_cursor += 1;
            } else {
                let content = line.strip_prefix(' ').unwrap_or(line);
                hunk.lines.push(DiffLine {
                    kind: DiffLineKind::Context,
                    old_line: Some(old_cursor),
                    new_line: Some(new_cursor),
                    content: content.to_string(),
                });
                old_cursor += 1;
                new_cursor += 1;
            }
        }

        if let Some(hunk) = current_hunk {
            hunks.push(hunk);
        }

        Self {
            path: path.into(),
            hunks,
            additions,
            deletions,
            confirmed,
        }
    }

    /// Parses a multi-file unified diff payload (such as Codex `turn/diff/updated`) into
    /// structured per-file entries, strictly retaining only files with a confirmed path and diff body.
    pub fn parse_multi_file_unified_diff(raw_diff: &str, confirmed: bool) -> Vec<Self> {
        let trimmed = raw_diff.trim();
        if trimmed.is_empty() {
            return Vec::new();
        }

        let mut sections: Vec<Vec<&str>> = Vec::new();
        let mut current: Vec<&str> = Vec::new();
        let mut in_hunk = false;

        for raw_line in raw_diff.lines() {
            let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
            if line.starts_with("diff --git ") {
                if !current.is_empty() {
                    sections.push(std::mem::take(&mut current));
                }
                in_hunk = false;
                current.push(line);
                continue;
            }
            if !in_hunk
                && line.starts_with("--- ")
                && !current.is_empty()
                && current.iter().any(|l| l.starts_with("@@ "))
            {
                sections.push(std::mem::take(&mut current));
                in_hunk = false;
            }
            if line.starts_with("@@ ") {
                in_hunk = true;
            }
            current.push(line);
        }
        if !current.is_empty() {
            sections.push(current);
        }

        let mut files = Vec::new();
        for section in sections {
            let Some(path) = extract_confirmed_diff_path(&section) else {
                continue;
            };
            let body_lines: Vec<&str> = section
                .into_iter()
                .filter(|line| {
                    !line.starts_with("index ")
                        && !line.starts_with("new file mode ")
                        && !line.starts_with("deleted file mode ")
                        && !line.starts_with("old mode ")
                        && !line.starts_with("new mode ")
                        && !line.starts_with("similarity index ")
                        && !line.starts_with("rename from ")
                        && !line.starts_with("rename to ")
                        && !line.starts_with("Binary files ")
                })
                .collect();
            let section_text = body_lines.join("\n");
            let parsed = Self::from_unified_diff(path, &section_text, confirmed);
            if !parsed.hunks.is_empty() || parsed.additions > 0 || parsed.deletions > 0 {
                files.push(parsed);
            }
        }
        files
    }

    /// Synthesizes a single-file unified diff for whole-file additions or deletions
    /// (used by legacy `applyPatchApproval` `add` / `delete` file-change previews).
    pub fn from_whole_file_change(
        path: impl Into<String>,
        content: &str,
        is_add: bool,
        confirmed: bool,
    ) -> Self {
        let lines: Vec<&str> = content.lines().collect();
        let count = lines.len();
        let header = if is_add {
            format!("@@ -0,0 +1,{count} @@")
        } else {
            format!("@@ -1,{count} +0,0 @@")
        };
        let mut raw = String::with_capacity(content.len() + header.len() + count * 2 + 2);
        raw.push_str(&header);
        for line in lines {
            raw.push('\n');
            raw.push(if is_add { '+' } else { '-' });
            raw.push_str(line);
        }
        Self::from_unified_diff(path, &raw, confirmed)
    }

    pub fn stats_label(&self) -> String {
        format!("+{} -{}", self.additions, self.deletions)
    }

    pub fn first_line_hint(&self) -> Option<u32> {
        self.hunks
            .first()?
            .lines
            .iter()
            .find_map(|line| line.new_line.or(line.old_line))
    }
}

fn extract_confirmed_diff_path(section: &[&str]) -> Option<String> {
    let mut git_old: Option<String> = None;
    let mut git_new: Option<String> = None;
    let mut minus_path: Option<String> = None;
    let mut plus_path: Option<String> = None;

    for &line in section {
        if line.starts_with("@@ ") {
            break;
        }
        if let Some(rest) = line.strip_prefix("diff --git ")
            && let Some((a, b)) = parse_diff_git_paths(rest)
        {
            git_old = normalize_diff_header_path(a);
            git_new = normalize_diff_header_path(b);
        } else if let Some(rest) = line.strip_prefix("+++ ") {
            plus_path = normalize_diff_header_path(rest);
        } else if let Some(rest) = line.strip_prefix("--- ") {
            minus_path = normalize_diff_header_path(rest);
        }
    }

    plus_path.or(git_new).or(minus_path).or(git_old)
}

fn parse_diff_git_paths(rest: &str) -> Option<(&str, &str)> {
    let rest = rest.trim();
    if let Some(b_idx) = rest.rfind(" \"b/") {
        return Some((&rest[..b_idx], &rest[b_idx + 1..]));
    }
    if let Some(b_idx) = rest.rfind(" b/") {
        return Some((&rest[..b_idx], &rest[b_idx + 1..]));
    }
    let mut parts = rest.split_whitespace();
    let a = parts.next()?;
    let b = parts.next()?;
    Some((a, b))
}

fn normalize_diff_header_path(raw: &str) -> Option<String> {
    let without_tab = raw.split('\t').next().unwrap_or(raw).trim();
    let unquoted = without_tab
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .unwrap_or(without_tab);
    if unquoted.is_empty() || unquoted == "/dev/null" {
        return None;
    }
    let stripped = unquoted
        .strip_prefix("a/")
        .or_else(|| unquoted.strip_prefix("b/"))
        .unwrap_or(unquoted)
        .trim();
    if stripped.is_empty() {
        None
    } else {
        Some(stripped.to_string())
    }
}

fn parse_hunk_start_lines(header: &str) -> Option<(u32, u32)> {
    // Format: @@ -old_start[,old_len] +new_start[,new_len] @@ ...
    let rest = header.strip_prefix("@@ ")?;
    let mut parts = rest.split_whitespace();
    let old_token = parts.next()?.strip_prefix('-')?;
    let new_token = parts.next()?.strip_prefix('+')?;
    let old_start = old_token.split(',').next()?.parse::<u32>().ok()?;
    let new_start = new_token.split(',').next()?.parse::<u32>().ok()?;
    Some((old_start.max(1), new_start.max(1)))
}

/// Structured detail payload revealed when a [`ToolCallRecord`] is expanded.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ToolPayload {
    Command {
        command: String,
        output: String,
        exit_code: Option<i32>,
        cwd: Option<String>,
    },
    Diff {
        files: Vec<UnifiedDiffFile>,
    },
    ReadResult {
        path: String,
        line_range: Option<String>,
        preview: String,
    },
    Text {
        detail: String,
    },
}

/// Complete record for one rounded tool call card in the conversation transcript (M0-08).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCallRecord {
    pub id: String,
    #[serde(with = "tool_category_serde")]
    pub category: ToolCategory,
    pub tool_name: String,
    pub summary: String,
    pub status: ToolStatus,
    pub line_count: Option<usize>,
    pub duration_ms: Option<u64>,
    pub payload: ToolPayload,
    pub expanded: bool,
}

impl ToolCallRecord {
    /// Aggregates total `(+additions, -deletions)` across all diff files if this is an edit tool.
    pub fn diff_stats(&self) -> Option<(usize, usize)> {
        match &self.payload {
            ToolPayload::Diff { files } if !files.is_empty() => {
                let add = files.iter().map(|f| f.additions).sum();
                let del = files.iter().map(|f| f.deletions).sum();
                Some((add, del))
            }
            _ => None,
        }
    }

    /// Formats duration compactly (`420ms` or `2.4s`).
    pub fn duration_label(&self) -> Option<String> {
        let ms = self.duration_ms?;
        if ms < 1000 {
            Some(format!("{ms}ms"))
        } else if ms.is_multiple_of(1000) {
            Some(format!("{}s", ms / 1000))
        } else {
            Some(format!("{:.1}s", (ms as f64) / 1000.0))
        }
    }

    /// Concise non-diff stat badge (`42 行` or duration) shown on the collapsed header row.
    pub fn secondary_stat_label(&self) -> Option<String> {
        if let Some(lines) = self.line_count {
            return Some(format!("{lines} 行"));
        }
        self.duration_label()
    }

    /// Single-line sanitized summary safe for the fixed-height 40 DIP collapsed card header.
    /// Collapses embedded newlines/tabs/excess whitespace even for records loaded from older SQLite rows.
    pub fn collapsed_summary(&self) -> String {
        sanitize_single_line_summary(&self.summary)
    }

    /// Toggles collapsed/expanded state and returns the new `expanded` boolean.
    pub fn toggle_expanded(&mut self) -> bool {
        self.expanded = !self.expanded;
        self.expanded
    }

    /// Applies an on-demand [`PayloadSlice`] fetched from SQLite into this tool card's display payload.
    pub fn apply_payload_slice(&mut self, slice: &PayloadSlice) {
        let append = match slice.range {
            PayloadSliceRange::Bytes { offset, .. } => offset > 0,
            PayloadSliceRange::Lines { start_line, .. } => start_line > 0,
        };
        match (&mut self.payload, slice.kind) {
            (ToolPayload::Command { output, .. }, PayloadBlobKind::CommandOutput) => {
                if append && !output.is_empty() {
                    output.push_str(&slice.content);
                } else {
                    *output = slice.content.clone();
                }
            }
            (ToolPayload::ReadResult { preview, .. }, PayloadBlobKind::ReadPreview) => {
                if append && !preview.is_empty() {
                    preview.push_str(&slice.content);
                } else {
                    *preview = slice.content.clone();
                }
            }
            (ToolPayload::Text { detail }, PayloadBlobKind::TextDetail) => {
                if append && !detail.is_empty() {
                    detail.push_str(&slice.content);
                } else {
                    *detail = slice.content.clone();
                }
            }
            (ToolPayload::Diff { files }, PayloadBlobKind::UnifiedDiff) => {
                if let Ok(parsed_files) = serde_json::from_str::<Vec<UnifiedDiffFile>>(&slice.content)
                {
                    *files = parsed_files;
                } else {
                    let confirmed = files.first().is_none_or(|f| f.confirmed);
                    let multi =
                        UnifiedDiffFile::parse_multi_file_unified_diff(&slice.content, confirmed);
                    if !multi.is_empty() {
                        if append {
                            files.extend(multi);
                        } else {
                            *files = multi;
                        }
                    } else {
                        let path = files
                            .first()
                            .map(|f| f.path.clone())
                            .unwrap_or_else(|| self.summary.clone());
                        let parsed =
                            UnifiedDiffFile::from_unified_diff(path, &slice.content, confirmed);
                        if append {
                            if let Some(first) = files.first_mut() {
                                first.hunks.extend(parsed.hunks);
                                first.additions += parsed.additions;
                                first.deletions += parsed.deletions;
                            } else {
                                files.push(parsed);
                            }
                        } else {
                            *files = vec![parsed];
                        }
                    }
                }
            }
            _ => {}
        }
    }
}

/// Aggregates confirmed file diffs across a sequence of [`ToolCallRecord`]s grouped by file path.
///
/// Unconfirmed diffs or diffs belonging to running/failed tool calls are strictly excluded.
pub fn aggregate_confirmed_file_changes<'a>(
    tools: impl IntoIterator<Item = &'a ToolCallRecord>,
) -> Vec<UnifiedDiffFile> {
    let mut ordered_paths: Vec<String> = Vec::new();
    let mut by_path: BTreeMap<String, UnifiedDiffFile> = BTreeMap::new();

    for tool in tools {
        if !tool.status.is_succeeded() {
            continue;
        }
        let ToolPayload::Diff { files } = &tool.payload else {
            continue;
        };
        for file in files {
            if !file.confirmed {
                continue;
            }
            if let Some(existing) = by_path.get_mut(&file.path) {
                existing.hunks.extend(file.hunks.iter().cloned());
                existing.additions += file.additions;
                existing.deletions += file.deletions;
            } else {
                ordered_paths.push(file.path.clone());
                by_path.insert(file.path.clone(), file.clone());
            }
        }
    }

    ordered_paths
        .into_iter()
        .filter_map(|path| by_path.remove(&path))
        .collect()
}

/// Merges confirmed [`UnifiedDiffFile`] slices by file path while strictly dropping unconfirmed entries.
pub fn merge_confirmed_diff_files(
    existing: &[UnifiedDiffFile],
    incoming: &[UnifiedDiffFile],
) -> Vec<UnifiedDiffFile> {
    let mut ordered_paths: Vec<String> = Vec::new();
    let mut by_path: BTreeMap<String, UnifiedDiffFile> = BTreeMap::new();

    for file in existing.iter().chain(incoming.iter()) {
        if !file.confirmed || file.path.trim().is_empty() {
            continue;
        }
        if let Some(prev) = by_path.get_mut(&file.path) {
            prev.hunks.extend(file.hunks.iter().cloned());
            prev.additions += file.additions;
            prev.deletions += file.deletions;
        } else {
            ordered_paths.push(file.path.clone());
            by_path.insert(file.path.clone(), file.clone());
        }
    }

    ordered_paths
        .into_iter()
        .filter_map(|path| by_path.remove(&path))
        .collect()
}

/// Target kind of an inline approval card.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ApprovalTargetKind {
    Command,
    FileChange,
    Elicitation,
    Permissions,
    Confirm,
}

impl ApprovalTargetKind {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Command => "命令审批",
            Self::FileChange => "文件改动审批",
            Self::Elicitation => "MCP 确认请求",
            Self::Permissions => "权限授予请求",
            Self::Confirm => "Pi 确认请求",
        }
    }

    pub const fn confirm_label(self) -> &'static str {
        match self {
            Self::Command | Self::FileChange => "批准",
            Self::Elicitation | Self::Permissions | Self::Confirm => "确认",
        }
    }

    pub const fn reject_label(self) -> &'static str {
        match self {
            Self::Command | Self::FileChange | Self::Confirm => "拒绝",
            Self::Elicitation | Self::Permissions => "取消",
        }
    }
}

/// Structured details for a command or file-change approval request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalDetail {
    pub target: ApprovalTargetKind,
    pub command: Option<String>,
    pub cwd: Option<String>,
    pub diff_files: Vec<UnifiedDiffFile>,
    pub reason: Option<String>,
}

/// Selectable option inside a structured question card.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuestionOption {
    pub id: String,
    pub label: String,
    pub description: Option<String>,
}

/// One independent question prompt inside a structured [`QuestionDetail`] card (`WO-063`).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct QuestionPromptItem {
    pub id: String,
    #[serde(default)]
    pub header: String,
    pub question: String,
    #[serde(default)]
    pub is_multi_select: bool,
    #[serde(default)]
    pub options: Vec<QuestionOption>,
    #[serde(default)]
    pub allow_free_text: bool,
    #[serde(default)]
    pub multiline: bool,
    #[serde(default)]
    pub free_text_placeholder: Option<String>,
    #[serde(default)]
    pub selected_option_ids: Vec<String>,
    #[serde(default)]
    pub draft_free_text: String,
}

impl QuestionPromptItem {
    pub fn option_label(&self, option_id: &str) -> Option<&str> {
        self.options
            .iter()
            .find(|opt| opt.id == option_id)
            .map(|opt| opt.label.as_str())
    }

    pub fn has_submit_content(&self) -> bool {
        if self.options.is_empty() && !self.allow_free_text {
            return true;
        }
        !self.selected_option_ids.is_empty() || !self.draft_free_text.trim().is_empty()
    }

    pub fn toggle_option(&mut self, option_id: &str) -> bool {
        if !self.options.iter().any(|o| o.id == option_id) {
            return false;
        }
        if self.is_multi_select {
            if let Some(pos) = self
                .selected_option_ids
                .iter()
                .position(|id| id == option_id)
            {
                self.selected_option_ids.remove(pos);
            } else {
                self.selected_option_ids.push(option_id.to_string());
            }
        } else if self.selected_option_ids.as_slice() == [option_id] {
            self.selected_option_ids.clear();
        } else {
            self.selected_option_ids.clear();
            self.selected_option_ids.push(option_id.to_string());
        }
        true
    }
}

/// Submitted answer for one prompt inside a multi-question interaction card (`WO-063`).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct QuestionPromptAnswer {
    pub prompt_id: String,
    #[serde(default)]
    pub selected_options: Vec<String>,
    #[serde(default)]
    pub free_text: Option<String>,
}

/// Structured question fields (single-select or multi-select + optional custom text input).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct QuestionDetail {
    pub prompt: String,
    pub multi_select: bool,
    pub options: Vec<QuestionOption>,
    pub allow_free_text: bool,
    #[serde(default)]
    pub multiline: bool,
    pub free_text_placeholder: Option<String>,
    pub draft_selected: Vec<String>,
    pub draft_free_text: String,
    /// Structured per-question prompts for multi-question interactions (`WO-063`).
    /// Empty for legacy / single-question cards to preserve 100% SQLite & RPC compatibility.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub prompts: Vec<QuestionPromptItem>,
}

impl QuestionDetail {
    pub fn has_structured_prompts(&self) -> bool {
        !self.prompts.is_empty()
    }

    pub fn option_label(&self, option_id: &str) -> Option<&str> {
        self.options
            .iter()
            .find(|opt| opt.id == option_id)
            .map(|opt| opt.label.as_str())
            .or_else(|| {
                self.prompts
                    .iter()
                    .find_map(|p| p.option_label(option_id))
            })
    }

    pub fn has_submit_content(&self) -> bool {
        if !self.prompts.is_empty() {
            return self.prompts.iter().all(QuestionPromptItem::has_submit_content);
        }
        !self.draft_selected.is_empty() || !self.draft_free_text.trim().is_empty()
    }

    /// Collects current draft selections and free-text entries per structured prompt.
    pub fn collect_prompt_answers(&self) -> Vec<QuestionPromptAnswer> {
        self.prompts
            .iter()
            .map(|p| {
                let free_text = if p.allow_free_text && !p.draft_free_text.trim().is_empty() {
                    Some(if p.multiline {
                        p.draft_free_text.clone()
                    } else {
                        p.draft_free_text.trim().to_string()
                    })
                } else {
                    None
                };
                QuestionPromptAnswer {
                    prompt_id: p.id.clone(),
                    selected_options: p.selected_option_ids.clone(),
                    free_text,
                }
            })
            .collect()
    }

    /// Atomically validates `answers` against every item in `self.prompts` and writes the
    /// normalized answers back into `self.prompts` on success.
    pub fn validate_and_apply_multi_answers(
        &mut self,
        answers: &[QuestionPromptAnswer],
    ) -> Option<Vec<QuestionPromptAnswer>> {
        if self.prompts.is_empty() {
            return None;
        }
        let mut normalized = Vec::with_capacity(self.prompts.len());
        for prompt in &self.prompts {
            let input = answers.iter().find(|a| a.prompt_id == prompt.id);
            let mut valid_selected = Vec::new();
            if let Some(ans) = input {
                for opt_id in &ans.selected_options {
                    if prompt.options.iter().any(|o| o.id == *opt_id)
                        && !valid_selected.contains(opt_id)
                    {
                        valid_selected.push(opt_id.clone());
                        if !prompt.is_multi_select {
                            break;
                        }
                    }
                }
            }
            let final_text = if prompt.allow_free_text {
                input.and_then(|a| a.free_text.as_ref()).and_then(|s| {
                    if s.trim().is_empty() {
                        None
                    } else if prompt.multiline {
                        Some(s.clone())
                    } else {
                        Some(s.trim().to_string())
                    }
                })
            } else {
                None
            };
            let needs_answer = !prompt.options.is_empty() || prompt.allow_free_text;
            if needs_answer && valid_selected.is_empty() && final_text.is_none() {
                return None;
            }
            normalized.push(QuestionPromptAnswer {
                prompt_id: prompt.id.clone(),
                selected_options: valid_selected,
                free_text: final_text,
            });
        }
        for (prompt, ans) in self.prompts.iter_mut().zip(&normalized) {
            prompt.selected_option_ids = ans.selected_options.clone();
            prompt.draft_free_text = ans.free_text.clone().unwrap_or_default();
        }
        Some(normalized)
    }
}

/// Payload distinguishing approval vs structured question interaction cards.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum InteractionPayload {
    Approval(ApprovalDetail),
    Question(QuestionDetail),
}

/// Final, immutable audit outcome recorded directly on an [`InteractionCard`] once resolved.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum InteractionResolution {
    Approved {
        note: Option<String>,
    },
    Rejected {
        note: Option<String>,
    },
    Submitted {
        selected_options: Vec<String>,
        free_text: Option<String>,
    },
    SubmittedMulti {
        answers: Vec<QuestionPromptAnswer>,
    },
    Cancelled,
    /// Automatically settled due to turn cancellation, server resolution, or transport disconnect.
    Settled {
        reason: String,
    },
}

/// Sentinel prefix encoded inside [`InteractionResolution::Approved::note`] for session-scoped
/// approvals (`acceptForSession` / MCP `_meta.persist = "session"`), preserving full enum and
/// serialization compatibility across all adapters and persisted SQLite rows (`WO-088`, `C-03`).
pub const SESSION_APPROVAL_NOTE_MARKER: &str = "__workbench_approve_for_session__";

impl InteractionResolution {
    /// Encodes an optional user note with [`SESSION_APPROVAL_NOTE_MARKER`] so approval flows can
    /// persist and transmit session-scoped approvals without changing enum layout (`WO-088`, `C-03`).
    pub fn encode_session_approval_note(note: Option<String>) -> String {
        match note.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            Some(trimmed) => {
                if trimmed == SESSION_APPROVAL_NOTE_MARKER
                    || trimmed.starts_with(&format!("{SESSION_APPROVAL_NOTE_MARKER}:"))
                {
                    trimmed.to_string()
                } else {
                    format!("{SESSION_APPROVAL_NOTE_MARKER}:{trimmed}")
                }
            }
            None => SESSION_APPROVAL_NOTE_MARKER.to_string(),
        }
    }

    /// Constructs a session-scoped approval resolution (`acceptForSession`, `WO-088`, `C-03`).
    pub fn approved_for_session(note: Option<String>) -> Self {
        Self::Approved {
            note: Some(Self::encode_session_approval_note(note)),
        }
    }

    /// Returns `true` when this resolution is a session-scoped approval (`WO-088`, `C-03`).
    pub fn is_approved_for_session(&self) -> bool {
        match self {
            Self::Approved { note: Some(raw) } => {
                let trimmed = raw.trim();
                trimmed == SESSION_APPROVAL_NOTE_MARKER
                    || trimmed
                        .strip_prefix(SESSION_APPROVAL_NOTE_MARKER)
                        .is_some_and(|rest| rest.starts_with(':'))
            }
            _ => false,
        }
    }

    /// Returns the human-readable user note on an approval/rejection, stripping any internal
    /// session-approval marker (`WO-088`, `C-03`).
    pub fn display_note(&self) -> Option<&str> {
        match self {
            Self::Approved { note: Some(raw) } => {
                let trimmed = raw.trim();
                if trimmed == SESSION_APPROVAL_NOTE_MARKER {
                    None
                } else if let Some(rest) = trimmed
                    .strip_prefix(SESSION_APPROVAL_NOTE_MARKER)
                    .and_then(|s| s.strip_prefix(':'))
                {
                    let cleaned = rest.trim();
                    (!cleaned.is_empty()).then_some(cleaned)
                } else if trimmed.is_empty() {
                    None
                } else {
                    Some(trimmed)
                }
            }
            Self::Rejected { note: Some(raw) } => {
                let trimmed = raw.trim();
                (!trimmed.is_empty()).then_some(trimmed)
            }
            _ => None,
        }
    }

    pub fn badge(&self) -> &'static str {
        match self {
            Self::Approved { .. } if self.is_approved_for_session() => "本会话已批准",
            Self::Approved { .. } => "已批准",
            Self::Rejected { .. } => "已拒绝",
            Self::Submitted { .. } | Self::SubmittedMulti { .. } => "已提交",
            Self::Cancelled => "已取消",
            Self::Settled { .. } => "已结清",
        }
    }

    pub const fn is_positive(&self) -> bool {
        matches!(
            self,
            Self::Approved { .. } | Self::Submitted { .. } | Self::SubmittedMulti { .. }
        )
    }

    /// Produces a concise human-readable audit record written on the card itself.
    pub fn summary_text(&self, payload: &InteractionPayload) -> String {
        match self {
            Self::Approved { .. } => {
                let prefix = if self.is_approved_for_session() {
                    "本会话已批准"
                } else {
                    "已批准"
                };
                match self.display_note() {
                    Some(note) => format!("{prefix}：{note}"),
                    None => prefix.to_string(),
                }
            }
            Self::Rejected { note: Some(note) } if !note.trim().is_empty() => {
                format!("已拒绝：{}", note.trim())
            }
            Self::Rejected { .. } => "已拒绝".to_string(),
            Self::Cancelled => "已取消".to_string(),
            Self::Settled { reason } => {
                let trimmed = reason.trim();
                if trimmed.is_empty() {
                    "已自动结清".to_string()
                } else {
                    trimmed.to_string()
                }
            }
            Self::Submitted {
                selected_options,
                free_text,
            } => {
                let mut parts = Vec::new();
                if !selected_options.is_empty() {
                    let labels: Vec<String> = selected_options
                        .iter()
                        .map(|opt_id| {
                            if let InteractionPayload::Question(q) = payload {
                                q.option_label(opt_id).unwrap_or(opt_id).to_string()
                            } else {
                                opt_id.clone()
                            }
                        })
                        .collect();
                    parts.push(labels.join("、"));
                }
                if let Some(text) = free_text
                    && !text.trim().is_empty()
                {
                    parts.push(format!("补充：{}", text.trim()));
                }
                if parts.is_empty() {
                    "已提交".to_string()
                } else {
                    format!("已提交：{}", parts.join("；"))
                }
            }
            Self::SubmittedMulti { answers } => {
                let mut item_summaries = Vec::new();
                for (idx, ans) in answers.iter().enumerate() {
                    let prompt = match payload {
                        InteractionPayload::Question(q) => q
                            .prompts
                            .iter()
                            .find(|p| p.id == ans.prompt_id)
                            .or_else(|| q.prompts.get(idx)),
                        InteractionPayload::Approval(_) => None,
                    };
                    let mut parts = Vec::new();
                    if !ans.selected_options.is_empty() {
                        let labels: Vec<String> = ans
                            .selected_options
                            .iter()
                            .map(|opt_id| {
                                prompt
                                    .and_then(|p| p.option_label(opt_id))
                                    .unwrap_or(opt_id)
                                    .to_string()
                            })
                            .collect();
                        parts.push(labels.join("、"));
                    }
                    if let Some(text) = ans.free_text.as_deref()
                        && !text.trim().is_empty()
                    {
                        parts.push(format!("补充：{}", text.trim()));
                    }
                    if !parts.is_empty() {
                        let prefix = prompt
                            .map(|p| p.header.trim())
                            .filter(|h| !h.is_empty())
                            .map(|h| format!("[{h}] "))
                            .unwrap_or_default();
                        item_summaries.push(format!("{prefix}{}", parts.join("；")));
                    }
                }
                if item_summaries.is_empty() {
                    "已提交".to_string()
                } else {
                    format!("已提交：{}", item_summaries.join(" | "))
                }
            }
        }
    }
}

/// Interactive inline approval or structured question card embedded in a thread transcript (M0-09).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InteractionCard {
    pub id: String,
    pub related_tool_id: Option<String>,
    pub title: String,
    pub summary: String,
    pub payload: InteractionPayload,
    pub resolution: Option<InteractionResolution>,
}

impl InteractionCard {
    pub fn kind(&self) -> PendingInteractionKind {
        match self.payload {
            InteractionPayload::Approval(_) => PendingInteractionKind::Approval,
            InteractionPayload::Question(_) => PendingInteractionKind::Question,
        }
    }

    pub fn is_pending(&self) -> bool {
        self.resolution.is_none()
    }

    pub fn is_resolved(&self) -> bool {
        self.resolution.is_some()
    }

    /// Toggles an option in a pending structured question card (single-select replaces;
    /// multi-select toggles membership). Returns `false` if already resolved or unknown option.
    pub fn toggle_option(&mut self, option_id: &str) -> bool {
        if self.is_resolved() {
            return false;
        }
        let InteractionPayload::Question(detail) = &mut self.payload else {
            return false;
        };
        if !detail.prompts.is_empty() {
            return detail
                .prompts
                .iter_mut()
                .any(|prompt| prompt.toggle_option(option_id));
        }
        if !detail.options.iter().any(|o| o.id == option_id) {
            return false;
        }

        if detail.multi_select {
            if let Some(pos) = detail.draft_selected.iter().position(|id| id == option_id) {
                detail.draft_selected.remove(pos);
            } else {
                detail.draft_selected.push(option_id.to_string());
            }
        } else if detail.draft_selected.as_slice() == [option_id] {
            detail.draft_selected.clear();
        } else {
            detail.draft_selected.clear();
            detail.draft_selected.push(option_id.to_string());
        }
        true
    }

    /// Updates draft custom text on a pending question card.
    pub fn set_free_text(&mut self, text: String) -> bool {
        if self.is_resolved() {
            return false;
        }
        let InteractionPayload::Question(detail) = &mut self.payload else {
            return false;
        };
        if !detail.allow_free_text {
            return false;
        }
        detail.draft_free_text = text;
        true
    }

    /// Updates draft custom text on one specific prompt of a multi-question card (`WO-063`).
    pub fn set_prompt_free_text(&mut self, prompt_index: usize, text: String) -> bool {
        if self.is_resolved() {
            return false;
        }
        let InteractionPayload::Question(detail) = &mut self.payload else {
            return false;
        };
        let Some(prompt) = detail.prompts.get_mut(prompt_index) else {
            return false;
        };
        if !prompt.allow_free_text {
            return false;
        }
        prompt.draft_free_text = text;
        true
    }

    pub fn can_submit_question(&self) -> bool {
        if self.is_resolved() {
            return false;
        }
        match &self.payload {
            InteractionPayload::Question(detail) => detail.has_submit_content(),
            InteractionPayload::Approval(_) => false,
        }
    }

    pub fn resolution_summary(&self) -> Option<String> {
        self.resolution
            .as_ref()
            .map(|res| res.summary_text(&self.payload))
    }
}

/// Structured process memory readings displayed on the right panel "信息" big-number cards (M0-11 & M1-03).
///
/// Uses explicit `Option<u64>` (in KiB) so unmeasured states render cleanly as
/// "0 进程 / 待采样" without fabricating placeholder metrics.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MemoryReadings {
    pub app_private_ws_kib: Option<u64>,
    pub codex_private_ws_kib: Option<u64>,
    pub other_children_private_ws_kib: Option<u64>,
    pub harness_private_ws_kib: Option<u64>,
    pub tree_current_kib: Option<u64>,
    pub tree_peak_kib: Option<u64>,
    pub active_harness_processes: usize,
}

impl MemoryReadings {
    pub const fn unmeasured() -> Self {
        Self {
            app_private_ws_kib: None,
            codex_private_ws_kib: None,
            other_children_private_ws_kib: None,
            harness_private_ws_kib: None,
            tree_current_kib: None,
            tree_peak_kib: None,
            active_harness_processes: 0,
        }
    }

    pub fn update_app_private_ws_kib(&mut self, kib: u64) {
        self.app_private_ws_kib = Some(kib);
        let total = kib.saturating_add(self.harness_private_ws_kib.unwrap_or(0));
        self.tree_current_kib = Some(total);
        self.tree_peak_kib = Some(self.tree_peak_kib.map_or(total, |prev| prev.max(total)));
    }

    /// Applies a full Windows Job Object process-tree telemetry snapshot from `CoreRuntime`.
    pub fn apply_process_tree_telemetry(
        &mut self,
        telemetry: &crate::process::ProcessTreeTelemetry,
    ) {
        let app_kib = telemetry.app_private_ws_kib();
        let codex_kib = telemetry.codex_private_ws_kib();
        let other_kib = telemetry.other_children_private_ws_kib();
        let harness_kib = telemetry.harness_total_private_ws_kib();
        let current_kib = telemetry.total_private_ws_kib();
        let peak_kib = telemetry.peak_total_private_ws_kib();

        self.app_private_ws_kib = Some(app_kib);
        self.active_harness_processes = telemetry.alive_child_processes;
        if telemetry.alive_child_processes > 0 {
            self.codex_private_ws_kib = Some(codex_kib);
            self.other_children_private_ws_kib = Some(other_kib);
            self.harness_private_ws_kib = Some(harness_kib);
        } else {
            self.codex_private_ws_kib = None;
            self.other_children_private_ws_kib = None;
            self.harness_private_ws_kib = None;
        }
        self.tree_current_kib = Some(current_kib);
        self.tree_peak_kib = Some(self.tree_peak_kib.map_or(peak_kib, |prev| prev.max(peak_kib)));
    }

    pub fn format_mib(kib: Option<u64>) -> String {
        match kib {
            Some(v) => format!("{:.1} MiB", (v as f64) / 1024.0),
            None => "待采样".to_string(),
        }
    }

    pub fn harness_headline(&self) -> String {
        if self.active_harness_processes == 0 {
            "0 进程".to_string()
        } else {
            format!("{} 进程", self.active_harness_processes)
        }
    }

    pub fn harness_subtitle(&self) -> String {
        if self.active_harness_processes == 0 {
            if self.app_private_ws_kib.is_some() {
                "零常驻 Harness / MCP".to_string()
            } else {
                "待采样 · 零常驻 Harness".to_string()
            }
        } else {
            let other_kib = self.other_children_private_ws_kib.unwrap_or(0);
            if other_kib > 0 {
                format!(
                    "Codex {} + 子进程 {}",
                    Self::format_mib(self.codex_private_ws_kib),
                    Self::format_mib(Some(other_kib)),
                )
            } else {
                format!(
                    "私有工作集 {} · 峰值 {}",
                    Self::format_mib(self.harness_private_ws_kib),
                    Self::format_mib(self.tree_peak_kib)
                )
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unified_diff_skips_file_headers_before_hunk_but_keeps_triple_dash_and_plus_inside_hunk() {
        let raw = "\
diff --git a/queries/init.sql b/queries/init.sql
--- a/queries/init.sql
+++ b/queries/init.sql
@@ -1,3 +1,3 @@
 SELECT 1;
--- old sql comment
+++ new marker line
 SELECT 2;";

        let parsed = UnifiedDiffFile::from_unified_diff("queries/init.sql", raw, true);
        assert_eq!(parsed.hunks.len(), 1);
        assert_eq!(parsed.additions, 1);
        assert_eq!(parsed.deletions, 1);

        let lines = &parsed.hunks[0].lines;
        assert_eq!(lines.len(), 4);
        assert_eq!(lines[0].kind, DiffLineKind::Context);
        assert_eq!(lines[0].content, "SELECT 1;");

        assert_eq!(lines[1].kind, DiffLineKind::Removed);
        assert_eq!(lines[1].old_line, Some(2));
        assert_eq!(lines[1].new_line, None);
        assert_eq!(lines[1].content, "-- old sql comment");

        assert_eq!(lines[2].kind, DiffLineKind::Added);
        assert_eq!(lines[2].old_line, None);
        assert_eq!(lines[2].new_line, Some(2));
        assert_eq!(lines[2].content, "++ new marker line");

        assert_eq!(lines[3].kind, DiffLineKind::Context);
        assert_eq!(lines[3].old_line, Some(3));
        assert_eq!(lines[3].new_line, Some(3));
        assert_eq!(lines[3].content, "SELECT 2;");
    }

    #[test]
    fn memory_readings_tracks_monotonic_peak_and_zero_process_harness_truthfully() {
        let mut readings = MemoryReadings::unmeasured();
        assert_eq!(readings.app_private_ws_kib, None);
        assert_eq!(readings.tree_peak_kib, None);
        assert_eq!(readings.harness_headline(), "0 进程");
        assert!(readings.harness_subtitle().contains("待采样"));

        readings.update_app_private_ws_kib(48_128);
        assert_eq!(readings.app_private_ws_kib, Some(48_128));
        assert_eq!(readings.tree_peak_kib, Some(48_128));
        assert_eq!(readings.harness_headline(), "0 进程");
        assert_eq!(readings.harness_subtitle(), "零常驻 Harness / MCP");

        // Lower sample keeps the monotonic tree peak intact.
        readings.update_app_private_ws_kib(42_000);
        assert_eq!(readings.app_private_ws_kib, Some(42_000));
        assert_eq!(readings.tree_peak_kib, Some(48_128));
    }

    #[test]
    fn memory_readings_applies_full_process_tree_telemetry_and_recovers_after_exit() {
        let mut readings = MemoryReadings::unmeasured();
        let active = crate::process::ProcessTreeTelemetry {
            app_pid: 100,
            app_private_ws_bytes: 20 * 1024 * 1024,
            codex_pid: Some(200),
            codex_private_ws_bytes: 18 * 1024 * 1024,
            other_children_private_ws_bytes: 4 * 1024 * 1024,
            total_private_ws_bytes: 42 * 1024 * 1024,
            peak_total_private_ws_bytes: 42 * 1024 * 1024,
            alive_child_processes: 2,
            alive_child_pids: vec![200, 201],
            skipped_pids: 0,
        };
        readings.apply_process_tree_telemetry(&active);
        assert_eq!(readings.active_harness_processes, 2);
        assert_eq!(readings.harness_headline(), "2 进程");
        assert!(readings.harness_subtitle().contains("Codex 18.0 MiB"));
        assert!(readings.harness_subtitle().contains("子进程 4.0 MiB"));
        assert_eq!(readings.tree_current_kib, Some(42 * 1024));
        assert_eq!(readings.tree_peak_kib, Some(42 * 1024));

        let idle_after = crate::process::ProcessTreeTelemetry {
            app_pid: 100,
            app_private_ws_bytes: 19 * 1024 * 1024,
            codex_pid: None,
            codex_private_ws_bytes: 0,
            other_children_private_ws_bytes: 0,
            total_private_ws_bytes: 19 * 1024 * 1024,
            peak_total_private_ws_bytes: 42 * 1024 * 1024,
            alive_child_processes: 0,
            alive_child_pids: Vec::new(),
            skipped_pids: 0,
        };
        readings.apply_process_tree_telemetry(&idle_after);
        assert_eq!(readings.active_harness_processes, 0);
        assert_eq!(readings.tree_current_kib, Some(19 * 1024));
        assert_eq!(readings.tree_peak_kib, Some(42 * 1024));
        assert_eq!(readings.harness_headline(), "0 进程");
        assert_eq!(readings.harness_subtitle(), "零常驻 Harness / MCP");
    }

    #[test]
    fn parse_multi_file_unified_diff_extracts_only_confirmed_paths_and_stats() {
        let raw = concat!(
            "diff --git a/crates/core/src/lib.rs b/crates/core/src/lib.rs\n",
            "index 1111111..2222222 100644\n",
            "--- a/crates/core/src/lib.rs\n",
            "+++ b/crates/core/src/lib.rs\n",
            "@@ -1,2 +1,3 @@\n",
            " pub mod model;\n",
            "-pub mod legacy;\n",
            "+pub mod harness;\n",
            "+pub mod store;\n",
            "diff --git \"a/docs/new file.md\" \"b/docs/new file.md\"\n",
            "new file mode 100644\n",
            "--- /dev/null\n",
            "+++ \"b/docs/new file.md\"\n",
            "@@ -0,0 +1,2 @@\n",
            "+# Title\n",
            "+Body\n",
            "diff --git a/old.txt b/old.txt\n",
            "deleted file mode 100644\n",
            "--- a/old.txt\n",
            "+++ /dev/null\n",
            "@@ -1,1 +0,0 @@\n",
            "-obsolete\n",
        );

        let files = UnifiedDiffFile::parse_multi_file_unified_diff(raw, true);
        assert_eq!(files.len(), 3);
        assert_eq!(files[0].path, "crates/core/src/lib.rs");
        assert_eq!((files[0].additions, files[0].deletions), (2, 1));
        assert!(files[0].confirmed);

        assert_eq!(files[1].path, "docs/new file.md");
        assert_eq!((files[1].additions, files[1].deletions), (2, 0));

        assert_eq!(files[2].path, "old.txt");
        assert_eq!((files[2].additions, files[2].deletions), (0, 1));

        // Fragment without any confirmed file path header must be discarded strictly.
        let unconfirmed_fragment = "@@ -1,1 +1,1 @@\n-old\n+new\n";
        assert!(UnifiedDiffFile::parse_multi_file_unified_diff(unconfirmed_fragment, true).is_empty());
    }

    #[test]
    fn collapsed_summary_collapses_multiline_command_to_single_line() {
        let multiline = "$allProcs = Get-CimInstance Win32_Process\r\n  $byId = @{}\nforeach ($p in $allProcs) {\t$p.Name }\n";
        let sanitized = sanitize_single_line_summary(multiline);
        assert_eq!(
            sanitized,
            "$allProcs = Get-CimInstance Win32_Process $byId = @{} foreach ($p in $allProcs) { $p.Name }"
        );
        assert!(!sanitized.contains('\n') && !sanitized.contains('\r') && !sanitized.contains('\t'));

        let record = ToolCallRecord {
            id: "tool-multiline".into(),
            category: ToolCategory::Exec,
            tool_name: "run_command".into(),
            summary: multiline.into(),
            status: ToolStatus::Succeeded,
            line_count: Some(4),
            duration_ms: None,
            payload: ToolPayload::Command {
                command: multiline.into(),
                output: "ok".into(),
                exit_code: Some(0),
                cwd: None,
            },
            expanded: false,
        };
        assert_eq!(record.collapsed_summary(), sanitized);
        // Full multi-line script remains untouched in the expanded payload.
        if let ToolPayload::Command { command, .. } = &record.payload {
            assert!(command.contains('\n'));
        } else {
            panic!("expected Command payload");
        }
    }
}
