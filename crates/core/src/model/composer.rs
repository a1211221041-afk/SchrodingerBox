//! Pure, GPUI-free domain models for M0-10 (floating composer dock):
//! - Selectable model options and reasoning/thinking levels
//! - Truthful bottom status strip metrics (`elapsed_secs`, context tokens; `None` when absent)
//! - Deterministic Chinese IME-safe `Enter` key dispatch decision function
//! - Turn abort (`stop_active_turn`) outcome metadata

use serde::{Deserialize, Serialize};

use super::HarnessKind;
use super::annotations::DraftAnnotation;
use super::attachments::{FilePathAttachment, ImageAttachment};

/// Selectable LLM model option presented in the floating composer dock.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelOption {
    pub id: String,
    pub label: String,
    pub harness: HarnessKind,
    pub context_window_tokens: Option<u64>,
    /// Explicitly reported vision/image input capability (`Some(false)` = known text-only model;
    /// `None` = catalog did not advertise modality capabilities).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_image: Option<bool>,
    /// Model-specific supported thinking levels advertised by the Harness catalog (e.g. Codex
    /// `model/list` `supportedReasoningEfforts`). Empty means fall back to harness-level levels.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub supported_thinking_levels: Vec<ThinkingLevel>,
}

impl ModelOption {
    /// Built-in M0 catalog covering Codex, Pi, and agy local workbench targets.
    pub fn default_catalog() -> Vec<Self> {
        vec![
            Self {
                id: "gpt-5.3-codex".into(),
                label: "GPT-5.3 Codex".into(),
                harness: HarnessKind::Codex,
                context_window_tokens: Some(200_000),
                supports_image: Some(true),
                supported_thinking_levels: Vec::new(),
            },
            Self {
                id: "gpt-5.2-codex".into(),
                label: "GPT-5.2 Codex".into(),
                harness: HarnessKind::Codex,
                context_window_tokens: Some(200_000),
                supports_image: Some(true),
                supported_thinking_levels: Vec::new(),
            },
            Self {
                id: "o4-mini".into(),
                label: "o4-mini".into(),
                harness: HarnessKind::Codex,
                context_window_tokens: Some(128_000),
                supports_image: Some(true),
                supported_thinking_levels: Vec::new(),
            },
            Self {
                id: "claude-sonnet-4".into(),
                label: "Claude Sonnet 4".into(),
                harness: HarnessKind::Pi,
                context_window_tokens: Some(200_000),
                supports_image: Some(true),
                supported_thinking_levels: Vec::new(),
            },
            Self {
                id: "gemini-2.5-pro".into(),
                label: "Gemini 2.5 Pro".into(),
                harness: HarnessKind::Agy,
                context_window_tokens: Some(1_000_000),
                supports_image: Some(true),
                supported_thinking_levels: Vec::new(),
            },
        ]
    }
}

/// Configurable reasoning / thinking effort level in the floating composer dock.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum ThinkingLevel {
    Off,
    Low,
    Medium,
    #[default]
    High,
    XHigh,
    Max,
    Ultra,
}

impl ThinkingLevel {
    pub const ALL: &'static [Self] = &[
        Self::Off,
        Self::Low,
        Self::Medium,
        Self::High,
        Self::XHigh,
        Self::Max,
        Self::Ultra,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Off => "关闭",
            Self::Low => "低",
            Self::Medium => "中",
            Self::High => "高",
            Self::XHigh => "极高",
            Self::Max => "最大",
            Self::Ultra => "Ultra",
        }
    }

    pub const fn code(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::XHigh => "xhigh",
            Self::Max => "max",
            Self::Ultra => "ultra",
        }
    }

    pub const fn as_str(self) -> &'static str {
        self.code()
    }

    pub fn from_code(code: &str) -> Option<Self> {
        match code.trim().to_ascii_lowercase().as_str() {
            "off" => Some(Self::Off),
            "low" => Some(Self::Low),
            "medium" => Some(Self::Medium),
            "high" => Some(Self::High),
            "xhigh" | "extra_high" | "extra-high" => Some(Self::XHigh),
            "max" => Some(Self::Max),
            "ultra" => Some(Self::Ultra),
            _ => None,
        }
    }

    pub const fn next(self) -> Self {
        match self {
            Self::Off => Self::Low,
            Self::Low => Self::Medium,
            Self::Medium => Self::High,
            Self::High => Self::XHigh,
            Self::XHigh => Self::Max,
            Self::Max => Self::Ultra,
            Self::Ultra => Self::Off,
        }
    }
}

