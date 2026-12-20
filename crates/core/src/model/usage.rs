//! Session usage metrics, agy quota snapshots, and cost breakdown domain models (GPUI-free).
//!
//! Aligned with CodexHost's antigravity quota projection (`dist/quota.js`), session usage metering
//! (`usage-metering.js`), and truthful display rules: any unmeasured field stays `None` and is
//! never fabricated.

use serde::{Deserialize, Serialize};

/// Billing/pricing provenance for [`SessionUsageSnapshot::estimated_cost_micros`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CostSource {
    /// Estimated from public per-million-token model prices (`models-dev.json` or built-in fallback).
    PublicPrice,
    /// Reported natively by the underlying Harness.
    Native,
}

impl CostSource {
    pub const fn label(self) -> &'static str {
        match self {
            Self::PublicPrice => "公开定价估算",
            Self::Native => "引擎原生计费",
        }
    }
}

/// Quota reset window cadence reported by `agy --print=/usage`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QuotaPeriodKind {
    FiveHour,
    Weekly,
    Unknown,
}

impl QuotaPeriodKind {
    pub fn from_window(window: &str) -> Self {
        match window.trim().to_ascii_lowercase().as_str() {
            "5h" | "five_hour" | "5hour" => Self::FiveHour,
            "weekly" | "7d" | "week" => Self::Weekly,
            _ => Self::Unknown,
        }
    }

    pub const fn rank(self) -> u8 {
        match self {
            Self::FiveHour => 0,
            Self::Weekly => 1,
            Self::Unknown => 2,
        }
    }

    pub const fn short_label(self) -> &'static str {
        match self {
            Self::FiveHour => "5h",
            Self::Weekly => "周",
            Self::Unknown => "窗口",
        }
    }

    pub const fn display_label(self) -> &'static str {
        match self {
            Self::FiveHour => "5 小时窗口",
            Self::Weekly => "周窗口",
            Self::Unknown => "配额窗口",
        }
    }
}

/// One quota window bucket inside a model group returned by `agy --print=/usage`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuotaBucket {
    pub id: String,
    pub group_name: Option<String>,
    pub group_order: u16,
    pub window: String,
    pub period: QuotaPeriodKind,
    /// Remaining fraction scaled to `0..=1000` (tenths of a percent, e.g. `949` = `94.9%`).
    pub remaining_permille: u16,
    /// Used percentage (`0..=100`) matching CodexHost `usedPercentFrom(remaining_fraction)`.
    pub used_percent: u8,
    /// Remaining percentage (`0..=100`, equal to `100 - used_percent`).
    pub remaining_percent: u8,
    /// ISO-8601 UTC reset timestamp when provided by `agy`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reset_time: Option<String>,
    /// Human-readable reset/limit description when provided by `agy`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

impl QuotaBucket {
    /// Computes CodexHost-compatible `(remaining_permille, used_percent, remaining_percent)` from
    /// a raw `remaining_fraction` in `[0.0, 1.0]`.
    pub fn percentages_from_remaining_fraction(remaining_fraction: f64) -> Option<(u16, u8, u8)> {
        if !remaining_fraction.is_finite() {
            return None;
        }
        let clamped = remaining_fraction.clamp(0.0, 1.0);
        let remaining_permille = (clamped * 1000.0).round().clamp(0.0, 1000.0) as u16;
        let used_percent = if clamped <= 0.0 {
            100
        } else if clamped >= 1.0 {
            0
        } else {
            (((1.0 - clamped) * 100.0).round() as u8).min(99)
        };
        let remaining_percent = 100u8.saturating_sub(used_percent);
        Some((remaining_permille, used_percent, remaining_percent))
    }

    /// Localized display name for the model group (`Gemini 模型`, `Claude 与 GPT 模型`, etc.).
    pub fn localized_group_name(&self) -> Option<String> {
        let raw = self.group_name.as_deref()?.trim();
        if raw.is_empty() {
            return None;
        }
        match raw.to_ascii_lowercase().as_str() {
            "gemini models" => Some("Gemini 模型".to_string()),
            "claude and gpt models" => Some("Claude 与 GPT 模型".to_string()),
            _ => Some(raw.to_string()),
        }
    }

