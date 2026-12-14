//! Pure, GPUI-free domain models for M0-10 (floating composer dock):
//! - Selectable model options and reasoning/thinking levels
//! - Truthful bottom status strip metrics (`elapsed_secs`, context tokens; `None` when absent)
//! - Deterministic Chinese IME-safe `Enter` key dispatch decision function
//! - Turn abort (`stop_active_turn`) outcome metadata

use serde::{Deserialize, Serialize};

use super::HarnessKind;

/// Selectable LLM model option presented in the floating composer dock.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelOption {
    pub id: String,
    pub label: String,
    pub harness: HarnessKind,
    pub context_window_tokens: Option<u64>,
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
            },
            Self {
                id: "gpt-5.2-codex".into(),
                label: "GPT-5.2 Codex".into(),
                harness: HarnessKind::Codex,
                context_window_tokens: Some(200_000),
            },
            Self {
                id: "o4-mini".into(),
                label: "o4-mini".into(),
                harness: HarnessKind::Codex,
                context_window_tokens: Some(128_000),
            },
            Self {
                id: "claude-sonnet-4".into(),
                label: "Claude Sonnet 4".into(),
                harness: HarnessKind::Pi,
                context_window_tokens: Some(200_000),
            },
            Self {
                id: "gemini-2.5-pro".into(),
                label: "Gemini 2.5 Pro".into(),
                harness: HarnessKind::Agy,
                context_window_tokens: Some(1_000_000),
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
    Max,
}

impl ThinkingLevel {
    pub const ALL: &'static [Self] = &[
        Self::Off,
        Self::Low,
        Self::Medium,
        Self::High,
        Self::Max,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Off => "关闭",
            Self::Low => "低",
            Self::Medium => "中",
            Self::High => "高",
            Self::Max => "极高",
        }
    }

    pub const fn code(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Max => "max",
        }
    }

    pub fn from_code(code: &str) -> Option<Self> {
        match code.trim().to_ascii_lowercase().as_str() {
            "off" => Some(Self::Off),
            "low" => Some(Self::Low),
            "medium" => Some(Self::Medium),
            "high" => Some(Self::High),
            "max" => Some(Self::Max),
            _ => None,
        }
    }

    pub const fn next(self) -> Self {
        match self {
            Self::Off => Self::Low,
            Self::Low => Self::Medium,
            Self::Medium => Self::High,
            Self::High => Self::Max,
            Self::Max => Self::Off,
        }
    }
}

/// Truthful turn metrics displayed on the Oryn-style `11 DIP` composer bottom status row.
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
    fn thinking_level_cycles_through_all_five_levels_and_returns_to_start() {
        let mut level = ThinkingLevel::Off;
        let mut seen = Vec::new();
        for _ in 0..ThinkingLevel::ALL.len() {
            seen.push(level);
            level = level.next();
        }
        assert_eq!(seen.as_slice(), ThinkingLevel::ALL);
        assert_eq!(level, ThinkingLevel::Off);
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