impl std::str::FromStr for ThinkingLevel {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::from_code(s).ok_or_else(|| {
            format!(
                "unsupported thinking level '{}' (expected off, low, medium, high, xhigh, max, or ultra)",
                s.trim()
            )
        })
    }
}

/// Truthful turn metrics displayed on the `11 DIP` composer bottom status row.
///
/// Any unmeasured or unreported field MUST remain `None` rather than fabricating zero/mock values.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct TurnMetrics {
    pub elapsed_secs: Option<u64>,
    pub context_used_tokens: Option<u64>,
    pub context_window_tokens: Option<u64>,
}

impl TurnMetrics {
    pub const fn empty() -> Self {
        Self {
            elapsed_secs: None,
            context_used_tokens: None,
            context_window_tokens: None,
        }
    }

    /// Formats elapsed turn runtime (`42s` or `1m 18s`), returning `None` if unmeasured.
    pub fn format_elapsed(&self) -> Option<String> {
        let secs = self.elapsed_secs?;
        if secs < 60 {
            Some(format!("{secs}s"))
        } else {
            let mins = secs / 60;
            let rem = secs % 60;
            Some(format!("{mins}m {rem:02}s"))
        }
    }

    /// Computes integer context utilization percentage when both used & window tokens are known.
    pub fn context_utilization_pct(&self) -> Option<u8> {
        let used = self.context_used_tokens?;
        let window = self.context_window_tokens?;
        if window == 0 {
            return None;
        }
        let pct = ((used.saturating_mul(100)) + (window / 2)) / window;
        Some(pct.min(100) as u8)
    }

    /// Formats real context usage (`上下文 38.4k / 200k (19%)`), returning `None` if unreported.
    pub fn format_context_usage(&self) -> Option<String> {
        let used = self.context_used_tokens?;
        match (self.context_window_tokens, self.context_utilization_pct()) {
            (Some(window), Some(pct)) if window > 0 => Some(format!(
                "上下文 {} / {} ({pct}%)",
                format_compact_tokens(used),
                format_compact_tokens(window),
            )),
            _ => Some(format!("上下文 {}", format_compact_tokens(used))),
        }
    }
}

/// Formats token counts compactly (`840`, `38.4k`, `200k`, `1.0M`).
pub fn format_compact_tokens(tokens: u64) -> String {
    if tokens >= 1_000_000 {
        format!("{:.1}M", (tokens as f64) / 1_000_000.0)
    } else if tokens >= 100_000 {
        format!("{}k", (tokens + 500) / 1_000)
    } else if tokens >= 1_000 {
        format!("{:.1}k", (tokens as f64) / 1_000.0)
    } else {
        tokens.to_string()
    }
}

/// Deterministic keyboard dispatch action when `Enter` is pressed inside the composer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ComposerEnterAction {
    /// IME composition (`marked_range` / `is_composing`) is active: NEVER submit; defer to IME.
    DeferToIme,
    /// `Shift+Enter` outside IME composition inserts a newline inside the multiline composer.
    InsertNewline,
    /// Plain `Enter` outside IME composition with non-empty trimmed text submits the message.
    Submit,
    /// Plain `Enter` outside IME composition with empty/whitespace-only text does nothing.
    IgnoreEmpty,
}

/// Pure decision function protecting Chinese IME composition (Microsoft Pinyin, etc.) from
/// premature submission when confirming candidate characters with `Enter`.
///
/// Precedence invariants:
/// 1. `is_composing == true` ALWAYS yields [`ComposerEnterAction::DeferToIme`], regardless of
///    `shift_held` or text content.
/// 2. `shift_held == true` (when not composing) ALWAYS yields [`ComposerEnterAction::InsertNewline`].
/// 3. Otherwise submits iff `has_non_empty_text` is `true`.
pub const fn decide_composer_enter_action(
    is_composing: bool,
    shift_held: bool,
    has_non_empty_text: bool,
) -> ComposerEnterAction {
    if is_composing {
        ComposerEnterAction::DeferToIme
    } else if shift_held {
        ComposerEnterAction::InsertNewline
    } else if has_non_empty_text {
        ComposerEnterAction::Submit
    } else {
        ComposerEnterAction::IgnoreEmpty
    }
}