    pub fn window_display_label(&self) -> String {
        match self.period {
            QuotaPeriodKind::FiveHour | QuotaPeriodKind::Weekly => {
                self.period.display_label().to_string()
            }
            QuotaPeriodKind::Unknown => {
                let w = self.window.trim();
                if !w.is_empty() {
                    format!("{w} 窗口")
                } else if !self.id.trim().is_empty() {
                    self.id.clone()
                } else {
                    "配额窗口".to_string()
                }
            }
        }
    }
}

/// Cached account quota snapshot queried from `agy --print=/usage --output-format stream-json`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct AgyQuotaSnapshot {
    pub buckets: Vec<QuotaBucket>,
    pub fetched_at_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub source: String,
}

impl AgyQuotaSnapshot {
    /// Extracts the leading alphabetic model family token (`gemini`, `claude`, `gpt`, etc.).
    fn model_family_prefix(model_id: &str) -> Option<String> {
        let trimmed = model_id.trim();
        let after_slash = trimmed
            .rsplit_once('/')
            .map_or(trimmed, |(_, rest)| rest)
            .trim();
        let family: String = after_slash
            .chars()
            .take_while(|c| c.is_ascii_alphabetic())
            .map(|c| c.to_ascii_lowercase())
            .collect();
        (!family.is_empty()).then_some(family)
    }

    fn group_order_for_model(&self, model_id: &str) -> Option<u16> {
        let family = Self::model_family_prefix(model_id)?;
        self.buckets.iter().find_map(|bucket| {
            let group = bucket.group_name.as_deref()?;
            let matched = group
                .to_ascii_lowercase()
                .split(|c: char| !c.is_ascii_alphanumeric())
                .any(|word| word == family);
            matched.then_some(bucket.group_order)
        })
    }

    fn pick_leading<'a>(buckets: &[&'a QuotaBucket]) -> Option<&'a QuotaBucket> {
        buckets
            .iter()
            .copied()
            .min_by(|left, right| {
                let left_5h = left.period == QuotaPeriodKind::FiveHour;
                let right_5h = right.period == QuotaPeriodKind::FiveHour;
                right_5h
                    .cmp(&left_5h)
                    .then_with(|| right.used_percent.cmp(&left.used_percent))
            })
    }

    /// Selects the primary quota bucket for `model_id` (matching CodexHost `projectAntigravityQuota`):
    /// matches the model's family group first, prefers the 5-hour window over weekly, then highest usage.
    pub fn leading_bucket_for_model(&self, model_id: Option<&str>) -> Option<&QuotaBucket> {
        if self.buckets.is_empty() {
            return None;
        }
        let matching_group = model_id.and_then(|m| self.group_order_for_model(m));
        if let Some(group_order) = matching_group {
            let filtered: Vec<&QuotaBucket> = self
                .buckets
                .iter()
                .filter(|b| b.group_order == group_order)
                .collect();
            if let Some(best) = Self::pick_leading(&filtered) {
                return Some(best);
            }
        }
        let all: Vec<&QuotaBucket> = self.buckets.iter().collect();
        Self::pick_leading(&all)
    }

    /// Returns all buckets ordered with the leading bucket first, then same-group buckets,
    /// then remaining groups ordered by `group_order` and `period.rank()`.
    pub fn ordered_buckets_for_model(&self, model_id: Option<&str>) -> Vec<&QuotaBucket> {
        let Some(leading) = self.leading_bucket_for_model(model_id) else {
            return Vec::new();
        };
        let mut rest: Vec<&QuotaBucket> = self
            .buckets
            .iter()
            .filter(|b| !std::ptr::eq(*b, leading))
            .collect();
        rest.sort_by(|left, right| {
            let left_same = left.group_order == leading.group_order;
            let right_same = right.group_order == leading.group_order;
            right_same
                .cmp(&left_same)
                .then_with(|| left.group_order.cmp(&right.group_order))
                .then_with(|| left.period.rank().cmp(&right.period.rank()))
        });
        let mut out = Vec::with_capacity(self.buckets.len());
        out.push(leading);
        out.extend(rest);
        out
    }
}