/// Origin of a prompt submission separating interactive user composer actions from
/// background delegation and persistent watch wakeups (`M4-06`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SubmitOrigin {
    /// Interactive submission initiated by the human operator from the composer dock.
    User {
        /// Draft key (`""` for empty-state composer or the target `thread_id`).
        draft_key: String,
        /// Monotonic draft version captured at submit time for optimistic lock cleanup.
        draft_version: u64,
    },
    /// Background prompt/child-thread creation initiated by a delegation tool call.
    Delegation {
        request_id: String,
        parent_thread_id: String,
    },
    /// Background wake notification emitted when watched child thread(s) reach terminal state.
    WatchWake { watch_ids: Vec<String> },
}

impl SubmitOrigin {
    /// Constructs a `User` submission origin for `thread_id` (`None` -> empty-state key `""`).
    pub fn user(thread_id: Option<&str>, draft_version: u64) -> Self {
        Self::User {
            draft_key: thread_id.unwrap_or("").to_string(),
            draft_version,
        }
    }

    pub const fn is_user(&self) -> bool {
        matches!(self, Self::User { .. })
    }

    pub fn user_draft_key_and_version(&self) -> Option<(&str, u64)> {
        match self {
            Self::User {
                draft_key,
                draft_version,
            } => Some((draft_key.as_str(), *draft_version)),
            Self::Delegation { .. } | Self::WatchWake { .. } => None,
        }
    }

    pub fn delegation_lineage(&self) -> Option<(&str, &str)> {
        match self {
            Self::Delegation {
                request_id,
                parent_thread_id,
            } => Some((parent_thread_id.as_str(), request_id.as_str())),
            Self::User { .. } | Self::WatchWake { .. } => None,
        }
    }
}

impl Default for SubmitOrigin {
    fn default() -> Self {
        Self::User {
            draft_key: String::new(),
            draft_version: 0,
        }
    }
}

/// Reference to another thread (or pinned message `item_seq`) attached to the composer dock via
/// drag-and-drop, context menu, or `@` quick mention (`M4-06`/`M4-07`/`M4-08`/`V3-15`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadReference {
    pub uri: String,
    pub thread_id: String,
    #[serde(default)]
    pub host_id: Option<String>,
    pub title: String,
    pub harness: HarnessKind,
    /// Optional pinned SQLite `item_seq` aligned with `V3-05` targeted `thread_read(at_seq=...)`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pinned_item_seq: Option<i64>,
}

impl ThreadReference {
    /// Canonical local thread URI (`workbench://local/threads/<thread_id>`).
    pub fn local_uri(thread_id: &str) -> String {
        format!("workbench://local/threads/{thread_id}")
    }

    /// Canonical short thread URI used in lightweight prompt references and `thread read`
    /// (`thread://<thread_id>` for local threads, `thread://<host_id>/<thread_id>` for remote).
    pub fn canonical_uri(&self) -> String {
        let tid = self.thread_id.trim();
        if let Some(host) = self
            .host_id
            .as_deref()
            .map(str::trim)
            .filter(|h| !h.is_empty() && !h.eq_ignore_ascii_case("local"))
        {
            format!("thread://{host}/{tid}")
        } else {
            format!("thread://{tid}")
        }
    }

    /// Returns `true` when this reference targets a non-local remote host.
    pub fn is_remote(&self) -> bool {
        self.host_id
            .as_deref()
            .map(str::trim)
            .is_some_and(|h| !h.is_empty() && !h.eq_ignore_ascii_case("local"))
    }

    /// Creates a local thread reference for `(thread_id, title, harness)`.
    pub fn local(
        thread_id: impl Into<String>,
        title: impl Into<String>,
        harness: HarnessKind,
    ) -> Self {
        let thread_id = thread_id.into();
        let uri = Self::local_uri(&thread_id);
        Self {
            uri,
            thread_id,
            host_id: None,
            title: title.into(),
            harness,
            pinned_item_seq: None,
        }
    }

    /// Creates a local pinned-message reference anchored to `item_seq` (`V3-15`).
    pub fn local_pinned(
        thread_id: impl Into<String>,
        title: impl Into<String>,
        harness: HarnessKind,
        item_seq: i64,
    ) -> Self {
        let thread_id = thread_id.into();
        let uri = format!("{}#seq={item_seq}", Self::local_uri(&thread_id));
        Self {
            uri,
            thread_id,
            host_id: None,
            title: title.into(),
            harness,
            pinned_item_seq: Some(item_seq),
        }
    }

    /// Creates a remote-host thread reference (`thread://<host_id>/<thread_id>`).
    pub fn remote(
        host_id: impl Into<String>,
        thread_id: impl Into<String>,
        title: impl Into<String>,
        harness: HarnessKind,
    ) -> Self {
        let host_id = host_id.into();
        let thread_id = thread_id.into();
        let uri = format!("thread://{}/{}", host_id.trim(), thread_id.trim());
        Self {
            uri,
            thread_id,
            host_id: Some(host_id),
            title: title.into(),
            harness,
            pinned_item_seq: None,
        }
    }

    /// Creates a remote-host pinned-message reference anchored to `item_seq` (`V3-15`).
    pub fn remote_pinned(
        host_id: impl Into<String>,
        thread_id: impl Into<String>,
        title: impl Into<String>,
        harness: HarnessKind,
        item_seq: i64,
    ) -> Self {
        let host_id = host_id.into();
        let thread_id = thread_id.into();
        let uri = format!(
            "thread://{}/{}#seq={item_seq}",
            host_id.trim(),
            thread_id.trim()
        );
        Self {
            uri,
            thread_id,
            host_id: Some(host_id),
            title: title.into(),
            harness,
            pinned_item_seq: Some(item_seq),
        }
    }

    /// Compact `#<item_seq>` badge text when this chip pins a specific message.
    pub fn pinned_badge_label(&self) -> Option<String> {
        self.pinned_item_seq.map(|seq| format!("#{seq}"))
    }

    /// Returns `true` when `other` refers to the same logical thread (and same pinned `item_seq`,
    /// if any) for chip deduplication.
    pub fn matches_same_thread(&self, other: &Self) -> bool {
        self.uri == other.uri
            || (self.thread_id == other.thread_id
                && self.host_id == other.host_id
                && self.pinned_item_seq == other.pinned_item_seq)
    }
}

/// Default UTF-8 byte budget for manually inserted offline/fallback thread reference excerpts.
pub const DEFAULT_MANUAL_EXCERPT_MAX_BYTES: usize = 4 * 1024;
/// Hard upper bound for manually inserted thread reference excerpts (`16 KiB`).
pub const MAX_MANUAL_EXCERPT_BYTES: usize = 16 * 1024;

/// Bounded excerpt returned by `CoreWorker` for manual insertion into the composer draft (`M4-09`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadReferenceExcerpt {
    pub target_draft_key: String,
    pub thread_id: String,
    pub uri: String,
    pub title: String,
    pub harness: HarnessKind,
    pub excerpt: String,
    pub item_seq: Option<i64>,
    pub byte_len: usize,
    pub truncated: bool,
    pub available: bool,
    pub unavailable_reason: Option<String>,
}