/// Truthful per-session usage, performance, cache, and cost telemetry snapshot.
///
/// Fixed-point integer units (`permille`, `tok/s * 10`, `micro-USD`) keep `Eq` deterministic
/// across `CoreEvent`, SQLite JSON persistence, and UI snapshots. Any unmeasured field is `None`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct SessionUsageSnapshot {
    // --- Context window ---
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_used_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window_tokens: Option<u64>,
    /// Context utilization scaled to `0..=1000` (`192` = `19.2%`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_usage_permille: Option<u16>,

    // --- Cumulative session token totals ---
    /// Total input tokens across recorded requests (`uncached + cached_read + cached_write`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uncached_input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cached_read_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cached_write_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_output_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_tokens: Option<u64>,

    // --- Cache hit rates (`0..=1000` permille) ---
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_cache_hit_permille: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_cache_hit_permille: Option<u16>,

    // --- Performance metrics ---
    /// Host-observed time to first visible output token/thought for the latest turn (ms).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttft_ms: Option<u64>,
    /// Native per-request TTFT decoded from agy's local conversation DB when available (ms).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_request_ttft_ms: Option<u64>,
    /// Latest turn output generation speed in tenths of tok/s (`642` = `64.2 tok/s`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_tokens_per_sec_x10: Option<u32>,
    /// Session-wide average output generation speed in tenths of tok/s.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_output_tokens_per_sec_x10: Option<u32>,
    /// Total duration of the latest turn (ms).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_duration_ms: Option<u64>,

    // --- Token cost estimation (micro-USD: 1_000_000 = $1.00) ---
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub estimated_cost_micros: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_cost_micros: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read_cost_micros: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_cost_micros: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_cost_micros: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_source: Option<CostSource>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pricing_table_source: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unpriced_models: Vec<String>,

    // --- Metadata & provenance ---
    #[serde(default)]
    pub request_count: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_model_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data_source: Option<String>,
}

impl SessionUsageSnapshot {
    pub fn empty() -> Self {
        Self::default()
    }

    pub fn is_empty(&self) -> bool {
        self.context_used_tokens.is_none()
            && self.context_window_tokens.is_none()
            && self.input_tokens.is_none()
            && self.output_tokens.is_none()
            && self.total_tokens.is_none()
            && self.cached_read_tokens.is_none()
            && self.cached_write_tokens.is_none()
            && self.latest_cache_hit_permille.is_none()
            && self.session_cache_hit_permille.is_none()
            && self.ttft_ms.is_none()
            && self.latest_request_ttft_ms.is_none()
            && self.output_tokens_per_sec_x10.is_none()
            && self.session_output_tokens_per_sec_x10.is_none()
            && self.turn_duration_ms.is_none()
            && self.estimated_cost_micros.is_none()
    }

    /// Computes permille (`0..=1000`) from `numerator / denominator`, returning `None` if `denominator == 0`.
    pub fn ratio_permille(numerator: u64, denominator: u64) -> Option<u16> {
        if denominator == 0 {
            return None;
        }
        let ratio = (numerator as f64 / denominator as f64).clamp(0.0, 1.0);
        Some((ratio * 1000.0).round().clamp(0.0, 1000.0) as u16)
    }

    /// Computes tenths of tok/s from `(tokens, duration_ms)`, returning `None` if zero.
    pub fn speed_x10(tokens: u64, duration_ms: u64) -> Option<u32> {
        if tokens == 0 || duration_ms == 0 {
            return None;
        }
        let tps = (tokens as f64) / (duration_ms as f64 / 1000.0);
        if !tps.is_finite() || tps <= 0.0 {
            return None;
        }
        Some((tps * 10.0).round().clamp(1.0, u32::MAX as f64) as u32)
    }