/// Formats a bounded excerpt as a clean quote block for manual insertion into a composer draft.
pub fn format_manual_thread_excerpt_block(
    title: &str,
    canonical_uri: &str,
    excerpt: &str,
    truncated: bool,
) -> String {
    let short_title = sanitize_reference_short_label(title);
    let suffix = if truncated { "（已按字节上限截断）" } else { "" };
    let quoted_body = excerpt
        .lines()
        .map(|line| {
            if line.is_empty() {
                ">".to_string()
            } else {
                format!("> {line}")
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    format!("> 引用会话 [{short_title}] ({canonical_uri}){suffix}\n{quoted_body}")
}

/// Appends a formatted excerpt block to existing composer draft text with clean paragraph spacing.
pub fn append_excerpt_to_draft_text(existing: &str, excerpt_block: &str) -> String {
    let trimmed_block = excerpt_block.trim();
    if trimmed_block.is_empty() {
        return existing.to_string();
    }
    if existing.trim().is_empty() {
        format!("{trimmed_block}\n\n")
    } else if existing.ends_with("\n\n") {
        format!("{existing}{trimmed_block}\n")
    } else if existing.ends_with('\n') {
        format!("{existing}\n{trimmed_block}\n")
    } else {
        format!("{existing}\n\n{trimmed_block}\n")
    }
}

/// Single-line truncated short label (`<= 24` Unicode scalar values) shared by prompt references
/// and manual excerpt quote headers.
pub fn sanitize_reference_short_label(title: &str) -> String {
    let collapsed = title
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if collapsed.is_empty() {
        return "未命名会话".to_string();
    }
    const MAX_CHARS: usize = 24;
    let mut chars = collapsed.chars();
    let short: String = chars.by_ref().take(MAX_CHARS).collect();
    if chars.next().is_some() {
        format!("{short}…")
    } else {
        short
    }
}

/// Unified versioned draft payload binding composer text and attached thread reference chips
/// under a single monotonically increasing `version` (`M4-06`).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct DraftPayload {
    pub draft_key: String,
    pub text: String,
    #[serde(default)]
    pub references: Vec<ThreadReference>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub annotations: Vec<DraftAnnotation>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<ImageAttachment>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<FilePathAttachment>,
    #[serde(default)]
    pub version: u64,
}

impl DraftPayload {
    pub fn draft_key_for(thread_id: Option<&str>) -> String {
        thread_id.unwrap_or("").to_string()
    }

    pub fn empty_for(thread_id: Option<&str>, version: u64) -> Self {
        Self {
            draft_key: Self::draft_key_for(thread_id),
            text: String::new(),
            references: Vec::new(),
            annotations: Vec::new(),
            images: Vec::new(),
            files: Vec::new(),
            version,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
            && self.references.is_empty()
            && self.annotations.is_empty()
            && self.images.is_empty()
            && self.files.is_empty()
    }

    pub fn thread_id(&self) -> Option<&str> {
        if self.draft_key.is_empty() {
            None
        } else {
            Some(self.draft_key.as_str())
        }
    }
}

/// Outcome returned by [`super::WorkbenchStore::apply_prompt_submitted`] so the GPUI shell can
/// decide whether to reset/append transcript rows or clear the composer without stealing focus.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PromptSubmittedOutcome {
    pub appended_index: Option<usize>,
    pub switched_active_thread: bool,
    pub cleared_matching_draft: bool,
}

/// Result returned when stopping an active running turn cleanly writes an audit trail.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StopTurnOutcome {
    pub thread_id: String,
    pub notice_index: usize,
    pub notice_id: String,
    pub stopped_streaming_items: usize,
    pub interrupted_tool_indices: Vec<usize>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn composer_enter_decision_matrix_strictly_protects_ime_composition() {
        // Every combination while IME composition is active MUST defer to IME and NEVER submit.
        for shift_held in [false, true] {
            for has_text in [false, true] {
                assert_eq!(
                    decide_composer_enter_action(true, shift_held, has_text),
                    ComposerEnterAction::DeferToIme,
                    "composing Enter must defer to IME (shift={shift_held}, has_text={has_text})"
                );
            }
        }

        // Non-composing Shift+Enter inserts a newline regardless of text presence.
        assert_eq!(
            decide_composer_enter_action(false, true, false),
            ComposerEnterAction::InsertNewline
        );
        assert_eq!(
            decide_composer_enter_action(false, true, true),
            ComposerEnterAction::InsertNewline
        );

        // Non-composing plain Enter submits iff trimmed text is non-empty.
        assert_eq!(
            decide_composer_enter_action(false, false, true),
            ComposerEnterAction::Submit
        );
        assert_eq!(
            decide_composer_enter_action(false, false, false),
            ComposerEnterAction::IgnoreEmpty
        );
    }

    #[test]
    fn thinking_level_cycles_through_all_seven_levels_and_returns_to_start() {
        let mut level = ThinkingLevel::Off;
        let mut seen = Vec::new();
        for _ in 0..ThinkingLevel::ALL.len() {
            seen.push(level);
            level = level.next();
        }
        assert_eq!(seen.as_slice(), ThinkingLevel::ALL);
        assert_eq!(ThinkingLevel::ALL.len(), 7);
        assert_eq!(level, ThinkingLevel::Off);
    }

    #[test]
    fn wo_058_thinking_level_parses_xhigh_max_ultra_and_preserves_legacy_codes() {
        assert_eq!(ThinkingLevel::from_code("off"), Some(ThinkingLevel::Off));
        assert_eq!(ThinkingLevel::from_code("low"), Some(ThinkingLevel::Low));
        assert_eq!(
            ThinkingLevel::from_code("medium"),
            Some(ThinkingLevel::Medium)
        );
        assert_eq!(ThinkingLevel::from_code("high"), Some(ThinkingLevel::High));
        assert_eq!(
            ThinkingLevel::from_code("xhigh"),
            Some(ThinkingLevel::XHigh)
        );
        assert_eq!(
            ThinkingLevel::from_code("extra_high"),
            Some(ThinkingLevel::XHigh)
        );
        assert_eq!(
            ThinkingLevel::from_code("extra-high"),
            Some(ThinkingLevel::XHigh)
        );
        assert_eq!(
            ThinkingLevel::from_code(" EXTRA-HIGH "),
            Some(ThinkingLevel::XHigh)
        );
        assert_eq!(ThinkingLevel::from_code("max"), Some(ThinkingLevel::Max));
        assert_eq!(
            ThinkingLevel::from_code("ultra"),
            Some(ThinkingLevel::Ultra)
        );
        assert_eq!(
            "ULTRA".parse::<ThinkingLevel>().ok(),
            Some(ThinkingLevel::Ultra)
        );
        assert_eq!(
            "extra_high".parse::<ThinkingLevel>().ok(),
            Some(ThinkingLevel::XHigh)
        );
        assert!("turbo".parse::<ThinkingLevel>().is_err());

        assert_eq!(ThinkingLevel::XHigh.as_str(), "xhigh");
        assert_eq!(ThinkingLevel::Max.as_str(), "max");
        assert_eq!(ThinkingLevel::Ultra.as_str(), "ultra");
        assert_ne!(ThinkingLevel::XHigh.label(), ThinkingLevel::Max.label());
        assert_ne!(ThinkingLevel::Max.label(), ThinkingLevel::Ultra.label());

        for &lvl in ThinkingLevel::ALL {
            let json = serde_json::to_string(&lvl).expect("serialize ThinkingLevel");
            let decoded: ThinkingLevel =
                serde_json::from_str(&json).expect("deserialize ThinkingLevel");
            assert_eq!(decoded, lvl);
            assert_eq!(ThinkingLevel::from_code(lvl.code()), Some(lvl));
        }
    }

    #[test]
    fn turn_metrics_formats_real_values_and_returns_none_when_absent() {
        let empty = TurnMetrics::empty();
        assert_eq!(empty.format_elapsed(), None);
        assert_eq!(empty.format_context_usage(), None);
        assert_eq!(empty.context_utilization_pct(), None);

        let active = TurnMetrics {
            elapsed_secs: Some(78),
            context_used_tokens: Some(38_400),
            context_window_tokens: Some(200_000),
        };
        assert_eq!(active.format_elapsed().as_deref(), Some("1m 18s"));
        assert_eq!(active.context_utilization_pct(), Some(19));
        assert_eq!(
            active.format_context_usage().as_deref(),
            Some("上下文 38.4k / 200k (19%)")
        );

        let partial = TurnMetrics {
            elapsed_secs: Some(9),
            context_used_tokens: Some(640),
            context_window_tokens: None,
        };
        assert_eq!(partial.format_elapsed().as_deref(), Some("9s"));
        assert_eq!(partial.format_context_usage().as_deref(), Some("上下文 640"));
    }
}