    /// Refreshes `context_usage_permille` from `context_used_tokens` & `context_window_tokens`.
    pub fn recompute_context_permille(&mut self) {
        self.context_usage_permille = match (self.context_used_tokens, self.context_window_tokens) {
            (Some(used), Some(win)) if win > 0 => Self::ratio_permille(used, win),
            _ => None,
        };
    }

    /// Effective TTFT (ms): prefers native per-request TTFT when present, else host-observed turn TTFT.
    pub fn effective_ttft_ms(&self) -> Option<u64> {
        self.latest_request_ttft_ms.or(self.ttft_ms)
    }

    /// Effective output speed (`tok/s * 10`): prefers latest turn speed, else session average.
    pub fn effective_speed_x10(&self) -> Option<u32> {
        self.output_tokens_per_sec_x10
            .or(self.session_output_tokens_per_sec_x10)
    }

    /// Effective cache hit rate (`0..=1000`): prefers latest request hit rate, else session hit rate.
    pub fn effective_cache_hit_permille(&self) -> Option<u16> {
        self.latest_cache_hit_permille
            .or(self.session_cache_hit_permille)
    }
}

/// Formats a `0..=1000` permille value cleanly (`94.9%`, `100%`, `0%`).
pub fn format_permille_percent(permille: u16) -> String {
    let clamped = permille.min(1000);
    if clamped % 10 == 0 {
        format!("{}%", clamped / 10)
    } else {
        format!("{}.{}%", clamped / 10, clamped % 10)
    }
}

/// Formats latency in milliseconds (`420ms`, `1.4s`, `1m 12s`) using widened `u128` rounding
/// so extreme `u64::MAX` inputs never overflow.
pub fn format_duration_ms(ms: u64) -> String {
    if ms < 1_000 {
        format!("{ms}ms")
    } else if ms < 60_000 {
        let tenths = (u128::from(ms) + 50) / 100;
        if tenths % 10 == 0 {
            format!("{}s", tenths / 10)
        } else {
            format!("{}.{}s", tenths / 10, tenths % 10)
        }
    } else {
        let total_secs = (u128::from(ms) + 500) / 1_000;
        let mins = total_secs / 60;
        let rem = total_secs % 60;
        format!("{mins}m {rem:02}s")
    }
}

/// Formats speed from tenths of tok/s (`64.2 tok/s`, `128 tok/s`) using widened `u64` rounding
/// so `u32::MAX` inputs never overflow.
pub fn format_speed_x10(speed_x10: u32) -> String {
    if speed_x10 >= 1000 {
        let rounded = (u64::from(speed_x10) + 5) / 10;
        format!("{rounded} tok/s")
    } else if speed_x10 % 10 == 0 {
        format!("{} tok/s", speed_x10 / 10)
    } else {
        format!("{}.{} tok/s", speed_x10 / 10, speed_x10 % 10)
    }
}

/// Formats micro-USD (`1_000_000` = `$1.00`) matching CodexHost `$0.042` / `$1.25` style,
/// optionally prefixing `≥` when unpriced models exist.
pub fn format_cost_micros(micros: u64, has_unpriced_models: bool) -> String {
    let usd = micros as f64 / 1_000_000.0;
    let body = if usd >= 1.0 {
        format!("${usd:.2}")
    } else if usd >= 0.001 || micros == 0 {
        format!("${usd:.3}")
    } else {
        format!("${usd:.4}")
    };
    if has_unpriced_models {
        format!("≥{body}")
    } else {
        body
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quota_bucket_remaining_fraction_matches_codexhost_rounding() {
        assert_eq!(
            QuotaBucket::percentages_from_remaining_fraction(1.0),
            Some((1000, 0, 100))
        );
        assert_eq!(
            QuotaBucket::percentages_from_remaining_fraction(0.0),
            Some((0, 100, 0))
        );
        assert_eq!(
            QuotaBucket::percentages_from_remaining_fraction(0.99569994),
            Some((996, 0, 100))
        );
        assert_eq!(
            QuotaBucket::percentages_from_remaining_fraction(0.94900149),
            Some((949, 5, 95))
        );
        assert_eq!(
            QuotaBucket::percentages_from_remaining_fraction(0.001),
            Some((1, 99, 1))
        );
        assert_eq!(
            QuotaBucket::percentages_from_remaining_fraction(f64::NAN),
            None
        );
    }

    #[test]
    fn quota_projection_picks_matching_model_group_and_prefers_5h_window() {
        let snap = AgyQuotaSnapshot {
            fetched_at_ms: 1_700_000_000_000,
            description: None,
            source: "agy --print=/usage".into(),
            buckets: vec![
                QuotaBucket {
                    id: "gemini-weekly".into(),
                    group_name: Some("Gemini Models".into()),
                    group_order: 0,
                    window: "weekly".into(),
                    period: QuotaPeriodKind::Weekly,
                    remaining_permille: 949,
                    used_percent: 5,
                    remaining_percent: 95,
                    reset_time: Some("2026-12-26T02:44:20Z".into()),
                    description: None,
                },
                QuotaBucket {
                    id: "gemini-5h".into(),
                    group_name: Some("Gemini Models".into()),
                    group_order: 0,
                    window: "5h".into(),
                    period: QuotaPeriodKind::FiveHour,
                    remaining_permille: 996,
                    used_percent: 0,
                    remaining_percent: 100,
                    reset_time: Some("2026-12-20T04:41:26Z".into()),
                    description: None,
                },
                QuotaBucket {
                    id: "3p-weekly".into(),
                    group_name: Some("Claude and GPT models".into()),
                    group_order: 1,
                    window: "weekly".into(),
                    period: QuotaPeriodKind::Weekly,
                    remaining_permille: 881,
                    used_percent: 12,
                    remaining_percent: 88,
                    reset_time: Some("2026-12-26T13:19:26Z".into()),
                    description: None,
                },
                QuotaBucket {
                    id: "3p-5h".into(),
                    group_name: Some("Claude and GPT models".into()),
                    group_order: 1,
                    window: "5h".into(),
                    period: QuotaPeriodKind::FiveHour,
                    remaining_permille: 1000,
                    used_percent: 0,
                    remaining_percent: 100,
                    reset_time: None,
                    description: None,
                },
            ],
        };

        let gemini = snap
            .leading_bucket_for_model(Some("gemini-4-neon-high"))
            .expect("gemini bucket");
        assert_eq!(gemini.id, "gemini-5h");

        let claude = snap
            .leading_bucket_for_model(Some("claude-opus-5-5"))
            .expect("claude bucket");
        assert_eq!(claude.id, "3p-5h");

        let ordered = snap.ordered_buckets_for_model(Some("claude-opus-5-5"));
        let ids: Vec<&str> = ordered.iter().map(|b| b.id.as_str()).collect();
        assert_eq!(ids, vec!["3p-5h", "3p-weekly", "gemini-5h", "gemini-weekly"]);
    }

    #[test]
    fn formatting_helpers_match_expected_precision() {
        assert_eq!(format_permille_percent(949), "94.9%");
        assert_eq!(format_permille_percent(1000), "100%");
        assert_eq!(format_duration_ms(450), "450ms");
        assert_eq!(format_duration_ms(1_420), "1.4s");
        assert_eq!(format_duration_ms(75_000), "1m 15s");
        assert_eq!(format_speed_x10(642), "64.2 tok/s");
        assert_eq!(format_speed_x10(1284), "128 tok/s");
        assert_eq!(format_cost_micros(42_000, false), "$0.042");
        assert_eq!(format_cost_micros(42_000, true), "≥$0.042");
        assert_eq!(format_cost_micros(1_250_000, false), "$1.25");
        assert_eq!(format_cost_micros(400, false), "$0.0004");
        // Overflow boundary checks (P1-4)
        assert!(format_duration_ms(u64::MAX).ends_with('s'));
        assert!(format_speed_x10(u32::MAX).ends_with(" tok/s"));
    }
}
