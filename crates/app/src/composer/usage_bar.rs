//! Session-bottom compact metrics strip & expandable detail popover (`WO-007`).
//!
//! Displays 5 truthful telemetry dimensions directly below the composer dock:
//! 1. **额度** (agy account quota remaining % & window, with manual refresh + multi-group detail)
//! 2. **上下文** (context window used / limit / percentage)
//! 3. **性能** (TTFT / output tok/s / turn duration)
//! 4. **缓存** (cached read / write tokens & hit rate)
//! 5. **费用估算** (public-price USD estimate with itemized breakdown & unpriced-model notice)
//!
//! Strict honesty invariant: any unmeasured field renders as `—` (strip) or `未知` (detail),
//! never fabricated zeroes. All text sizes strictly use `theme.fonts.*` / `theme.typo.*` tokens
//! (passing `wo_003_app_source_contains_no_sub_15px_font_sizes`).

use std::collections::BTreeMap;

use gpui::{
    Bounds, Context, Corners, InteractiveElement, IntoElement, MouseButton, MouseDownEvent,
    ParentElement, Pixels, SharedString, StatefulInteractiveElement, Styled, Window, canvas, div,
    fill, point, prelude::FluentBuilder, px, size, svg,
};
use gpui_component::tooltip::Tooltip;
use gpui_kit_assets::IconName;
use workbench_core::model::{
    AgyQuotaSnapshot, CodexRateLimitWindow, CodexRateLimitsSnapshot, HarnessKind,
    LongSessionPhase, LongSessionPolicyConfig, QuotaBucket, QuotaPeriodKind, SessionUsageSnapshot,
    TurnMetrics, format_compact_tokens, format_cost_micros, format_duration_ms,
    format_permille_percent, format_speed_x10,
};

use crate::composer::ComposerPopupMenu;
use crate::layout::WorkbenchShell;
use crate::theme::GpuiTheme;

/// Which session-bottom detail popover is currently open (`WO-010`, `WO-127`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UsagePopoverKind {
    /// `agy` account quota breakdown across model groups.
    Quota,
    /// Context window, performance, cache hit rate, and token/cost breakdown.
    Context,
    /// Per-thread long-session auto-maintenance explanation popover (`WO-127`).
    LongSessionHelp,
}

/// Per-render snapshot synchronized via `cx.set_global` from `WorkbenchShell::render` for the
/// session-bottom metrics strip and its detail popovers.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ComposerUsageMetricsState {
    pub harness: HarnessKind,
    pub model_id: Option<String>,
    pub is_remote: bool,
    pub turn_metrics: TurnMetrics,
    pub usage: Option<SessionUsageSnapshot>,
    pub agy_quota: Option<AgyQuotaSnapshot>,
    pub agy_quota_refreshing: bool,
    pub agy_quota_error: Option<String>,
}

/// Per-render live Codex account rate-limit snapshot synchronized via `cx.set_global`
/// from `WorkbenchShell::render` (`WO-091`). Stored as a dedicated GPUI global so existing
/// `ComposerUsageMetricsState` struct literals stay source-compatible across panels.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ComposerCodexRateLimitsState {
    pub snapshot: Option<CodexRateLimitsSnapshot>,
}

impl gpui::Global for ComposerCodexRateLimitsState {}

/// Per-render per-thread long-session auto-maintenance snapshot synchronized via `cx.set_global`
/// from `WorkbenchShell::render` (`WO-127`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ComposerLongSessionState {
    /// Active local thread ID (`None` for remote sessions or unsaved new-session drafts).
    pub thread_id: Option<String>,
    /// Whether long-session auto-maintenance is enabled for `thread_id`.
    pub enabled: bool,
    /// Live safe-point maintenance phase for `thread_id`.
    pub phase: LongSessionPhase,
    /// Shared global maintenance parameters (thresholds & relay count) shown in the help popover.
    pub policy: LongSessionPolicyConfig,
}

impl ComposerLongSessionState {
    /// Returns whether the per-thread long-session toggle & `?` help button should be shown
    /// (strictly visible for existing local threads only; hidden for remote sessions & drafts).
    pub fn is_visible(&self, is_remote: bool) -> bool {
        !is_remote
            && self
                .thread_id
                .as_deref()
                .is_some_and(|id| !id.trim().is_empty())
    }

    /// Concise status text rendered beside the capsule switch on the bottom usage bar.
    pub fn status_label(&self) -> &'static str {
        if !self.enabled {
            return "未开";
        }
        match self.phase {
            LongSessionPhase::Draining { .. } => "排空中",
            LongSessionPhase::Compacting { .. } => "压缩中",
            LongSessionPhase::Normal | LongSessionPhase::ReadyForSeamlessRelay { .. } => "已开",
        }
    }

    /// True when the active enabled thread is currently draining children or compacting.
    pub fn is_active_maintenance(&self) -> bool {
        self.enabled
            && matches!(
                self.phase,
                LongSessionPhase::Draining { .. } | LongSessionPhase::Compacting { .. }
            )
    }
}

impl gpui::Global for ComposerLongSessionState {}

/// Local usage cost & token aggregate observed inside one quota window (`WO-101`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct QuotaWindowUsageSample {
    pub cost_micros: u64,
    pub tokens: u64,
}

impl QuotaWindowUsageSample {
    pub fn cost_usd(self) -> f64 {
        (self.cost_micros as f64) / 1_000_000.0
    }
}

/// Per-render quota snap animation clock and cached window back-calculation samples
/// synchronized via `cx.set_global` from `WorkbenchShell::render` (`WO-101`).
#[derive(Debug, Clone, Default)]
pub struct ComposerQuotaVisualState {
    pub snap_elapsed_secs: Option<f32>,
    pub backcalc_samples: BTreeMap<String, QuotaWindowUsageSample>,
}

impl gpui::Global for ComposerQuotaVisualState {}

/// Duration (seconds) over which the quota progress bar erodes from 100% down to `remaining_pct`.
pub const QUOTA_SNAP_ERODE_SECS: f32 = 0.95;
/// Total duration (seconds) of the quota "Thanos snap" particle effect before settling completely.
pub const QUOTA_SNAP_TOTAL_SECS: f32 = 1.45;
const QUOTA_SNAP_PARTICLE_COUNT: usize = 32;

/// Color phase along a dissolving ember/ash particle's lifetime (`WO-101`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuotaSnapParticleStage {
    /// Freshly detached from the burning edge: warm gold / amber.
    Gold,
    /// Mid-flight ember: orange-red glow.
    Ember,
    /// Tail-end smoke / ash: faded grey dust.
    Ash,
}

/// One deterministic ember/ash particle painted on the transparent `gpui::canvas` overlay (`WO-101`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct QuotaSnapParticle {
    /// Horizontal coordinate normalized to the progress bar width (`0.0..=1.0`, may drift past 1.0).
    pub x_ratio: f32,
    /// Vertical offset in DIP relative to the progress bar center (negative drifts upward).
    pub y_offset_px: f32,
    /// Square particle side length in DIP (`2.0..=4.0`).
    pub size_px: f32,
    /// Opacity in `[0.0, 1.0]`.
    pub alpha: f32,
    /// Lifecycle progress in `[0.0, 1.0]` used for gold -> ember -> ash color gradient.
    pub life: f32,
    /// Discrete lifecycle color stage.
    pub stage: QuotaSnapParticleStage,
}

/// Deterministic single-frame state of the quota "Thanos snap" erosion animation (`WO-101`).
#[derive(Debug, Clone, PartialEq)]
pub struct QuotaSnapFrame {
    /// Visual remaining percentage (`0.0..=100.0`) rendered for the progress bar at `elapsed_secs`.
    pub displayed_pct: f32,
    /// Active visible ember/ash particles for this frame.
    pub particles: Vec<QuotaSnapParticle>,
    /// `true` once the effect has fully finished (or no erosion is required at 100% remaining).
    pub is_finished: bool,
}

fn snap_hash_u64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ (x >> 31)
}

fn snap_unit_f32(seed: u64, salt: u64) -> f32 {
    let h = snap_hash_u64(seed ^ salt.wrapping_mul(0x9E37_79B9_7F4A_7C15));
    ((h >> 40) as f32) / ((1u32 << 24) as f32)
}

fn quota_snap_seed(key: &str) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in key.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// Computes the deterministic progress-bar erosion width and floating ember/ash particles for
/// a single frame of the first-open quota "Thanos snap" animation (`WO-101`).
///
/// - Over `0.0s..0.95s`, `displayed_pct` eases out from `100.0%` down to `remaining_pct`.
/// - Over `0.0s..1.45s`, 32 deterministic ember/ash particles detach along the burning front and
///   just-eroded wake `[displayed_pct .. 100%]`, drifting up-right with gentle sine flutter and
///   fading cleanly to `alpha = 0` by `1.45s`.
/// - When `remaining_pct >= 100.0` (0% used) or `elapsed_secs >= 1.45`, settles immediately with
///   zero particles and `is_finished = true`.
pub fn compute_quota_snap_state(
    remaining_pct: f32,
    elapsed_secs: f32,
    seed: u64,
) -> QuotaSnapFrame {
    let target = if remaining_pct.is_finite() {
        remaining_pct.clamp(0.0, 100.0)
    } else {
        100.0
    };
    if target >= 99.999 {
        return QuotaSnapFrame {
            displayed_pct: 100.0,
            particles: Vec::new(),
            is_finished: true,
        };
    }
    if !elapsed_secs.is_finite() || elapsed_secs >= QUOTA_SNAP_TOTAL_SECS {
        return QuotaSnapFrame {
            displayed_pct: target,
            particles: Vec::new(),
            is_finished: true,
        };
    }
    let t = elapsed_secs.max(0.0);
    let erode_u = (t / QUOTA_SNAP_ERODE_SECS).clamp(0.0, 1.0);
    let eased = 1.0 - (1.0 - erode_u).powi(3);
    let displayed_pct = 100.0 - (100.0 - target) * eased;

    let tail_env = ((QUOTA_SNAP_TOTAL_SECS - t) / 0.18).clamp(0.0, 1.0);
    let mut particles = Vec::with_capacity(QUOTA_SNAP_PARTICLE_COUNT);
    for i in 0..QUOTA_SNAP_PARTICLE_COUNT {
        let base = (i as u64).wrapping_mul(11).wrapping_add(1);
        let r1 = snap_unit_f32(seed, base);
        let r2 = snap_unit_f32(seed, base + 1);
        let r3 = snap_unit_f32(seed, base + 2);
        let r4 = snap_unit_f32(seed, base + 3);
        let r5 = snap_unit_f32(seed, base + 4);
        let r6 = snap_unit_f32(seed, base + 5);
        let r7 = snap_unit_f32(seed, base + 6);

        let frac = (i as f32 + 0.5) / (QUOTA_SNAP_PARTICLE_COUNT as f32);
        let spawn_t = (frac * 0.85 + r1 * 0.03).clamp(0.01, 0.88);
        let age = t - spawn_t;
        if age < 0.0 {
            continue;
        }
        let max_life = (QUOTA_SNAP_TOTAL_SECS - spawn_t).max(0.14);
        let lifetime = (0.58 + r2 * 0.24).min(max_life);
        if age >= lifetime {
            continue;
        }
        let life = (age / lifetime).clamp(0.0, 1.0);

        let front_u = (spawn_t / QUOTA_SNAP_ERODE_SECS).clamp(0.0, 1.0);
        let front_eased = 1.0 - (1.0 - front_u).powi(3);
        let front_pct = 100.0 - (100.0 - target) * front_eased;
        let wake_span = (100.0 - front_pct).max(0.0);
        let origin_pct = (front_pct + wake_span * (r3 * 0.35)).clamp(target, 100.0);

        let vx_ratio = 0.025 + r4 * 0.075;
        let sway = (life * std::f32::consts::TAU * (1.2 + r5 * 0.8) + r6 * std::f32::consts::TAU)
            .sin()
            * 0.008;
        let x_ratio = origin_pct / 100.0 + vx_ratio * life.powf(0.85) + sway;

        let start_y = (r6 - 0.5) * 3.0;
        let rise_px = 5.0 + r7 * 5.2;
        let flutter_y = (life * std::f32::consts::TAU * 1.4 + r4 * 6.0).sin() * 1.1;
        let y_offset_px = start_y - rise_px * (1.0 - (1.0 - life).powi(2)) + flutter_y;

        let base_size = 2.2 + r5 * 1.8;
        let size_px = (base_size * (1.0 - 0.24 * life)).clamp(2.0, 4.0);

        let fade_in = (life / 0.10).clamp(0.0, 1.0);
        let fade_out = (1.0 - life).powf(1.45);
        let alpha = (fade_in * fade_out * tail_env * 0.95).clamp(0.0, 1.0);
        if alpha <= 0.01 {
            continue;
        }

        let stage = if life < 0.30 {
            QuotaSnapParticleStage::Gold
        } else if life < 0.65 {
            QuotaSnapParticleStage::Ember
        } else {
            QuotaSnapParticleStage::Ash
        };

        particles.push(QuotaSnapParticle {
            x_ratio,
            y_offset_px,
            size_px,
            alpha,
            life,
            stage,
        });
    }

    QuotaSnapFrame {
        displayed_pct,
        particles,
        is_finished: false,
    }
}

fn lerp_rgb_hex(a: u32, b: u32, t: f32) -> u32 {
    let u = t.clamp(0.0, 1.0);
    let ar = ((a >> 16) & 0xff) as f32;
    let ag = ((a >> 8) & 0xff) as f32;
    let ab = (a & 0xff) as f32;
    let br = ((b >> 16) & 0xff) as f32;
    let bg = ((b >> 8) & 0xff) as f32;
    let bb = (b & 0xff) as f32;
    let r = (ar + (br - ar) * u).round().clamp(0.0, 255.0) as u32;
    let g = (ag + (bg - ag) * u).round().clamp(0.0, 255.0) as u32;
    let bl = (ab + (bb - ab) * u).round().clamp(0.0, 255.0) as u32;
    (r << 16) | (g << 8) | bl
}

fn quota_snap_particle_color(
    gold_hex: u32,
    ember_hex: u32,
    ash_hex: u32,
    life: f32,
    alpha: f32,
) -> gpui::Hsla {
    let hex = if life < 0.45 {
        lerp_rgb_hex(gold_hex, ember_hex, life / 0.45)
    } else {
        lerp_rgb_hex(ember_hex, ash_hex, (life - 0.45) / 0.55)
    };
    gpui::Hsla::from(gpui::rgb(hex)).opacity(alpha.clamp(0.0, 1.0))
}

/// Model family filter applied when aggregating local `usage_analytics` spend for one quota card (`WO-101`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum QuotaModelFamily {
    All,
    Gemini,
    ClaudeAndGpt,
    ClaudeOnly,
    GptOnly,
}

fn is_openai_o_series_model(lower: &str) -> bool {
    lower
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|tok| matches!(tok, "o1" | "o3" | "o4"))
}

impl QuotaModelFamily {
    pub fn from_group_name(group_name: Option<&str>) -> Self {
        let Some(raw) = group_name.map(str::trim).filter(|s| !s.is_empty()) else {
            return Self::All;
        };
        let lower = raw.to_ascii_lowercase();
        let has_gemini = lower.contains("gemini");
        let has_claude = lower.contains("claude");
        let has_gpt = lower.contains("gpt");
        match (has_gemini, has_claude, has_gpt) {
            (true, false, false) => Self::Gemini,
            (false, true, true) => Self::ClaudeAndGpt,
            (false, true, false) => Self::ClaudeOnly,
            (false, false, true) => Self::GptOnly,
            _ => Self::All,
        }
    }

    pub fn matches_model(self, model: &str) -> bool {
        let lower = model.trim().to_ascii_lowercase();
        match self {
            Self::All => true,
            Self::Gemini => lower.contains("gemini"),
            Self::ClaudeAndGpt => {
                lower.contains("claude")
                    || lower.contains("gpt")
                    || is_openai_o_series_model(&lower)
            }
            Self::ClaudeOnly => lower.contains("claude"),
            Self::GptOnly => lower.contains("gpt") || is_openai_o_series_model(&lower),
        }
    }
}

/// Query descriptor for computing local window spend for a single quota card on a background thread (`WO-101`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuotaBackcalcWindowSpec {
    pub cache_key: String,
    pub harness: HarnessKind,
    pub model_family: QuotaModelFamily,
    pub start_ms: i64,
    pub end_ms: i64,
}

const QUOTA_FIVE_HOUR_MS: i64 = 5 * 3_600_000;
const QUOTA_WEEKLY_MS: i64 = 7 * 86_400_000;

/// Stable cache key for one `agy` quota bucket card.
pub fn agy_quota_backcalc_key(bucket: &QuotaBucket) -> String {
    format!("agy:{}:{}:{}", bucket.group_order, bucket.id, bucket.window)
}

/// Stable cache key for one `Codex` rate-limit window card (`primary` / `secondary`).
pub fn codex_quota_backcalc_key(role: &str) -> String {
    format!("codex:{role}")
}

/// Parses a quota window duration in milliseconds from its typed period or raw label.
pub fn parse_quota_window_duration_ms(period: QuotaPeriodKind, raw_window: &str) -> i64 {
    match period {
        QuotaPeriodKind::FiveHour => QUOTA_FIVE_HOUR_MS,
        QuotaPeriodKind::Weekly => QUOTA_WEEKLY_MS,
        QuotaPeriodKind::Unknown => {
            let trimmed = raw_window.trim().to_ascii_lowercase();
            if let Some(val) = trimmed
                .strip_suffix('h')
                .and_then(|s| s.parse::<i64>().ok())
                .filter(|&v| v > 0)
            {
                return val.saturating_mul(3_600_000);
            }
            if let Some(val) = trimmed
                .strip_suffix('d')
                .and_then(|s| s.parse::<i64>().ok())
                .filter(|&v| v > 0)
            {
                return val.saturating_mul(86_400_000);
            }
            if let Some(val) = trimmed
                .strip_suffix('m')
                .and_then(|s| s.parse::<i64>().ok())
                .filter(|&v| v > 0)
            {
                return val.saturating_mul(60_000);
            }
            QUOTA_FIVE_HOUR_MS
        }
    }
}

/// Resolves half-open `[start_ms, end_ms)` covering `[window_start_ms, now_ms]` for a quota window.
/// Falls back to `[now_ms - window_duration_ms, now_ms]` when `reset_at_ms` is absent or out of range.
pub fn resolve_quota_window_bounds(
    reset_at_ms: Option<i64>,
    window_duration_ms: i64,
    now_ms: i64,
) -> (i64, i64) {
    let duration = window_duration_ms.max(60_000);
    let start_ms = match reset_at_ms {
        Some(reset_ms) => {
            let candidate = reset_ms.saturating_sub(duration);
            if candidate < now_ms && now_ms.saturating_sub(candidate) <= duration.saturating_mul(2)
            {
                candidate
            } else {
                now_ms.saturating_sub(duration)
            }
        }
        None => now_ms.saturating_sub(duration),
    };
    let end_ms = now_ms.max(start_ms).saturating_add(1);
    (start_ms, end_ms)
}

/// Builds background `usage_analytics` query specs for every bucket in an `AgyQuotaSnapshot` (`WO-101`).
pub fn build_agy_quota_backcalc_specs(
    snapshot: &AgyQuotaSnapshot,
    now_ms: i64,
) -> Vec<QuotaBackcalcWindowSpec> {
    snapshot
        .buckets
        .iter()
        .map(|bucket| {
            let duration_ms = parse_quota_window_duration_ms(bucket.period, &bucket.window);
            let reset_at_ms = bucket
                .reset_time
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .and_then(parse_reset_utc_secs)
                .map(|secs| secs.saturating_mul(1000));
            let (start_ms, end_ms) = resolve_quota_window_bounds(reset_at_ms, duration_ms, now_ms);
            QuotaBackcalcWindowSpec {
                cache_key: agy_quota_backcalc_key(bucket),
                harness: HarnessKind::Agy,
                model_family: QuotaModelFamily::from_group_name(bucket.group_name.as_deref()),
                start_ms,
                end_ms,
            }
        })
        .collect()
}

/// Builds background `usage_analytics` query specs for every active window in a `CodexRateLimitsSnapshot` (`WO-101`).
pub fn build_codex_quota_backcalc_specs(
    snapshot: &CodexRateLimitsSnapshot,
    now_ms: i64,
) -> Vec<QuotaBackcalcWindowSpec> {
    let mut specs = Vec::with_capacity(2);
    for (role, window, fallback_ms) in [
        ("primary", snapshot.primary.as_ref(), QUOTA_FIVE_HOUR_MS),
        ("secondary", snapshot.secondary.as_ref(), QUOTA_WEEKLY_MS),
    ] {
        let Some(win) = window else {
            continue;
        };
        let duration_ms = win
            .window_duration_mins
            .filter(|&m| m > 0)
            .map(|m| (m as i64).saturating_mul(60_000))
            .unwrap_or(fallback_ms);
        let reset_at_ms = win
            .resets_at
            .and_then(normalize_unix_epoch_secs)
            .map(|secs| secs.saturating_mul(1000));
        let (start_ms, end_ms) = resolve_quota_window_bounds(reset_at_ms, duration_ms, now_ms);
        specs.push(QuotaBackcalcWindowSpec {
            cache_key: codex_quota_backcalc_key(role),
            harness: HarnessKind::Codex,
            model_family: QuotaModelFamily::All,
            start_ms,
            end_ms,
        });
    }
    specs
}

/// Pure back-calculated dollar estimate for a quota window (`WO-101`).
#[derive(Debug, Clone, PartialEq)]
pub struct QuotaBackcalcEstimate {
    pub window_cost_usd: f64,
    pub window_tokens: u64,
    pub used_pct: f64,
    pub remaining_pct: f64,
    pub estimated_total_usd: f64,
    pub estimated_remaining_usd: f64,
    pub short_label: String,
    pub tooltip_text: String,
}

fn format_backcalc_usd(usd: f64) -> String {
    let clamped = usd.max(0.0);
    if clamped < 0.005 {
        "$0".to_string()
    } else if clamped >= 100.0 {
        format!("${clamped:.0}")
    } else if clamped >= 1.0 {
        format!("${clamped:.1}")
    } else {
        format!("${clamped:.2}")
    }
}

/// Estimates remaining & total dollar value for one quota window from local spend and reported
/// percentage utilization (`WO-101`).
///
/// Returns `None` when `used_pct < 1.0`, `window_cost_usd < 0.01`, or any input is non-finite,
/// signaling the UI to display the honest fallback `反推待采样`.
pub fn estimate_quota_backcalc(
    used_pct: f64,
    remaining_pct: f64,
    window_cost_usd: f64,
    window_tokens: u64,
) -> Option<QuotaBackcalcEstimate> {
    if !used_pct.is_finite()
        || !remaining_pct.is_finite()
        || !window_cost_usd.is_finite()
        || used_pct < 1.0
        || window_cost_usd < 0.01
    {
        return None;
    }
    let used_clamped = used_pct.clamp(1.0, 100.0);
    let rem_clamped = remaining_pct.clamp(0.0, 100.0);
    let estimated_total_usd = window_cost_usd / (used_clamped / 100.0);
    let estimated_remaining_usd = (estimated_total_usd * (rem_clamped / 100.0)).max(0.0);

    let rem_str = format_backcalc_usd(estimated_remaining_usd);
    let total_str = format_backcalc_usd(estimated_total_usd);
    let short_label = format!("约剩 {rem_str} / 总 {total_str}");

    let used_display = used_clamped.round() as u32;
    let tokens_part = if window_tokens > 0 {
        format!("（{} tok）", format_compact_tokens(window_tokens))
    } else {
        String::new()
    };
    let tooltip_text = format!(
        "本窗口本地已耗 ${window_cost_usd:.2}{tokens_part}，按已用 {used_display}% 反推窗口总额约 {total_str}（仅供参考）"
    );

    Some(QuotaBackcalcEstimate {
        window_cost_usd,
        window_tokens,
        used_pct: used_clamped,
        remaining_pct: rem_clamped,
        estimated_total_usd,
        estimated_remaining_usd,
        short_label,
        tooltip_text,
    })
}

impl ComposerUsageMetricsState {
    /// Returns whether the active session supports `agy` account quota display & popover.
    pub fn supports_agy_quota(&self) -> bool {
        self.harness == HarnessKind::Agy && !self.is_remote
    }

    /// Returns whether the active session is a local `Codex` session eligible for Codex rate limits.
    pub fn supports_codex_quota(&self) -> bool {
        self.harness == HarnessKind::Codex && !self.is_remote
    }

    /// Returns whether the active local `Codex` session currently holds a non-empty rate-limit snapshot.
    pub fn has_codex_quota_data(&self, codex_rate_limits: Option<&CodexRateLimitsSnapshot>) -> bool {
        self.supports_codex_quota() && codex_rate_limits.is_some_and(|snap| !snap.is_empty())
    }

    /// Returns whether the quota trigger & popover should be interactive for the active harness.
    /// - `Agy` (local): always supported (manual refresh + cached buckets)
    /// - `Codex` (local): supported once a live `CodexRateLimitsSnapshot` is received
    /// - `Pi` / remote: hidden
    pub fn supports_quota_popover(
        &self,
        codex_rate_limits: Option<&CodexRateLimitsSnapshot>,
    ) -> bool {
        self.supports_agy_quota() || self.has_codex_quota_data(codex_rate_limits)
    }
}

impl gpui::Global for ComposerUsageMetricsState {}

/// Visual tone for one compact metric segment on the bottom strip.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UsageMetricTone {
    Faint,
    Muted,
    Caution,
    Danger,
}

/// One labeled item on the compact session-bottom status bar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsageStripItem {
    pub id: &'static str,
    pub text: String,
    pub tone: UsageMetricTone,
}

/// Pure, GPUI-free projection of the Scheme A integrated dock footer meters (`WO-104`):
/// 3 core meters (`额度` for local agy/Codex, `上下文`, `费用`). Secondary performance & cache
/// metrics remain accessible in hover tooltips and the expandable `UsagePopoverKind::Context`
/// detail popover.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsageStripSummary {
    pub quota_item: Option<UsageStripItem>,
    pub quota_remaining_permille: Option<u16>,
    pub quota_tooltip_text: Option<String>,
    pub context_items: Vec<UsageStripItem>,
    pub context_usage_permille: Option<u16>,
    pub context_tooltip_text: String,
    pub items: Vec<UsageStripItem>,
    pub compact_text: String,
    pub tooltip_text: String,
}

/// Vertical height (DIP) reserved by the Scheme A integrated dock footer metrics bar
/// (`WO-104`), incorporated into `ComposerGeometry` (`WO-086` / `R-007 P1-7`).
pub const COMPOSER_USAGE_BAR_HEIGHT: f32 = 40.0;

/// Resolves the currently visible usage popover kind, auto-suppressing `Quota` on sessions
/// that do not support `agy` account quota (`WO-010`).
pub fn resolve_active_usage_popover(
    open_menu: Option<ComposerPopupMenu>,
    supports_agy_quota: bool,
) -> Option<UsagePopoverKind> {
    resolve_active_usage_popover_with_long_session(open_menu, supports_agy_quota, true)
}

/// Resolves the currently visible usage popover kind, additionally suppressing
/// `LongSessionHelp` when the active composer target is not an existing local thread (`WO-127`).
pub fn resolve_active_usage_popover_with_long_session(
    open_menu: Option<ComposerPopupMenu>,
    supports_quota: bool,
    supports_long_session: bool,
) -> Option<UsagePopoverKind> {
    match open_menu {
        Some(ComposerPopupMenu::Usage(UsagePopoverKind::Quota)) if supports_quota => {
            Some(UsagePopoverKind::Quota)
        }
        Some(ComposerPopupMenu::Usage(UsagePopoverKind::Context)) => {
            Some(UsagePopoverKind::Context)
        }
        Some(ComposerPopupMenu::Usage(UsagePopoverKind::LongSessionHelp))
            if supports_long_session =>
        {
            Some(UsagePopoverKind::LongSessionHelp)
        }
        _ => None,
    }
}

/// Pure state transition for clicking either the quota or context trigger segment on the
/// session-bottom strip:
/// - clicking the trigger of the already-open popover closes it;
/// - clicking the other trigger switches atomically (mutual exclusion);
/// - requesting `Quota` on a non-`agy` or remote session always resolves to closed (`None`).
pub fn next_menu_after_usage_trigger(
    current: Option<ComposerPopupMenu>,
    target: UsagePopoverKind,
    supports_agy_quota: bool,
) -> Option<ComposerPopupMenu> {
    next_menu_after_usage_trigger_with_long_session(current, target, supports_agy_quota, true)
}

/// Pure state transition for clicking any session-bottom usage popover trigger (`Quota`,
/// `Context`, or `LongSessionHelp`), enforcing local-thread gating on `LongSessionHelp` (`WO-127`).
pub fn next_menu_after_usage_trigger_with_long_session(
    current: Option<ComposerPopupMenu>,
    target: UsagePopoverKind,
    supports_quota: bool,
    supports_long_session: bool,
) -> Option<ComposerPopupMenu> {
    if target == UsagePopoverKind::Quota && !supports_quota {
        return None;
    }
    if target == UsagePopoverKind::LongSessionHelp && !supports_long_session {
        return None;
    }
    let desired = ComposerPopupMenu::Usage(target);
    if current == Some(desired) {
        None
    } else {
        Some(desired)
    }
}

/// Pure state transition for an outside mouse-down (`on_mouse_down_out`) on a usage popover:
/// closes any open usage popover without disturbing unrelated composer menus.
pub fn next_menu_after_usage_popover_mouse_down_out(
    current: Option<ComposerPopupMenu>,
) -> Option<ComposerPopupMenu> {
    match current {
        Some(ComposerPopupMenu::Usage(_)) => None,
        other => other,
    }
}

/// Header title displayed at the top of each independent usage popover.
pub const fn usage_popover_title(kind: UsagePopoverKind) -> &'static str {
    usage_popover_title_for_harness(kind, HarnessKind::Agy)
}

/// Harness-aware header title displayed at the top of each independent usage popover (`WO-091`).
pub const fn usage_popover_title_for_harness(
    kind: UsagePopoverKind,
    harness: HarnessKind,
) -> &'static str {
    match (kind, harness) {
        (UsagePopoverKind::Quota, HarnessKind::Agy) => "账户额度（agy）",
        (UsagePopoverKind::Quota, HarnessKind::Codex) => "账户额度（Codex）",
        (UsagePopoverKind::Quota, HarnessKind::Pi) => "账户额度（Pi）",
        (UsagePopoverKind::Context, _) => "上下文与会话明细",
        (UsagePopoverKind::LongSessionHelp, _) => "超长会话自动保养（仅当前会话）",
    }
}

/// Computes bounded `(width, max_height)` for a specific usage detail popover without ever
/// overflowing narrow or short viewports (`R-007 P1-7` / `WO-010`).
pub fn compute_usage_popover_bounds(
    kind: UsagePopoverKind,
    host_width: f32,
    max_height: f32,
) -> (f32, f32) {
    let max_width = match kind {
        UsagePopoverKind::Quota => 400.0,
        UsagePopoverKind::Context => 440.0,
        UsagePopoverKind::LongSessionHelp => 440.0,
    };
    let w = host_width.min(max_width).max(0.0);
    let h = max_height.max(0.0);
    (w, h)
}

/// Show the reset in the system zone at the target instant, with the remaining UTC duration.
pub fn format_reset_time_display(raw_iso: Option<&str>) -> String {
    format_reset_time_at(raw_iso, workbench_core::store::unix_epoch_ms() / 1000, None)
}

fn parse_reset_utc_secs(raw: &str) -> Option<i64> {
    // The shared session parser also accepts zone-less timestamps and normalizes invalid dates.
    // Require an explicit ISO zone and a valid calendar date for quota deadlines.
    if !raw.is_ascii() {
        return None;
    }
    let (head, mut zone) = raw.split_at_checked(19)?;
    if head.as_bytes()[10] != b'T'
        || head.bytes().filter(u8::is_ascii_digit).count() != 14
        || &head[17..] == "60"
    {
        return None;
    }
    if let Some(fraction) = zone.strip_prefix('.') {
        let digits = fraction.bytes().take_while(u8::is_ascii_digit).count();
        if digits == 0 {
            return None;
        }
        zone = &fraction[digits..];
    }
    if zone != "Z" {
        let offset = zone.strip_prefix(['+', '-'])?;
        if offset.len() != 5
            || offset.as_bytes()[2] != b':'
            || offset.bytes().filter(u8::is_ascii_digit).count() != 4
            || &offset[..2] > "23"
            || &offset[3..] > "59"
        {
            return None;
        }
    }
    let ms = workbench_core::harness::local_sessions::parse_timestamp_to_ms(raw)?;
    let max_day = match &head[5..7] {
        "02" => {
            let year = head[..4].parse::<u32>().ok()?;
            let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
            if leap { 29 } else { 28 }
        }
        "04" | "06" | "09" | "11" => 30,
        _ => 31,
    };
    (head[8..10].parse::<u32>().ok()? <= max_day).then_some(ms.div_euclid(1000))
}

fn format_reset_countdown(remaining_secs: i64) -> String {
    if remaining_secs < 60 {
        return "即将重置".to_string();
    }
    if remaining_secs >= 86_400 {
        let days = remaining_secs / 86_400;
        let hours = remaining_secs % 86_400 / 3600;
        return if hours == 0 {
            format!("{days}d")
        } else {
            format!("{days}d{hours}h")
        };
    }
    let hours = remaining_secs / 3600;
    let mins = remaining_secs % 3600 / 60;
    if hours == 0 {
        format!("{mins}m")
    } else if mins == 0 {
        format!("{hours}h")
    } else {
        format!("{hours}h{mins}m")
    }
}

fn normalize_unix_epoch_secs(raw: i64) -> Option<i64> {
    if raw <= 0 {
        return None;
    }
    if raw >= 100_000_000_000 {
        Some(raw.div_euclid(1000))
    } else {
        Some(raw)
    }
}

fn format_reset_epoch_secs_at(
    reset_secs: i64,
    now_utc_secs: i64,
    fixed_offset_secs: Option<i32>,
) -> Option<String> {
    let display_secs = reset_secs + i64::from(fixed_offset_secs.unwrap_or_default());
    let (month, day, hour, minute) =
        reset_calendar_parts(display_secs, fixed_offset_secs.is_none())?;
    let countdown = format_reset_countdown(reset_secs.saturating_sub(now_utc_secs));
    Some(format!("{month:02}-{day:02} {hour:02}:{minute:02} · {countdown}"))
}

/// A fixed offset uses UTC calendar fields after shifting only the displayed instant.
fn format_reset_time_at(
    raw_iso: Option<&str>,
    now_utc_secs: i64,
    fixed_offset_secs: Option<i32>,
) -> String {
    let Some(raw) = raw_iso.map(str::trim).filter(|s| !s.is_empty()) else {
        return "未知".to_string();
    };
    let Some(reset_secs) = parse_reset_utc_secs(raw) else {
        return raw.to_string();
    };
    format_reset_epoch_secs_at(reset_secs, now_utc_secs, fixed_offset_secs)
        .unwrap_or_else(|| raw.to_string())
}

/// Formats a Codex `resetsAt` Unix epoch timestamp in the system local timezone with the shared
/// WO-084 countdown (`6d5h` / `<1m 即将重置`).
pub fn format_codex_reset_time_display(resets_at: Option<i64>) -> String {
    format_codex_reset_time_at(resets_at, workbench_core::store::unix_epoch_ms() / 1000, None)
}

fn format_codex_reset_time_at(
    resets_at: Option<i64>,
    now_utc_secs: i64,
    fixed_offset_secs: Option<i32>,
) -> String {
    let Some(reset_secs) = resets_at.and_then(normalize_unix_epoch_secs) else {
        return "未知".to_string();
    };
    format_reset_epoch_secs_at(reset_secs, now_utc_secs, fixed_offset_secs)
        .unwrap_or_else(|| "未知".to_string())
}

/// Computes remaining percentage (`0..=100`) for one Codex rate-limit window.
pub fn codex_window_remaining_percent(window: &CodexRateLimitWindow) -> Option<u8> {
    window
        .used_percent
        .map(|used| 100u8.saturating_sub(used.min(100)))
}

/// Compact window duration tag shown in the bottom strip (e.g. `5h`, `周`, `24h`, `30m`).
pub fn codex_window_short_label(mins: Option<u64>, fallback: &'static str) -> String {
    match mins {
        Some(10_080) => "周".to_string(),
        Some(m) if m > 10_080 && m.is_multiple_of(10_080) => format!("{}周", m / 10_080),
        Some(m) if m >= 1_440 && m.is_multiple_of(1_440) => format!("{}d", m / 1_440),
        Some(m) if m >= 60 && m.is_multiple_of(60) => format!("{}h", m / 60),
        Some(m) if m > 0 => format!("{m}m"),
        _ => fallback.to_string(),
    }
}

/// Human-readable window duration heading shown in the Codex quota popover (e.g. `5 小时窗口`, `周窗口`).
pub fn codex_window_display_label(mins: Option<u64>, fallback: &'static str) -> String {
    match mins {
        Some(10_080) => "周窗口".to_string(),
        Some(m) if m > 10_080 && m.is_multiple_of(10_080) => format!("{} 周窗口", m / 10_080),
        Some(m) if m >= 1_440 && m.is_multiple_of(1_440) => format!("{} 天窗口", m / 1_440),
        Some(m) if m >= 60 && m.is_multiple_of(60) => format!("{} 小时窗口", m / 60),
        Some(m) if m > 0 => format!("{m} 分钟窗口"),
        _ => fallback.to_string(),
    }
}

#[cfg(windows)]
fn reset_calendar_parts(secs: i64, local: bool) -> Option<(i32, i32, i32, i32)> {
    use windows::Win32::Foundation::{FILETIME, SYSTEMTIME};

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn FileTimeToSystemTime(file: *const FILETIME, utc: *mut SYSTEMTIME) -> i32;
        fn SystemTimeToTzSpecificLocalTime(
            zone: *const std::ffi::c_void,
            utc: *const SYSTEMTIME,
            local: *mut SYSTEMTIME,
        ) -> i32;
    }

    // FILETIME counts 100 ns intervals since 1601-01-01.
    let ticks = u64::try_from(secs + 11_644_473_600)
        .ok()?
        .checked_mul(10_000_000)?;
    let file = FILETIME {
        dwLowDateTime: ticks as u32,
        dwHighDateTime: (ticks >> 32) as u32,
    };
    let mut utc_st = SYSTEMTIME::default();
    let mut local_st = SYSTEMTIME::default();
    // SAFETY: Both calls receive distinct, live input/output structs. Null selects the system zone.
    unsafe {
        if FileTimeToSystemTime(&file, &mut utc_st) == 0 {
            return None;
        }
        if local && SystemTimeToTzSpecificLocalTime(std::ptr::null(), &utc_st, &mut local_st) == 0 {
            return None;
        }
    }
    let st = if local { local_st } else { utc_st };
    Some((
        st.wMonth.into(),
        st.wDay.into(),
        st.wHour.into(),
        st.wMinute.into(),
    ))
}

#[cfg(unix)]
fn reset_calendar_parts(secs: i64, local: bool) -> Option<(i32, i32, i32, i32)> {
    let time: libc::time_t = secs.try_into().ok()?;
    let mut tm = std::mem::MaybeUninit::<libc::tm>::uninit();
    // SAFETY: Both functions initialize our private buffer on success. Check before reading it.
    let tm = unsafe {
        let result = if local {
            libc::localtime_r(&time, tm.as_mut_ptr())
        } else {
            libc::gmtime_r(&time, tm.as_mut_ptr())
        };
        if result.is_null() {
            return None;
        }
        tm.assume_init()
    };
    Some((tm.tm_mon + 1, tm.tm_mday, tm.tm_hour, tm.tm_min))
}

#[cfg(not(any(windows, unix)))]
fn reset_calendar_parts(_secs: i64, _local: bool) -> Option<(i32, i32, i32, i32)> {
    None
}

fn quota_tone(used_percent: u8) -> UsageMetricTone {
    if used_percent >= 90 {
        UsageMetricTone::Danger
    } else if used_percent >= 70 {
        UsageMetricTone::Caution
    } else {
        UsageMetricTone::Muted
    }
}

fn context_tone(permille: Option<u16>) -> UsageMetricTone {
    match permille {
        Some(p) if p >= 900 => UsageMetricTone::Danger,
        Some(p) if p >= 700 => UsageMetricTone::Caution,
        _ => UsageMetricTone::Muted,
    }
}

/// Builds the truthful compact summary items for the session-bottom status bar, separated into
/// the independent harness quota segment (`agy` / `Codex` local; `Pi` & remote hidden) and the
/// context/performance/cache/cost segment.
pub fn build_usage_strip_summary(state: &ComposerUsageMetricsState) -> UsageStripSummary {
    build_usage_strip_summary_with_codex_limits(state, None)
}

/// Builds the truthful compact summary items for the Scheme A integrated dock footer (`WO-104`)
/// with optional live Codex rate limits (`WO-091`).
///
/// - For `agy` (local), renders `额度` | `上下文` | `费用`.
/// - For `Codex` (local), renders Codex `额度` once a snapshot is received; omits before receipt
///   so `0%` is never fabricated.
/// - For `Pi` (or remote), omits the quota trigger and renders `上下文` | `费用`.
/// - Secondary performance (`首字` / `tok/s` / `耗时`) & cache metrics are surfaced in the hover
///   tooltip and the `UsagePopoverKind::Context` detail popover instead of crowding the strip.
/// - Any unmeasured dimension explicitly renders `—` rather than fabricating zeroes.
pub fn build_usage_strip_summary_with_codex_limits(
    state: &ComposerUsageMetricsState,
    codex_rate_limits: Option<&CodexRateLimitsSnapshot>,
) -> UsageStripSummary {
    let usage = state.usage.as_ref();

    // 1. Quota (dynamically switched by active local Harness: Agy / Codex; Pi & remote hidden)
    let (quota_item, quota_remaining_permille) = if state.supports_agy_quota() {
        let (quota_text, tone, rem_pm) = if let Some(ref snap) = state.agy_quota
            && let Some(bucket) = snap.leading_bucket_for_model(state.model_id.as_deref())
        {
            (
                format!(
                    "额度 {}% ({})",
                    bucket.remaining_percent,
                    bucket.period.short_label()
                ),
                quota_tone(bucket.used_percent),
                Some(bucket.remaining_permille.min(1000)),
            )
        } else if state.agy_quota_refreshing {
            ("额度 查询中…".to_string(), UsageMetricTone::Muted, None)
        } else if state.agy_quota_error.is_some() {
            ("额度 获取失败".to_string(), UsageMetricTone::Caution, None)
        } else {
            ("额度 —".to_string(), UsageMetricTone::Muted, None)
        };
        (
            Some(UsageStripItem {
                id: "usage-strip-quota",
                text: quota_text,
                tone,
            }),
            rem_pm,
        )
    } else if state.has_codex_quota_data(codex_rate_limits)
        && let Some(snap) = codex_rate_limits
    {
        let leading = snap
            .primary
            .as_ref()
            .filter(|w| w.used_percent.is_some())
            .map(|w| (w, "主窗口"))
            .or_else(|| {
                snap.secondary
                    .as_ref()
                    .filter(|w| w.used_percent.is_some())
                    .map(|w| (w, "副窗口"))
            });
        let (quota_text, tone, rem_pm) = if let Some((win, fallback)) = leading
            && let Some(used) = win.used_percent
        {
            let remaining = 100u8.saturating_sub(used.min(100));
            let short = codex_window_short_label(win.window_duration_mins, fallback);
            let tone = if snap.rate_limit_reached_type.is_some() {
                UsageMetricTone::Danger
            } else {
                quota_tone(used)
            };
            (
                format!("额度 {remaining}% ({short})"),
                tone,
                Some(u16::from(remaining) * 10),
            )
        } else if snap.rate_limit_reached_type.is_some() {
            (
                "额度 已达上限".to_string(),
                UsageMetricTone::Danger,
                Some(0),
            )
        } else {
            ("额度 —".to_string(), UsageMetricTone::Muted, None)
        };
        (
            Some(UsageStripItem {
                id: "usage-strip-quota",
                text: quota_text,
                tone,
            }),
            rem_pm,
        )
    } else {
        (None, None)
    };

    // 2. Context window (core meter #2)
    let ctx_used = usage
        .and_then(|u| u.context_used_tokens)
        .or(state.turn_metrics.context_used_tokens);
    let ctx_window = usage
        .and_then(|u| u.context_window_tokens)
        .or(state.turn_metrics.context_window_tokens)
        .filter(|&w| w > 0);
    let ctx_permille = usage
        .and_then(|u| u.context_usage_permille)
        .or_else(|| match (ctx_used, ctx_window) {
            (Some(u), Some(w)) => SessionUsageSnapshot::ratio_permille(u, w),
            _ => None,
        });
    let ctx_text = match (ctx_used, ctx_window, ctx_permille) {
        (Some(used), Some(win), Some(pm)) => format!(
            "上下文 {} ({}/{})",
            format_permille_percent(pm),
            format_compact_tokens(used),
            format_compact_tokens(win)
        ),
        (Some(used), None, _) => format!("上下文 {}", format_compact_tokens(used)),
        _ => "上下文 —".to_string(),
    };
    let ctx_item = UsageStripItem {
        id: "usage-strip-context",
        text: ctx_text,
        tone: context_tone(ctx_permille),
    };

    // Secondary metrics kept for hover tooltip & detail popover (omitted from the slimmed footer)
    let ttft = usage.and_then(SessionUsageSnapshot::effective_ttft_ms);
    let speed = usage.and_then(SessionUsageSnapshot::effective_speed_x10);
    let duration_ms = usage
        .and_then(|u| u.turn_duration_ms)
        .or_else(|| state.turn_metrics.elapsed_secs.map(|s| s.saturating_mul(1000)));
    let mut perf_parts = Vec::new();
    if let Some(ms) = ttft {
        perf_parts.push(format!("首字 {}", format_duration_ms(ms)));
    }
    if let Some(sp) = speed {
        perf_parts.push(format_speed_x10(sp));
    }
    if let Some(ms) = duration_ms {
        perf_parts.push(format_duration_ms(ms));
    }
    let perf_text = if perf_parts.is_empty() {
        "性能 —".to_string()
    } else {
        perf_parts.join(" · ")
    };

    let cache_text = match usage.and_then(SessionUsageSnapshot::effective_cache_hit_permille) {
        Some(pm) => format!("缓存 {}", format_permille_percent(pm)),
        None => "缓存 —".to_string(),
    };

    // 3. Estimated token cost (core meter #3)
    let cost_text = match usage.and_then(|u| u.estimated_cost_micros) {
        Some(micros) => {
            let has_unpriced = usage.is_some_and(|u| !u.unpriced_models.is_empty());
            format!("费用 {}", format_cost_micros(micros, has_unpriced))
        }
        None => "费用 —".to_string(),
    };
    let cost_item = UsageStripItem {
        id: "usage-strip-cost",
        text: cost_text,
        tone: UsageMetricTone::Muted,
    };

    let context_items = vec![ctx_item.clone(), cost_item.clone()];

    let mut items = Vec::with_capacity(context_items.len() + usize::from(quota_item.is_some()));
    if let Some(ref quota) = quota_item {
        items.push(quota.clone());
    }
    items.extend(context_items.iter().cloned());

    let quota_tooltip_text = quota_item
        .as_ref()
        .map(|item| format!("{}（点击展开账户额度）", item.text));
    let context_tooltip_text = format!(
        "{} · {} · {} · {}（点击展开上下文与会话明细）",
        ctx_item.text, perf_text, cache_text, cost_item.text
    );
    let compact_text = items
        .iter()
        .map(|i| i.text.as_str())
        .collect::<Vec<_>>()
        .join(" · ");
    let tooltip_text = format!("{compact_text}（点击展开额度与明细）");

    UsageStripSummary {
        quota_item,
        quota_remaining_permille,
        quota_tooltip_text,
        context_items,
        context_usage_permille: ctx_permille,
        context_tooltip_text,
        items,
        compact_text,
        tooltip_text,
    }
}

fn tone_color(theme: &GpuiTheme, tone: UsageMetricTone) -> gpui::Hsla {
    match tone {
        UsageMetricTone::Faint => theme.text_faint,
        UsageMetricTone::Muted => theme.text_muted,
        UsageMetricTone::Caution => theme.signal_pending_ink,
        UsageMetricTone::Danger => theme.signal_error_ink,
    }
}

fn bar_fill_color(theme: &GpuiTheme, tone: UsageMetricTone) -> gpui::Hsla {
    match tone {
        UsageMetricTone::Faint => theme.line_strong,
        UsageMetricTone::Muted => theme.brand,
        UsageMetricTone::Caution => theme.signal_pending,
        UsageMetricTone::Danger => theme.signal_error,
    }
}

fn mini_meter_bar(theme: &GpuiTheme, ratio: f32, fill_color: gpui::Hsla) -> impl IntoElement {
    let clamped = ratio.clamp(0.02, 1.0);
    div()
        .w(px(40.))
        .h(px(5.))
        .flex_shrink_0()
        .rounded(px(3.))
        .bg(theme.active)
        .overflow_hidden()
        .child(
            div()
                .h_full()
                .w(gpui::relative(clamped))
                .rounded(px(3.))
                .bg(fill_color),
        )
}

fn mini_long_session_switch(
    theme: &GpuiTheme,
    enabled: bool,
    active_maintenance: bool,
) -> impl IntoElement {
    let (track_bg, track_border, knob_color) = if !enabled {
        (theme.active, theme.line_strong, theme.text_faint)
    } else if active_maintenance {
        (
            theme.signal_pending.opacity(0.16),
            theme.signal_pending.opacity(0.68),
            theme.signal_pending,
        )
    } else {
        (
            theme.signal_success.opacity(0.16),
            theme.signal_success.opacity(0.70),
            theme.signal_success,
        )
    };
    div()
        .w(px(28.))
        .h(px(16.))
        .px(px(2.))
        .flex_shrink_0()
        .rounded_full()
        .bg(track_bg)
        .border_1()
        .border_color(track_border)
        .flex()
        .items_center()
        .when(enabled, |el| el.justify_end())
        .when(!enabled, |el| el.justify_start())
        .child(div().size(px(10.)).rounded_full().bg(knob_color))
}

/// Renders the Scheme A integrated dock footer telemetry strip (`WO-104`) with 3 core meters
/// (`额度` for local agy/Codex, `上下文`, `费用`) and the right-side per-thread long-session
/// auto-maintenance toggle + `?` help trigger (`WO-127`).
///
/// Trigger clicks are handled in `capture_any_mouse_down` (left button only) with
/// `cx.stop_propagation()`, and this footer is mounted inside the Unified Dock BEFORE the usage
/// popover sibling in `render_composer_card`, preserving capture-phase ordering and full `WO-101`
/// first-open quota snap & back-calculation behavior.
pub fn render_usage_metrics_bar(
    theme: &GpuiTheme,
    state: &ComposerUsageMetricsState,
    open_popover: Option<UsagePopoverKind>,
    host_width: f32,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    let codex_rate_limits = cx
        .try_global::<ComposerCodexRateLimitsState>()
        .and_then(|st| st.snapshot.clone());
    let long_session = cx
        .try_global::<ComposerLongSessionState>()
        .cloned()
        .unwrap_or_default();
    let summary = build_usage_strip_summary_with_codex_limits(state, codex_rate_limits.as_ref());
    let quota_open = open_popover == Some(UsagePopoverKind::Quota);
    let context_open = open_popover == Some(UsagePopoverKind::Context);
    let long_session_help_open = open_popover == Some(UsagePopoverKind::LongSessionHelp);
    let show_long_session_controls = long_session.is_visible(state.is_remote);
    let show_mini_bars = host_width >= 520.0;
    let show_cost_meter = host_width >= 360.0;
    let show_chevron = host_width >= 420.0;
    let quota_item = summary.quota_item;
    let quota_remaining_permille = summary.quota_remaining_permille;
    let quota_tooltip = summary.quota_tooltip_text;
    let context_usage_permille = summary.context_usage_permille;
    let context_tooltip = summary.context_tooltip_text;

    let mut ctx_iter = summary.context_items.into_iter();
    let ctx_item = ctx_iter.next().unwrap_or(UsageStripItem {
        id: "usage-strip-context",
        text: "上下文 —".to_string(),
        tone: UsageMetricTone::Muted,
    });
    let cost_item = ctx_iter.next().unwrap_or(UsageStripItem {
        id: "usage-strip-cost",
        text: "费用 —".to_string(),
        tone: UsageMetricTone::Muted,
    });
    let ctx_value_text = ctx_item
        .text
        .strip_prefix("上下文 ")
        .unwrap_or(&ctx_item.text)
        .to_string();
    let cost_value_text = cost_item
        .text
        .strip_prefix("费用 ")
        .unwrap_or(&cost_item.text)
        .to_string();
    let cost_tooltip = format!("{}（点击展开 Token 与费用明细）", cost_item.text);

    let quota_bar_color = |tone: UsageMetricTone| match tone {
        UsageMetricTone::Danger => theme.signal_error,
        UsageMetricTone::Caution => theme.signal_pending,
        UsageMetricTone::Muted => theme.signal_success,
        UsageMetricTone::Faint => theme.line_strong,
    };
    let ctx_bar_color = |tone: UsageMetricTone| match tone {
        UsageMetricTone::Danger => theme.signal_error,
        UsageMetricTone::Caution => theme.signal_pending,
        UsageMetricTone::Muted => theme.signal_running,
        UsageMetricTone::Faint => theme.line_strong,
    };
    let meter_value_color = |tone: UsageMetricTone| match tone {
        UsageMetricTone::Caution => theme.signal_pending_ink,
        UsageMetricTone::Danger => theme.signal_error_ink,
        UsageMetricTone::Faint => theme.text_faint,
        UsageMetricTone::Muted => theme.text,
    };

    div()
        .id("composer-usage-metrics-bar")
        .w_full()
        .h(px(COMPOSER_USAGE_BAR_HEIGHT))
        .flex_shrink_0()
        .px(px(8.))
        .border_t_1()
        .border_color(theme.line)
        .bg(theme.inset.opacity(0.65))
        .flex()
        .items_center()
        .justify_between()
        .gap(px(6.))
        .child(
            div()
                .flex_1()
                .min_w(px(0.))
                .flex()
                .items_center()
                .gap(px(2.))
                .overflow_hidden()
                .when_some(quota_item, |row, item| {
                    let tip = quota_tooltip
                        .clone()
                        .unwrap_or_else(|| format!("{}（点击展开账户额度）", item.text));
                    let value_text = item
                        .text
                        .strip_prefix("额度 ")
                        .unwrap_or(&item.text)
                        .to_string();
                    let bar_ratio = quota_remaining_permille
                        .filter(|_| show_mini_bars)
                        .map(|pm| f32::from(pm) / 1000.0);
                    let bar_col = quota_bar_color(item.tone);
                    let val_col = meter_value_color(item.tone);
                    row.child(
                        div()
                            .id("btn-composer-usage-quota-toggle")
                            .h(px(30.))
                            .flex_shrink_0()
                            .px(px(8.))
                            .rounded(theme.r_control)
                            .when(quota_open, |el| el.bg(theme.active))
                            .cursor_pointer()
                            .hover(|s| s.bg(theme.hover))
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
                            .capture_any_mouse_down(cx.listener(
                                |this, event: &MouseDownEvent, window, cx| {
                                    if event.button == MouseButton::Left
                                        && !window.has_active_prompt()
                                    {
                                        this.toggle_usage_popover(UsagePopoverKind::Quota, cx);
                                        this.on_quota_popover_toggled(cx);
                                        cx.stop_propagation();
                                    }
                                },
                            ))
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .text_size(theme.fonts.meta())
                                    .text_color(theme.text_muted)
                                    .whitespace_nowrap()
                                    .child("额度"),
                            )
                            .when_some(bar_ratio, |el, ratio| {
                                el.child(mini_meter_bar(theme, ratio, bar_col))
                            })
                            .child(
                                div()
                                    .id(SharedString::from(item.id))
                                    .flex_shrink_0()
                                    .font_features(theme.tabular_nums())
                                    .text_size(theme.fonts.meta())
                                    .text_color(val_col)
                                    .whitespace_nowrap()
                                    .child(value_text),
                            )
                            .when(show_chevron, |el| {
                                el.child(
                                    div()
                                        .flex_shrink_0()
                                        .text_size(theme.fonts.meta())
                                        .text_color(if quota_open {
                                            theme.text_muted
                                        } else {
                                            theme.text_faint
                                        })
                                        .child(if quota_open { "▴" } else { "▾" }),
                                )
                            }),
                    )
                })
                .child({
                    let bar_ratio = context_usage_permille
                        .filter(|_| show_mini_bars)
                        .map(|pm| f32::from(pm) / 1000.0);
                    let bar_col = ctx_bar_color(ctx_item.tone);
                    let val_col = meter_value_color(ctx_item.tone);
                    div()
                        .id("btn-composer-usage-context-toggle")
                        .h(px(30.))
                        .min_w(px(0.))
                        .px(px(8.))
                        .rounded(theme.r_control)
                        .when(context_open, |el| el.bg(theme.active))
                        .cursor_pointer()
                        .hover(|s| s.bg(theme.hover))
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .overflow_hidden()
                        .tooltip(move |window, cx| {
                            Tooltip::new(context_tooltip.clone()).build(window, cx)
                        })
                        .capture_any_mouse_down(cx.listener(
                            |this, event: &MouseDownEvent, window, cx| {
                                if event.button == MouseButton::Left && !window.has_active_prompt()
                                {
                                    this.toggle_usage_popover(UsagePopoverKind::Context, cx);
                                    cx.stop_propagation();
                                }
                            },
                        ))
                        .child(
                            div()
                                .flex_shrink_0()
                                .text_size(theme.fonts.meta())
                                .text_color(theme.text_muted)
                                .whitespace_nowrap()
                                .child("上下文"),
                        )
                        .when_some(bar_ratio, |el, ratio| {
                            el.child(mini_meter_bar(theme, ratio, bar_col))
                        })
                        .child(
                            div()
                                .id(SharedString::from(ctx_item.id))
                                .min_w(px(0.))
                                .font_features(theme.tabular_nums())
                                .text_size(theme.fonts.meta())
                                .text_color(val_col)
                                .truncate()
                                .child(ctx_value_text),
                        )
                        .when(show_chevron, |row| {
                            row.child(
                                div()
                                    .flex_shrink_0()
                                    .text_size(theme.fonts.meta())
                                    .text_color(if context_open {
                                        theme.text_muted
                                    } else {
                                        theme.text_faint
                                    })
                                    .child(if context_open { "▴" } else { "▾" }),
                            )
                        })
                })
                .when(show_cost_meter, |row| {
                    let val_col = meter_value_color(cost_item.tone);
                    row.child(
                        div()
                            .id("btn-composer-usage-cost-toggle")
                            .h(px(30.))
                            .flex_shrink_0()
                            .px(px(8.))
                            .rounded(theme.r_control)
                            .when(context_open, |el| el.bg(theme.active))
                            .cursor_pointer()
                            .hover(|s| s.bg(theme.hover))
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .tooltip(move |window, cx| {
                                Tooltip::new(cost_tooltip.clone()).build(window, cx)
                            })
                            .capture_any_mouse_down(cx.listener(
                                |this, event: &MouseDownEvent, window, cx| {
                                    if event.button == MouseButton::Left
                                        && !window.has_active_prompt()
                                    {
                                        this.toggle_usage_popover(UsagePopoverKind::Context, cx);
                                        cx.stop_propagation();
                                    }
                                },
                            ))
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .text_size(theme.fonts.meta())
                                    .text_color(theme.text_muted)
                                    .whitespace_nowrap()
                                    .child("费用"),
                            )
                            .child(
                                div()
                                    .id(SharedString::from(cost_item.id))
                                    .flex_shrink_0()
                                    .font_features(theme.tabular_nums())
                                    .text_size(theme.fonts.meta())
                                    .text_color(val_col)
                                    .whitespace_nowrap()
                                    .child(cost_value_text),
                            ),
                    )
                }),
        )
        .when(show_long_session_controls, |bar| {
            let ls_enabled = long_session.enabled;
            let ls_active = long_session.is_active_maintenance();
            let ls_status_text = long_session.status_label();
            let ls_status_color = if !ls_enabled {
                theme.text_faint
            } else if ls_active {
                theme.signal_pending_ink
            } else {
                theme.signal_success_ink
            };
            let toggle_tip = if ls_enabled {
                "当前会话已开启超长会话自动保养（点击关闭，不影响其他会话）"
            } else {
                "当前会话未开启超长会话自动保养（点击仅对本会话开启，默认关闭）"
            };
            bar.child(
                div()
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .gap(px(2.))
                    .child(
                        div()
                            .id("btn-composer-usage-long-session-toggle")
                            .h(px(30.))
                            .flex_shrink_0()
                            .px(px(6.))
                            .rounded(theme.r_control)
                            .cursor_pointer()
                            .hover(|s| s.bg(theme.hover))
                            .active(|s| s.bg(theme.active))
                            .flex()
                            .items_center()
                            .gap(px(5.))
                            .tooltip(move |window, cx| {
                                Tooltip::new(toggle_tip).build(window, cx)
                            })
                            .capture_any_mouse_down(cx.listener(
                                |this, event: &MouseDownEvent, window, cx| {
                                    if event.button == MouseButton::Left
                                        && !window.has_active_prompt()
                                    {
                                        this.toggle_active_thread_long_session(cx);
                                        cx.stop_propagation();
                                    }
                                },
                            ))
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .text_size(px(theme.typo.caption_size))
                                    .text_color(theme.text_muted)
                                    .whitespace_nowrap()
                                    .child("保养"),
                            )
                            .child(mini_long_session_switch(theme, ls_enabled, ls_active))
                            .child(
                                div()
                                    .id("usage-strip-long-session-status")
                                    .flex_shrink_0()
                                    .text_size(px(theme.typo.caption_size))
                                    .text_color(ls_status_color)
                                    .whitespace_nowrap()
                                    .child(ls_status_text),
                            ),
                    )
                    .child(
                        div()
                            .id("btn-composer-usage-long-session-help")
                            .size(px(26.))
                            .flex_shrink_0()
                            .rounded(theme.r_control)
                            .when(long_session_help_open, |el| el.bg(theme.active))
                            .cursor_pointer()
                            .hover(|s| s.bg(theme.hover))
                            .active(|s| s.bg(theme.active))
                            .flex()
                            .items_center()
                            .justify_center()
                            .tooltip(|window, cx| {
                                Tooltip::new("了解超长会话自动保养原理").build(window, cx)
                            })
                            .capture_any_mouse_down(cx.listener(
                                |this, event: &MouseDownEvent, window, cx| {
                                    if event.button == MouseButton::Left
                                        && !window.has_active_prompt()
                                    {
                                        this.toggle_usage_popover(
                                            UsagePopoverKind::LongSessionHelp,
                                            cx,
                                        );
                                        cx.stop_propagation();
                                    }
                                },
                            ))
                            .child(
                                svg()
                                    .path(IconName::Info.path())
                                    .size(px(14.))
                                    .flex_shrink_0()
                                    .text_color(if long_session_help_open {
                                        theme.text
                                    } else {
                                        theme.text_muted
                                    }),
                            ),
                    ),
            )
        })
}

fn detail_section_heading(theme: &GpuiTheme, title: &'static str) -> impl IntoElement {
    div()
        .pt(px(6.))
        .pb(px(2.))
        .text_size(theme.fonts.meta())
        .font_weight(gpui::FontWeight::SEMIBOLD)
        .text_color(theme.text_faint)
        .child(title)
}

fn detail_row(theme: &GpuiTheme, label: impl Into<String>, value: impl Into<String>) -> impl IntoElement {
    div()
        .w_full()
        .py(px(2.))
        .flex()
        .items_center()
        .justify_between()
        .gap(px(12.))
        .child(
            div()
                .flex_shrink_0()
                .text_size(theme.fonts.caption())
                .text_color(theme.text_muted)
                .child(label.into()),
        )
        .child(
            div()
                .min_w(px(0.))
                .text_size(theme.fonts.caption())
                .text_color(theme.text)
                .truncate()
                .child(value.into()),
        )
}

fn progress_bar(theme: &GpuiTheme, fill_ratio: f32, tone: UsageMetricTone) -> impl IntoElement {
    progress_bar_with_snap(theme, fill_ratio, tone, None)
}

fn progress_bar_with_snap(
    theme: &GpuiTheme,
    fill_ratio: f32,
    tone: UsageMetricTone,
    snap_frame: Option<QuotaSnapFrame>,
) -> impl IntoElement {
    let displayed_ratio = snap_frame
        .as_ref()
        .map_or(fill_ratio, |frame| frame.displayed_pct / 100.0)
        .clamp(0.0, 1.0);
    let particles = snap_frame
        .map(|frame| frame.particles)
        .filter(|list| !list.is_empty());
    let gold_hex = lerp_rgb_hex(theme.palette.brand, 0xf5b342, 0.72);
    let ember_hex = lerp_rgb_hex(0xf97316, 0xef4444, 0.35);
    let ash_hex = theme.palette.text_faint;

    div()
        .relative()
        .w_full()
        .h(px(4.))
        .my(px(3.))
        .child(
            div()
                .w_full()
                .h_full()
                .rounded(px(2.))
                .bg(theme.inset)
                .overflow_hidden()
                .child(
                    div()
                        .h_full()
                        .w(gpui::relative(displayed_ratio))
                        .rounded(px(2.))
                        .bg(bar_fill_color(theme, tone)),
                ),
        )
        .when_some(particles, |bar, particles| {
            bar.child(
                div()
                    .absolute()
                    .left_0()
                    .right_0()
                    .top(px(-8.))
                    .bottom(px(-8.))
                    .child(
                        canvas(
                            |_, _, _| {},
                            move |bounds: Bounds<Pixels>, _, window: &mut Window, _| {
                                let x0 = f32::from(bounds.origin.x);
                                let y_center = f32::from(bounds.origin.y)
                                    + f32::from(bounds.size.height) * 0.5;
                                let w = f32::from(bounds.size.width);
                                if w <= 2.0 {
                                    return;
                                }
                                for p in &particles {
                                    let px_x = x0 + p.x_ratio * w - p.size_px * 0.5;
                                    let px_y = y_center + p.y_offset_px - p.size_px * 0.5;
                                    let color = quota_snap_particle_color(
                                        gold_hex, ember_hex, ash_hex, p.life, p.alpha,
                                    );
                                    let mut quad = fill(
                                        Bounds::new(
                                            point(px(px_x), px(px_y)),
                                            size(px(p.size_px), px(p.size_px)),
                                        ),
                                        color,
                                    );
                                    quad.corner_radii = Corners::all(px(p.size_px * 0.45));
                                    window.paint_quad(quad);
                                }
                            },
                        )
                        .size_full(),
                    ),
            )
        })
}

fn render_quota_backcalc_badge(
    theme: &GpuiTheme,
    badge_id: String,
    estimate: Option<QuotaBackcalcEstimate>,
) -> impl IntoElement {
    let base = div()
        .id(SharedString::from(badge_id))
        .flex_shrink_0()
        .whitespace_nowrap()
        .text_size(theme.fonts.meta());
    match estimate {
        Some(est) => {
            let tip = est.tooltip_text;
            base.text_color(theme.text_muted)
                .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
                .child(est.short_label)
        }
        None => base.text_color(theme.text_faint).child("反推待采样"),
    }
}

fn render_quota_bucket_card(
    theme: &GpuiTheme,
    bucket: &QuotaBucket,
    card_index: usize,
    is_leading: bool,
    snap_elapsed_secs: Option<f32>,
    sample: Option<QuotaWindowUsageSample>,
) -> impl IntoElement {
    let group_label = bucket
        .localized_group_name()
        .unwrap_or_else(|| "默认分组".to_string());
    let title = format!("{} · {}", group_label, bucket.window_display_label());
    let value = format!(
        "剩余 {}%（已用 {}%）",
        bucket.remaining_percent, bucket.used_percent
    );
    let reset_text = format!("重置：{}", format_reset_time_display(bucket.reset_time.as_deref()));
    let tone = quota_tone(bucket.used_percent);
    let remaining_pct = (bucket.remaining_permille as f32) / 10.0;
    let cache_key = agy_quota_backcalc_key(bucket);
    let snap_frame = snap_elapsed_secs
        .map(|elapsed| compute_quota_snap_state(remaining_pct, elapsed, quota_snap_seed(&cache_key)));
    let backcalc = sample.and_then(|s| {
        estimate_quota_backcalc(
            f64::from(bucket.used_percent),
            f64::from(bucket.remaining_percent),
            s.cost_usd(),
            s.tokens,
        )
    });

    div()
        .w_full()
        .p(px(8.))
        .rounded(theme.r_control)
        .bg(if is_leading {
            theme.inset
        } else {
            gpui::transparent_black()
        })
        .border_1()
        .border_color(if is_leading {
            theme.line_strong
        } else {
            theme.line
        })
        .flex()
        .flex_col()
        .gap(px(2.))
        .child(
            div()
                .w_full()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(8.))
                .child(
                    div()
                        .min_w(px(0.))
                        .text_size(theme.fonts.caption())
                        .font_weight(if is_leading {
                            gpui::FontWeight::SEMIBOLD
                        } else {
                            gpui::FontWeight::NORMAL
                        })
                        .text_color(theme.text)
                        .truncate()
                        .child(title),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .text_size(theme.fonts.caption())
                        .text_color(tone_color(theme, tone))
                        .child(value),
                ),
        )
        .child(progress_bar_with_snap(
            theme,
            (bucket.remaining_permille as f32) / 1000.0,
            tone,
            snap_frame,
        ))
        .child(
            div()
                .w_full()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(8.))
                .child(
                    div()
                        .min_w(px(0.))
                        .truncate()
                        .text_size(theme.fonts.meta())
                        .text_color(theme.text_faint)
                        .child(reset_text),
                )
                .child(render_quota_backcalc_badge(
                    theme,
                    format!("quota-backcalc-agy-{card_index}"),
                    backcalc,
                )),
        )
}

/// Renders the floating account-quota or context/session-metrics detail popover above the composer
/// card (`WO-010`). Clicking anywhere outside the popover closes it immediately via
/// `on_mouse_down_out`; clicking inside (including scroll or the in-popover refresh button) keeps
/// it open.
pub fn render_usage_metrics_popover(
    theme: &GpuiTheme,
    state: &ComposerUsageMetricsState,
    kind: UsagePopoverKind,
    host_width: f32,
    max_height: f32,
    _window: &Window,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    let (popover_w, popover_max_h) = compute_usage_popover_bounds(kind, host_width, max_height);
    let popover_id = match kind {
        UsagePopoverKind::Quota => "composer-usage-quota-popover",
        UsagePopoverKind::Context => "composer-usage-context-popover",
        UsagePopoverKind::LongSessionHelp => "composer-usage-long-session-help-popover",
    };

    let mut card = div()
        .id(popover_id)
        .absolute()
        .bottom_full()
        .when(kind == UsagePopoverKind::LongSessionHelp, |el| el.right_0())
        .when(kind != UsagePopoverKind::LongSessionHelp, |el| el.left_0())
        .mb(px(6.))
        .occlude()
        .w(px(popover_w))
        .max_h(px(popover_max_h))
        .overflow_y_scroll()
        .p(px(12.))
        .rounded(theme.r_shell)
        .bg(theme.floating)
        .border_1()
        .border_color(theme.line_strong)
        .shadow(theme.sh_floating.clone())
        .flex()
        .flex_col()
        .gap(px(4.))
        .on_mouse_down(MouseButton::Left, |_, _, cx| {
            cx.stop_propagation();
        })
        .on_mouse_down_out(cx.listener(|this, _: &MouseDownEvent, _, cx| {
            this.dismiss_usage_popover(cx);
        }));

    card = match kind {
        UsagePopoverKind::Quota => card.child(render_quota_popover_body(theme, state, cx)),
        UsagePopoverKind::Context => card.child(render_context_popover_body(theme, state)),
        UsagePopoverKind::LongSessionHelp => {
            let long_session = cx
                .try_global::<ComposerLongSessionState>()
                .cloned()
                .unwrap_or_default();
            card.child(render_long_session_help_popover_body(
                theme,
                &long_session,
                cx,
            ))
        }
    };

    card
}

fn render_codex_quota_window_card(
    theme: &GpuiTheme,
    role_key: &'static str,
    role_label: &'static str,
    window: &CodexRateLimitWindow,
    is_leading: bool,
    snap_elapsed_secs: Option<f32>,
    sample: Option<QuotaWindowUsageSample>,
) -> impl IntoElement {
    let window_label = codex_window_display_label(window.window_duration_mins, role_label);
    let title = if window_label == role_label {
        window_label
    } else {
        format!("{role_label} · {window_label}")
    };
    let (value, fill_ratio, tone, backcalc) = match (
        codex_window_remaining_percent(window),
        window.used_percent,
    ) {
        (Some(rem), Some(used)) => {
            let used_clamped = used.min(100);
            let estimate = sample.and_then(|s| {
                estimate_quota_backcalc(
                    f64::from(used_clamped),
                    f64::from(rem),
                    s.cost_usd(),
                    s.tokens,
                )
            });
            (
                format!("剩余 {rem}%（已用 {used_clamped}%）"),
                Some((rem as f32) / 100.0),
                quota_tone(used),
                estimate,
            )
        }
        _ => ("未知".to_string(), None, UsageMetricTone::Muted, None),
    };
    let reset_text = format!(
        "重置：{}",
        format_codex_reset_time_display(window.resets_at)
    );
    let cache_key = codex_quota_backcalc_key(role_key);
    let snap_frame = fill_ratio.and_then(|ratio| {
        snap_elapsed_secs.map(|elapsed| {
            compute_quota_snap_state(ratio * 100.0, elapsed, quota_snap_seed(&cache_key))
        })
    });

    div()
        .w_full()
        .p(px(8.))
        .rounded(theme.r_control)
        .bg(if is_leading {
            theme.inset
        } else {
            gpui::transparent_black()
        })
        .border_1()
        .border_color(if is_leading {
            theme.line_strong
        } else {
            theme.line
        })
        .flex()
        .flex_col()
        .gap(px(2.))
        .child(
            div()
                .w_full()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(8.))
                .child(
                    div()
                        .min_w(px(0.))
                        .text_size(theme.fonts.caption())
                        .font_weight(if is_leading {
                            gpui::FontWeight::SEMIBOLD
                        } else {
                            gpui::FontWeight::NORMAL
                        })
                        .text_color(theme.text)
                        .truncate()
                        .child(title),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .text_size(theme.fonts.caption())
                        .text_color(tone_color(theme, tone))
                        .child(value),
                ),
        )
        .when_some(fill_ratio, |card, ratio| {
            card.child(progress_bar_with_snap(theme, ratio, tone, snap_frame))
        })
        .child(
            div()
                .w_full()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(8.))
                .child(
                    div()
                        .min_w(px(0.))
                        .truncate()
                        .text_size(theme.fonts.meta())
                        .text_color(theme.text_faint)
                        .child(reset_text),
                )
                .child(render_quota_backcalc_badge(
                    theme,
                    format!("quota-backcalc-codex-{role_key}"),
                    backcalc,
                )),
        )
}

/// Renders the dedicated account quota popover body dynamically for the active local Harness
/// (`agy` or `Codex`, strictly without context/performance/cache/cost details).
fn render_quota_popover_body(
    theme: &GpuiTheme,
    state: &ComposerUsageMetricsState,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    let ordered_buckets: Vec<QuotaBucket> = state
        .agy_quota
        .as_ref()
        .map(|snap| {
            snap.ordered_buckets_for_model(state.model_id.as_deref())
                .into_iter()
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    let codex_rate_limits = cx
        .try_global::<ComposerCodexRateLimitsState>()
        .and_then(|st| st.snapshot.clone());
    let (snap_elapsed_secs, backcalc_samples) = cx
        .try_global::<ComposerQuotaVisualState>()
        .map(|st| (st.snap_elapsed_secs, st.backcalc_samples.clone()))
        .unwrap_or_default();
    let is_agy_local = state.supports_agy_quota();
    let is_codex_local = state.supports_codex_quota();
    let refreshing = state.agy_quota_refreshing;
    let quota_error = state.agy_quota_error.clone();
    let codex_snap = is_codex_local
        .then_some(codex_rate_limits.as_ref())
        .flatten();
    let codex_plan = codex_snap
        .and_then(|s| s.plan_type.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let codex_reached = codex_snap
        .and_then(|s| s.rate_limit_reached_type.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let codex_primary = codex_snap.and_then(|s| s.primary.clone());
    let codex_secondary = codex_snap.and_then(|s| s.secondary.clone());
    let has_codex_windows = codex_primary.is_some() || codex_secondary.is_some();

    div()
        .w_full()
        .flex()
        .flex_col()
        .gap(px(6.))
        .child(
            div()
                .w_full()
                .pb(px(4.))
                .border_b_1()
                .border_color(theme.line)
                .flex()
                .items_center()
                .justify_between()
                .gap(px(8.))
                .child(
                    div()
                        .text_size(theme.fonts.ui_sm())
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(theme.text)
                        .child(usage_popover_title_for_harness(
                            UsagePopoverKind::Quota,
                            state.harness,
                        )),
                )
                .when(is_agy_local, |hdr| {
                    hdr.child(
                        div()
                            .id("btn-popover-refresh-agy-quota")
                            .px(px(8.))
                            .py(px(2.))
                            .rounded(theme.r_control)
                            .bg(theme.inset)
                            .border_1()
                            .border_color(theme.line)
                            .text_size(theme.fonts.meta())
                            .text_color(if refreshing {
                                theme.text_faint
                            } else {
                                theme.text
                            })
                            .when(!refreshing, |btn| {
                                btn.cursor_pointer()
                                    .hover(|s| s.bg(theme.hover))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.refresh_agy_quota(true, cx);
                                        this.trigger_quota_backcalc_refresh(true, cx);
                                    }))
                            })
                            .child(if refreshing { "刷新中…" } else { "刷新额度" }),
                    )
                })
                .when_some(codex_plan, |hdr, plan| {
                    hdr.child(
                        div()
                            .px(px(8.))
                            .py(px(2.))
                            .rounded(theme.r_control)
                            .bg(theme.inset)
                            .border_1()
                            .border_color(theme.line)
                            .text_size(theme.fonts.meta())
                            .text_color(theme.text_muted)
                            .child(format!("方案：{plan}")),
                    )
                }),
        )
        .when(!is_agy_local && !is_codex_local, |col| {
            col.child(
                div()
                    .text_size(theme.fonts.caption())
                    .text_color(theme.text_muted)
                    .child(format!(
                        "当前引擎（{}）暂未提供账户额度查询",
                        state.harness.label()
                    )),
            )
        })
        .when(is_codex_local, |col| {
            col.when_some(codex_reached, |col, reached| {
                col.child(
                    div()
                        .p(px(6.))
                        .rounded(theme.r_control)
                        .bg(theme.signal_error.opacity(0.14))
                        .text_size(theme.fonts.meta())
                        .text_color(theme.signal_error_ink)
                        .child(format!("当前已触发额度限制：{reached}")),
                )
            })
            .when(has_codex_windows, |col| {
                let has_primary = codex_primary.is_some();
                let primary_sample = backcalc_samples
                    .get(&codex_quota_backcalc_key("primary"))
                    .copied();
                let secondary_sample = backcalc_samples
                    .get(&codex_quota_backcalc_key("secondary"))
                    .copied();
                col.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(6.))
                        .when_some(codex_primary, |list, win| {
                            list.child(render_codex_quota_window_card(
                                theme,
                                "primary",
                                "主窗口",
                                &win,
                                true,
                                snap_elapsed_secs,
                                primary_sample,
                            ))
                        })
                        .when_some(codex_secondary, |list, win| {
                            list.child(render_codex_quota_window_card(
                                theme,
                                "secondary",
                                "副窗口",
                                &win,
                                !has_primary,
                                snap_elapsed_secs,
                                secondary_sample,
                            ))
                        }),
                )
            })
            .when(!has_codex_windows, |col| {
                col.child(
                    div()
                        .text_size(theme.fonts.caption())
                        .text_color(theme.text_muted)
                        .child("尚未收到 Codex 窗口额度快照，发送消息后将自动同步"),
                )
            })
        })
        .when(is_agy_local && !ordered_buckets.is_empty(), |col| {
            col.child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(6.))
                    .children(ordered_buckets.iter().enumerate().map(|(i, bucket)| {
                        let sample = backcalc_samples
                            .get(&agy_quota_backcalc_key(bucket))
                            .copied();
                        render_quota_bucket_card(
                            theme,
                            bucket,
                            i,
                            i == 0,
                            snap_elapsed_secs,
                            sample,
                        )
                    })),
            )
        })
        .when(is_agy_local && ordered_buckets.is_empty() && refreshing, |col| {
            col.child(
                div()
                    .text_size(theme.fonts.caption())
                    .text_color(theme.text_muted)
                    .child("正在通过 agy --print=/usage 查询账户额度…"),
            )
        })
        .when(
            is_agy_local && ordered_buckets.is_empty() && !refreshing && quota_error.is_none(),
            |col| {
                col.child(
                    div()
                        .text_size(theme.fonts.caption())
                        .text_color(theme.text_muted)
                        .child("尚未获取额度数据，可点击右上角「刷新额度」立即查询"),
                )
            },
        )
        .when_some(
            is_agy_local.then_some(quota_error).flatten(),
            |col, err| {
                col.child(
                    div()
                        .p(px(6.))
                        .rounded(theme.r_control)
                        .bg(theme.signal_pending.opacity(0.14))
                        .text_size(theme.fonts.meta())
                        .text_color(theme.signal_pending_ink)
                        .child(format!("额度查询异常：{err}")),
                )
            },
        )
}

/// Renders the dedicated context/performance/cache/token-cost detail popover body (strictly
/// without account quota cards).
fn render_context_popover_body(
    theme: &GpuiTheme,
    state: &ComposerUsageMetricsState,
) -> impl IntoElement {
    let usage = state.usage.as_ref();

    // Context metrics
    let ctx_used = usage
        .and_then(|u| u.context_used_tokens)
        .or(state.turn_metrics.context_used_tokens);
    let ctx_window = usage
        .and_then(|u| u.context_window_tokens)
        .or(state.turn_metrics.context_window_tokens)
        .filter(|&w| w > 0);
    let ctx_permille = usage
        .and_then(|u| u.context_usage_permille)
        .or_else(|| match (ctx_used, ctx_window) {
            (Some(u), Some(w)) => SessionUsageSnapshot::ratio_permille(u, w),
            _ => None,
        });
    let ctx_value = match (ctx_used, ctx_window, ctx_permille) {
        (Some(u), Some(w), Some(pm)) => format!(
            "{} / {} ({})",
            format_compact_tokens(u),
            format_compact_tokens(w),
            format_permille_percent(pm)
        ),
        (Some(u), None, _) => format!("{} / 未知", format_compact_tokens(u)),
        _ => "未知".to_string(),
    };

    // Performance metrics
    let ttft_value = match (
        usage.and_then(|u| u.latest_request_ttft_ms),
        usage.and_then(|u| u.ttft_ms),
    ) {
        (Some(native), Some(turn)) if native != turn => format!(
            "{}（本回合 {}）",
            format_duration_ms(native),
            format_duration_ms(turn)
        ),
        (Some(ms), _) | (_, Some(ms)) => format_duration_ms(ms),
        (None, None) => "未知".to_string(),
    };
    let speed_value = match (
        usage.and_then(|u| u.output_tokens_per_sec_x10),
        usage.and_then(|u| u.session_output_tokens_per_sec_x10),
    ) {
        (Some(cur), Some(avg)) if cur != avg => {
            format!("{}（会话均速 {}）", format_speed_x10(cur), format_speed_x10(avg))
        }
        (Some(sp), _) | (_, Some(sp)) => format_speed_x10(sp),
        (None, None) => "未知".to_string(),
    };
    let duration_value = usage
        .and_then(|u| u.turn_duration_ms)
        .or_else(|| state.turn_metrics.elapsed_secs.map(|s| s.saturating_mul(1000)))
        .map(format_duration_ms)
        .unwrap_or_else(|| "未知".to_string());

    // Cache metrics
    let cache_hit_value = match (
        usage.and_then(|u| u.latest_cache_hit_permille),
        usage.and_then(|u| u.session_cache_hit_permille),
    ) {
        (Some(latest), Some(sess)) if latest != sess => format!(
            "最近 {} · 累计 {}",
            format_permille_percent(latest),
            format_permille_percent(sess)
        ),
        (Some(pm), _) | (_, Some(pm)) => format_permille_percent(pm),
        (None, None) => "未知".to_string(),
    };
    let cache_tokens_value = match (
        usage.and_then(|u| u.cached_read_tokens),
        usage.and_then(|u| u.cached_write_tokens),
    ) {
        (Some(r), Some(w)) => format!(
            "读 {} / 写 {}",
            format_compact_tokens(r),
            format_compact_tokens(w)
        ),
        (Some(r), None) => format!("读 {} / 写 未知", format_compact_tokens(r)),
        (None, Some(w)) => format!("读 未知 / 写 {}", format_compact_tokens(w)),
        (None, None) => "未知".to_string(),
    };

    // Token breakdown & Cost
    let in_out_value = match (
        usage.and_then(|u| u.input_tokens),
        usage.and_then(|u| u.output_tokens),
    ) {
        (Some(i), Some(o)) => {
            let reason_suffix = usage
                .and_then(|u| u.reasoning_output_tokens)
                .filter(|&r| r > 0)
                .map(|r| format!("（含思考 {}）", format_compact_tokens(r)))
                .unwrap_or_default();
            format!(
                "{} / {}{}",
                format_compact_tokens(i),
                format_compact_tokens(o),
                reason_suffix
            )
        }
        (Some(i), None) => format!("{} / 未知", format_compact_tokens(i)),
        (None, Some(o)) => format!("未知 / {}", format_compact_tokens(o)),
        (None, None) => "未知".to_string(),
    };
    let total_tokens_value = usage
        .and_then(|u| u.total_tokens)
        .map(format_compact_tokens)
        .unwrap_or_else(|| "未知".to_string());
    let has_unpriced = usage.is_some_and(|u| !u.unpriced_models.is_empty());
    let cost_total_value = usage
        .and_then(|u| u.estimated_cost_micros)
        .map(|m| format_cost_micros(m, has_unpriced))
        .unwrap_or_else(|| "未知".to_string());
    let cost_breakdown_value = usage.and_then(|u| {
        u.estimated_cost_micros?;
        let mut parts = Vec::new();
        if let Some(m) = u.input_cost_micros {
            parts.push(format!("输入 {}", format_cost_micros(m, false)));
        }
        if let Some(m) = u.cache_read_cost_micros.filter(|&v| v > 0) {
            parts.push(format!("缓存读 {}", format_cost_micros(m, false)));
        }
        if let Some(m) = u.cache_write_cost_micros.filter(|&v| v > 0) {
            parts.push(format!("缓存写 {}", format_cost_micros(m, false)));
        }
        if let Some(m) = u.output_cost_micros {
            parts.push(format!("输出 {}", format_cost_micros(m, false)));
        }
        (!parts.is_empty()).then(|| parts.join(" · "))
    });
    let unpriced_note = usage
        .filter(|u| !u.unpriced_models.is_empty())
        .map(|u| format!("未定价模型（未计入总价）：{}", u.unpriced_models.join(", ")));
    let provenance_note = {
        let mut parts = Vec::new();
        if let Some(src) = usage.and_then(|u| u.data_source.as_deref()) {
            parts.push(format!("采集：{src}"));
        }
        if let Some(pricing) = usage.and_then(|u| u.pricing_table_source.as_deref()) {
            parts.push(format!("定价：{pricing}"));
        }
        if let Some(model) = usage
            .and_then(|u| u.last_model_id.as_deref())
            .or(state.model_id.as_deref())
        {
            parts.push(format!("模型：{model}"));
        }
        (!parts.is_empty()).then(|| parts.join(" · "))
    };

    div()
        .w_full()
        .flex()
        .flex_col()
        .gap(px(4.))
        // Header row
        .child(
            div()
                .w_full()
                .pb(px(4.))
                .border_b_1()
                .border_color(theme.line)
                .flex()
                .items_center()
                .justify_between()
                .gap(px(8.))
                .child(
                    div()
                        .text_size(theme.fonts.ui_sm())
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(theme.text)
                        .child(usage_popover_title(UsagePopoverKind::Context)),
                ),
        )
        // 1. Context window section
        .child(detail_section_heading(theme, "上下文用量"))
        .child(detail_row(theme, "已用 / 上限", ctx_value))
        .when_some(ctx_permille, |col, pm| {
            col.child(progress_bar(
                theme,
                (pm as f32) / 1000.0,
                context_tone(Some(pm)),
            ))
        })
        // 2. Performance section
        .child(detail_section_heading(theme, "性能指标"))
        .child(detail_row(theme, "首字延迟 (TTFT)", ttft_value))
        .child(detail_row(theme, "输出速率", speed_value))
        .child(detail_row(theme, "回合耗时", duration_value))
        // 3. Cache section
        .child(detail_section_heading(theme, "缓存指标"))
        .child(detail_row(theme, "缓存命中率", cache_hit_value))
        .child(detail_row(theme, "缓存读 / 写", cache_tokens_value))
        // 4. Tokens & Cost section
        .child(detail_section_heading(theme, "Token 与费用估算"))
        .child(detail_row(theme, "输入 / 输出", in_out_value))
        .child(detail_row(theme, "累计总 Token", total_tokens_value))
        .child(detail_row(theme, "估算费用 (USD)", cost_total_value))
        .when_some(cost_breakdown_value, |col, breakdown| {
            col.child(
                div()
                    .text_size(theme.fonts.meta())
                    .text_color(theme.text_faint)
                    .child(breakdown),
            )
        })
        .when_some(unpriced_note, |col, note| {
            col.child(
                div()
                    .text_size(theme.fonts.meta())
                    .text_color(theme.signal_pending_ink)
                    .child(note),
            )
        })
        .when_some(provenance_note, |col, note| {
            col.child(
                div()
                    .pt(px(4.))
                    .border_t_1()
                    .border_color(theme.line)
                    .text_size(theme.fonts.meta())
                    .text_color(theme.text_faint)
                    .child(note),
            )
        })
}

fn render_long_session_help_item(
    theme: &GpuiTheme,
    index: &'static str,
    heading: &'static str,
    body: String,
) -> impl IntoElement {
    div()
        .w_full()
        .p(px(8.))
        .rounded(theme.r_control)
        .bg(theme.inset)
        .border_1()
        .border_color(theme.line)
        .flex()
        .items_start()
        .gap(px(8.))
        .child(
            div()
                .size(px(20.))
                .mt(px(1.))
                .flex_shrink_0()
                .rounded_full()
                .bg(theme.active)
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(theme.typo.caption_size))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(theme.text)
                .child(index),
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
                        .text_size(px(theme.typo.caption_size))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(theme.text)
                        .child(heading),
                )
                .child(
                    div()
                        .text_size(px(theme.typo.caption_size))
                        .text_color(theme.text_muted)
                        .child(body),
                ),
        )
}

fn render_long_session_help_popover_body(
    theme: &GpuiTheme,
    state: &ComposerLongSessionState,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    let policy = state.policy.clone().normalized();
    let threshold_pct = policy.compact_threshold_permille / 10;
    let relay_count = policy.seamless_relay_after_compactions;
    let badge_text = if state.enabled {
        match state.phase {
            LongSessionPhase::Draining { .. } => "已开启 · 排空中",
            LongSessionPhase::Compacting { .. } => "已开启 · 压缩中",
            LongSessionPhase::Normal | LongSessionPhase::ReadyForSeamlessRelay { .. } => "已开启",
        }
    } else {
        "未开启"
    };
    let (badge_bg, badge_border, badge_fg) = if !state.enabled {
        (theme.inset, theme.line, theme.text_muted)
    } else if state.is_active_maintenance() {
        (
            theme.signal_pending.opacity(0.14),
            theme.signal_pending.opacity(0.55),
            theme.signal_pending_ink,
        )
    } else {
        (
            theme.signal_success.opacity(0.14),
            theme.signal_success.opacity(0.55),
            theme.signal_success_ink,
        )
    };

    div()
        .w_full()
        .flex()
        .flex_col()
        .gap(px(8.))
        // Header row
        .child(
            div()
                .w_full()
                .pb(px(6.))
                .border_b_1()
                .border_color(theme.line)
                .flex()
                .items_center()
                .justify_between()
                .gap(px(8.))
                .child(
                    div()
                        .min_w(px(0.))
                        .text_size(px(theme.typo.ui_sm_size))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(theme.text)
                        .truncate()
                        .child(usage_popover_title(UsagePopoverKind::LongSessionHelp)),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .px(px(8.))
                        .py(px(2.))
                        .rounded_full()
                        .bg(badge_bg)
                        .border_1()
                        .border_color(badge_border)
                        .text_size(px(theme.typo.caption_size))
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(badge_fg)
                        .whitespace_nowrap()
                        .child(badge_text),
                ),
        )
        // 3 concise plain-language explanations with live policy thresholds
        .child(render_long_session_help_item(
            theme,
            "1",
            "安全点自动压缩",
            format!(
                "上下文达到 {threshold_pct}% 时，先等手头子任务收尾，再通过引擎官方 /compact 自动压缩，并自动带入最新工作区事实摘要（零代理、零封号风险）。"
            ),
        ))
        .child(render_long_session_help_item(
            theme,
            "2",
            "无感换棒",
            format!(
                "累计压缩满 {relay_count} 次后，界面仍显示压缩中，但底层悄悄切换为全新清醒会话，完整保留聊天历史与子会话监听，既防长聊跑偏又大幅省缓存费。"
            ),
        ))
        .child(render_long_session_help_item(
            theme,
            "3",
            "非抢占收件箱",
            "会话忙碌时收到的外部控制消息先入信箱排队，等当前步完成后再有序投递，不半道打断思路。"
                .to_string(),
        ))
        // Footer row with Settings -> Background jump action
        .child(
            div()
                .w_full()
                .pt(px(6.))
                .border_t_1()
                .border_color(theme.line)
                .flex()
                .items_center()
                .justify_between()
                .gap(px(8.))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .text_size(px(theme.typo.caption_size))
                        .text_color(theme.text_muted)
                        .child("全局触发阈值可在 设置 → 后台与托盘 调整"),
                )
                .child(
                    div()
                        .id("btn-long-session-help-open-settings")
                        .flex_shrink_0()
                        .px(px(10.))
                        .h(px(28.))
                        .rounded(theme.r_control)
                        .bg(theme.inset)
                        .border_1()
                        .border_color(theme.line_strong)
                        .cursor_pointer()
                        .hover(|s| s.bg(theme.hover))
                        .active(|s| s.bg(theme.active))
                        .flex()
                        .items_center()
                        .justify_center()
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.dismiss_usage_popover(cx);
                            this.open_settings(
                                Some(crate::settings::SettingsSection::Background),
                                cx,
                            );
                        }))
                        .child(
                            div()
                                .text_size(px(theme.typo.caption_size))
                                .font_weight(gpui::FontWeight::MEDIUM)
                                .text_color(theme.text)
                                .whitespace_nowrap()
                                .child("调整参数"),
                        ),
                ),
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use workbench_core::model::{CostSource, QuotaPeriodKind};

    #[test]
    fn empty_state_renders_honest_dashes_without_fabricating_zeroes() {
        let agy_empty = ComposerUsageMetricsState {
            harness: HarnessKind::Agy,
            model_id: Some("gemini-4-neon-high".into()),
            ..Default::default()
        };
        let summary = build_usage_strip_summary(&agy_empty);
        assert!(agy_empty.supports_agy_quota());
        assert_eq!(summary.quota_item.as_ref().map(|i| i.text.as_str()), Some("额度 —"));
        assert_eq!(
            summary.quota_tooltip_text.as_deref(),
            Some("额度 —（点击展开账户额度）")
        );
        assert_eq!(summary.context_items.len(), 2);
        assert_eq!(summary.context_items[0].text, "上下文 —");
        assert_eq!(summary.context_items[1].text, "费用 —");
        assert!(summary.context_tooltip_text.contains("性能 —"));
        assert!(summary.context_tooltip_text.contains("缓存 —"));
        assert!(summary.context_tooltip_text.contains("点击展开上下文与会话明细"));
        assert_eq!(summary.items.len(), 3);
        assert_eq!(summary.items[0].text, "额度 —");
        assert_eq!(summary.items[1].text, "上下文 —");
        assert_eq!(summary.items[2].text, "费用 —");

        let codex_empty = ComposerUsageMetricsState {
            harness: HarnessKind::Codex,
            ..Default::default()
        };
        let codex_summary = build_usage_strip_summary(&codex_empty);
        assert!(!codex_empty.supports_agy_quota());
        assert!(codex_summary.quota_item.is_none());
        assert!(codex_summary.quota_tooltip_text.is_none());
        assert_eq!(codex_summary.context_items.len(), 2);
        assert_eq!(codex_summary.items.len(), 2);
        assert_eq!(codex_summary.items[0].text, "上下文 —");
        assert_eq!(codex_summary.items[1].text, "费用 —");

        let remote_agy_empty = ComposerUsageMetricsState {
            harness: HarnessKind::Agy,
            is_remote: true,
            ..Default::default()
        };
        assert!(!remote_agy_empty.supports_agy_quota());
        assert!(build_usage_strip_summary(&remote_agy_empty).quota_item.is_none());
    }

    #[test]
    fn reset_countdown_truncates_at_unit_boundaries() {
        for (secs, expected) in [
            (6 * 86_400 + 5 * 3600 + 3599, "6d5h"),
            (2 * 86_400, "2d"),
            (86_400, "1d"),
            (86_399, "23h59m"),
            (4 * 3600 + 12 * 60 + 59, "4h12m"),
            (3 * 3600, "3h"),
            (3600, "1h"),
            (3599, "59m"),
            (25 * 60, "25m"),
            (60, "1m"),
            (59, "即将重置"),
            (0, "即将重置"),
            (-10, "即将重置"),
        ] {
            assert_eq!(format_reset_countdown(secs), expected, "{secs}s");
        }
    }

    #[test]
    fn reset_time_normalizes_fractional_seconds_and_source_offsets() {
        for raw in [
            "2026-12-26T02:44:20Z",
            "2026-12-26T02:44:20.999Z",
            "2026-12-26T10:44:20+08:00",
            "2026-12-25T21:44:20-05:00",
        ] {
            assert_eq!(parse_reset_utc_secs(raw), Some(1_798_253_060), "{raw}");
            assert_eq!(
                format_reset_time_at(Some(raw), 1_797_716_660, Some(8 * 3600)),
                "12-26 10:44 · 6d5h"
            );
        }
    }

    #[test]
    fn reset_time_crosses_year_and_month_without_shifting_countdown() {
        assert_eq!(
            format_reset_time_at(
                Some("2026-12-31T20:30:00Z"),
                1_798_749_000 - 60,
                Some(8 * 3600)
            ),
            "01-01 04:30 · 1m"
        );
        assert_eq!(
            format_reset_time_at(Some("2026-03-01T02:15:00Z"), 1_772_331_300, Some(-5 * 3600)),
            "02-28 21:15 · 即将重置"
        );
    }

    #[test]
    fn reset_time_preserves_invalid_input_and_handles_missing_values() {
        assert_eq!(format_reset_time_display(None), "未知");
        assert_eq!(format_reset_time_display(Some("")), "未知");
        assert_eq!(format_reset_time_display(Some("  ")), "未知");
        for raw in [
            "2026年12月20日T上午04时",
            "2026-12-20T04:41:26时",
            "2026-12-20T04:41:26",
            "2026-12-20T04:41:26.Z",
            "2026-12-20T04:41:26+24:00",
            "2026-02-29T04:41:26Z",
        ] {
            assert_eq!(format_reset_time_display(Some(raw)), raw);
        }
    }

    #[test]
    fn populated_agy_state_formats_all_five_indicators_accurately() {
        let state = ComposerUsageMetricsState {
            harness: HarnessKind::Agy,
            model_id: Some("gemini-4-neon-high".into()),
            is_remote: false,
            turn_metrics: TurnMetrics {
                elapsed_secs: Some(12),
                context_used_tokens: Some(100_000),
                context_window_tokens: Some(1_000_000),
            },
            usage: Some(SessionUsageSnapshot {
                context_used_tokens: Some(100_000),
                context_window_tokens: Some(1_000_000),
                context_usage_permille: Some(100),
                input_tokens: Some(100_000),
                uncached_input_tokens: Some(20_000),
                cached_read_tokens: Some(80_000),
                cached_write_tokens: Some(0),
                output_tokens: Some(1_500),
                reasoning_output_tokens: Some(500),
                total_tokens: Some(101_500),
                latest_cache_hit_permille: Some(800),
                session_cache_hit_permille: Some(800),
                ttft_ms: Some(1_200),
                latest_request_ttft_ms: Some(1_100),
                output_tokens_per_sec_x10: Some(845),
                session_output_tokens_per_sec_x10: Some(845),
                turn_duration_ms: Some(12_000),
                estimated_cost_micros: Some(94_500),
                input_cost_micros: Some(60_000),
                cache_read_cost_micros: Some(12_000),
                cache_write_cost_micros: Some(0),
                output_cost_micros: Some(22_500),
                cost_source: Some(CostSource::PublicPrice),
                pricing_table_source: Some("models-dev.json".into()),
                unpriced_models: Vec::new(),
                request_count: 1,
                last_model_id: Some("gemini-4-neon".into()),
                data_source: Some("agy ACP + 原生轨迹/DB".into()),
            }),
            agy_quota: Some(AgyQuotaSnapshot {
                fetched_at_ms: 1_797_661_156_400,
                description: None,
                source: "agy --print=/usage".into(),
                buckets: vec![
                    QuotaBucket {
                        id: "gemini-5h".into(),
                        group_name: Some("Gemini Models".into()),
                        group_order: 0,
                        window: "5h".into(),
                        period: QuotaPeriodKind::FiveHour,
                        remaining_permille: 240,
                        used_percent: 76,
                        remaining_percent: 24,
                        reset_time: Some("2026-12-20T04:41:26Z".into()),
                        description: None,
                    },
                    QuotaBucket {
                        id: "gemini-weekly".into(),
                        group_name: Some("Gemini Models".into()),
                        group_order: 0,
                        window: "weekly".into(),
                        period: QuotaPeriodKind::Weekly,
                        remaining_permille: 950,
                        used_percent: 5,
                        remaining_percent: 95,
                        reset_time: Some("2026-12-26T02:44:20Z".into()),
                        description: None,
                    },
                ],
            }),
            agy_quota_refreshing: false,
            agy_quota_error: None,
        };

        let summary = build_usage_strip_summary(&state);
        assert_eq!(summary.items.len(), 3);
        assert_eq!(summary.items[0].text, "额度 24% (5h)");
        assert_eq!(summary.items[0].tone, UsageMetricTone::Caution);
        assert_eq!(summary.quota_remaining_permille, Some(240));
        assert_eq!(
            summary.quota_item.as_ref().map(|i| i.text.as_str()),
            Some("额度 24% (5h)")
        );
        assert_eq!(summary.context_items.len(), 2);
        assert_eq!(summary.context_items[0].text, "上下文 10% (100k/1.0M)");
        assert_eq!(summary.context_items[1].text, "费用 $0.095");
        assert_eq!(summary.context_usage_permille, Some(100));
        assert!(
            summary
                .context_tooltip_text
                .contains("首字 1.1s · 84.5 tok/s · 12s")
        );
        assert!(summary.context_tooltip_text.contains("缓存 80%"));
        let reset = Some("2026-12-20T04:41:26Z");
        // The transcript uses the same system zone. A different reference year forces a full date.
        let local = workbench_core::store::format_transcript_timestamp_label(1_797_741_686_000, 0);
        let expected = format!("{} · ", local.strip_prefix("2026-").unwrap());
        assert!(format_reset_time_display(reset).starts_with(expected.as_str()));
        assert_eq!(
            format_reset_time_at(reset, 1_797_741_686 - 25 * 60, None),
            format!("{expected}25m")
        );
        // P1-7 / WO-010: Narrow / short viewport popover bounds must strictly honor viewport limits
        // for both independent popovers.
        let (nw, nh) = compute_usage_popover_bounds(UsagePopoverKind::Context, 240.0, 160.0);
        assert_eq!(nw, 240.0);
        assert_eq!(nh, 160.0);
        let (ww, wh) = compute_usage_popover_bounds(UsagePopoverKind::Context, 720.0, 320.0);
        assert_eq!(ww, 440.0);
        assert_eq!(wh, 320.0);
        assert_eq!(
            compute_usage_popover_bounds(UsagePopoverKind::Quota, 720.0, 320.0),
            (400.0, 320.0)
        );
        assert_eq!(
            compute_usage_popover_bounds(UsagePopoverKind::Quota, 240.0, 160.0),
            (240.0, 160.0)
        );
        assert_eq!(
            compute_usage_popover_bounds(UsagePopoverKind::Context, -10.0, -5.0),
            (0.0, 0.0)
        );
    }

    #[test]
    fn usage_popover_kind_toggle_mutual_exclusion_and_unsupported_session_guard() {
        // Opening Quota from closed state on local agy.
        let m1 = next_menu_after_usage_trigger(None, UsagePopoverKind::Quota, true);
        assert_eq!(m1, Some(ComposerPopupMenu::Usage(UsagePopoverKind::Quota)));
        assert_eq!(
            resolve_active_usage_popover(m1, true),
            Some(UsagePopoverKind::Quota)
        );

        // Switching directly from Quota to Context (mutually exclusive).
        let m2 = next_menu_after_usage_trigger(m1, UsagePopoverKind::Context, true);
        assert_eq!(
            m2,
            Some(ComposerPopupMenu::Usage(UsagePopoverKind::Context))
        );
        assert_eq!(
            resolve_active_usage_popover(m2, true),
            Some(UsagePopoverKind::Context)
        );

        // Switching back from Context to Quota.
        let m3 = next_menu_after_usage_trigger(m2, UsagePopoverKind::Quota, true);
        assert_eq!(m3, Some(ComposerPopupMenu::Usage(UsagePopoverKind::Quota)));

        // Clicking the same active trigger closes cleanly.
        assert_eq!(
            next_menu_after_usage_trigger(m3, UsagePopoverKind::Quota, true),
            None
        );
        assert_eq!(
            next_menu_after_usage_trigger(m2, UsagePopoverKind::Context, true),
            None
        );

        // Switching from another composer menu (e.g. Model) opens the requested usage popover.
        assert_eq!(
            next_menu_after_usage_trigger(
                Some(ComposerPopupMenu::Model),
                UsagePopoverKind::Context,
                false
            ),
            Some(ComposerPopupMenu::Usage(UsagePopoverKind::Context))
        );

        // Non-agy / remote sessions cannot open Quota, and an already-open Quota resolves to None.
        assert_eq!(
            next_menu_after_usage_trigger(None, UsagePopoverKind::Quota, false),
            None
        );
        assert_eq!(resolve_active_usage_popover(m1, false), None);
        // Context popover remains fully available on non-agy / remote sessions.
        assert_eq!(
            resolve_active_usage_popover(m2, false),
            Some(UsagePopoverKind::Context)
        );
    }

    #[test]
    fn usage_popover_mouse_down_out_dismisses_only_usage_popovers() {
        assert_eq!(
            next_menu_after_usage_popover_mouse_down_out(Some(ComposerPopupMenu::Usage(
                UsagePopoverKind::Quota
            ))),
            None
        );
        assert_eq!(
            next_menu_after_usage_popover_mouse_down_out(Some(ComposerPopupMenu::Usage(
                UsagePopoverKind::Context
            ))),
            None
        );
        assert_eq!(
            next_menu_after_usage_popover_mouse_down_out(Some(ComposerPopupMenu::Model)),
            Some(ComposerPopupMenu::Model)
        );
        assert_eq!(next_menu_after_usage_popover_mouse_down_out(None), None);
    }

    #[test]
    fn usage_popovers_are_distinct_isolated_and_capture_ordered_against_reopen_race() {
        assert_eq!(usage_popover_title(UsagePopoverKind::Quota), "账户额度（agy）");
        assert_eq!(
            usage_popover_title(UsagePopoverKind::Context),
            "上下文与会话明细"
        );
        assert_ne!(
            usage_popover_title(UsagePopoverKind::Quota),
            usage_popover_title(UsagePopoverKind::Context)
        );

        // Verify the two popover bodies stay strictly isolated from each other.
        let usage_bar_src = include_str!("usage_bar.rs");
        let prod_end = usage_bar_src
            .find("#[cfg(test)]")
            .expect("usage_bar.rs test module");
        let prod = &usage_bar_src[..prod_end];
        let quota_fn_start = prod
            .find("fn render_quota_popover_body(")
            .expect("render_quota_popover_body");
        let context_fn_start = prod
            .find("fn render_context_popover_body(")
            .expect("render_context_popover_body");
        let quota_body = &prod[quota_fn_start..context_fn_start];
        let context_body = &prod[context_fn_start..];

        assert!(quota_body.contains("render_quota_bucket_card"));
        assert!(quota_body.contains("btn-popover-refresh-agy-quota"));
        assert!(quota_body.contains("this.refresh_agy_quota(true, cx)"));
        assert!(!quota_body.contains("上下文用量"));
        assert!(!quota_body.contains("Token 与费用估算"));

        // WO-016: The session-bottom status bar must NOT render the external right-hand
        // `刷新额度` button; manual refresh lives exclusively inside the quota popover.
        let bar_fn_start = prod
            .find("pub fn render_usage_metrics_bar(")
            .expect("render_usage_metrics_bar");
        let bar_body = &prod[bar_fn_start..quota_fn_start];
        assert!(
            !bar_body.contains("btn-composer-refresh-agy-quota"),
            "status bar must not render external btn-composer-refresh-agy-quota button"
        );
        assert!(
            !prod.contains("btn-composer-refresh-agy-quota"),
            "external btn-composer-refresh-agy-quota button must be removed from production source"
        );

        assert!(context_body.contains("上下文用量"));
        assert!(context_body.contains("性能指标"));
        assert!(context_body.contains("缓存指标"));
        assert!(context_body.contains("Token 与费用估算"));
        assert!(!context_body.contains("render_quota_bucket_card"));
        assert!(!context_body.contains("btn-popover-refresh-agy-quota"));

        // Verify outside-click dismiss + anti-reopen capture ordering invariant:
        // 1. Both triggers intercept left mouse-down in capture phase with `stop_propagation()`.
        // 2. Popover mounts `on_mouse_down_out` calling `dismiss_usage_popover`.
        // 3. `render_usage_metrics_bar` is mounted BEFORE `render_usage_metrics_popover` in
        //    `composer/mod.rs` so GPUI capture dispatch always hits the trigger before
        //    `on_mouse_down_out`.
        assert!(prod.contains("btn-composer-usage-quota-toggle"));
        assert!(prod.contains("btn-composer-usage-context-toggle"));
        assert!(prod.contains(".capture_any_mouse_down("));
        assert!(prod.contains(".on_mouse_down_out("));
        assert!(prod.contains("this.dismiss_usage_popover(cx)"));

        let composer_src = include_str!("mod.rs");
        let composer_prod_end = composer_src
            .find("#[cfg(test)]")
            .unwrap_or(composer_src.len());
        let composer_prod = &composer_src[..composer_prod_end];
        let bar_pos = composer_prod
            .find("usage_bar::render_usage_metrics_bar(")
            .expect("render_usage_metrics_bar call");
        let popover_pos = composer_prod
            .find("usage_bar::render_usage_metrics_popover(")
            .expect("render_usage_metrics_popover call");
        assert!(
            bar_pos < popover_pos,
            "usage metrics bar must mount before popover so trigger capture runs before on_mouse_down_out"
        );
    }

    #[test]
    fn wo_091_dynamic_quota_switches_by_active_harness_and_formats_codex_windows() {
        let codex_snap = CodexRateLimitsSnapshot {
            limit_id: Some("codex".into()),
            plan_type: Some("pro".into()),
            rate_limit_reached_type: None,
            primary: Some(CodexRateLimitWindow {
                used_percent: Some(64),
                resets_at: Some(1_798_253_060),
                window_duration_mins: Some(300),
            }),
            secondary: Some(CodexRateLimitWindow {
                used_percent: Some(22),
                resets_at: Some(1_798_771_460),
                window_duration_mins: Some(10_080),
            }),
        };

        // 1. Local Codex with snapshot shows Codex primary remaining % & short window label.
        let codex_state = ComposerUsageMetricsState {
            harness: HarnessKind::Codex,
            ..Default::default()
        };
        assert!(!codex_state.supports_agy_quota());
        assert!(codex_state.supports_codex_quota());
        assert!(codex_state.has_codex_quota_data(Some(&codex_snap)));
        assert!(codex_state.supports_quota_popover(Some(&codex_snap)));
        let codex_summary =
            build_usage_strip_summary_with_codex_limits(&codex_state, Some(&codex_snap));
        assert_eq!(
            codex_summary
                .quota_item
                .as_ref()
                .map(|i| (i.text.as_str(), i.tone)),
            Some(("额度 36% (5h)", UsageMetricTone::Muted))
        );
        assert_eq!(
            usage_popover_title_for_harness(UsagePopoverKind::Quota, HarnessKind::Codex),
            "账户额度（Codex）"
        );

        // 2. Local Codex without snapshot omits quota cleanly (never fabricates 0%).
        let codex_none = ComposerUsageMetricsState {
            harness: HarnessKind::Codex,
            ..Default::default()
        };
        assert!(!codex_none.has_codex_quota_data(None));
        assert!(!codex_none.supports_quota_popover(None));
        assert!(
            build_usage_strip_summary_with_codex_limits(&codex_none, None)
                .quota_item
                .is_none()
        );

        // 3. Local Pi hides quota strip even if Codex/Agy snapshots exist in memory.
        let pi_state = ComposerUsageMetricsState {
            harness: HarnessKind::Pi,
            ..Default::default()
        };
        assert!(!pi_state.supports_agy_quota());
        assert!(!pi_state.supports_codex_quota());
        assert!(!pi_state.supports_quota_popover(Some(&codex_snap)));
        assert!(
            build_usage_strip_summary_with_codex_limits(&pi_state, Some(&codex_snap))
                .quota_item
                .is_none()
        );

        // 4. Remote Codex hides local Codex quota.
        let remote_codex = ComposerUsageMetricsState {
            harness: HarnessKind::Codex,
            is_remote: true,
            ..Default::default()
        };
        assert!(!remote_codex.supports_quota_popover(Some(&codex_snap)));
        assert!(
            build_usage_strip_summary_with_codex_limits(&remote_codex, Some(&codex_snap))
                .quota_item
                .is_none()
        );

        // 5. Codex window helpers & WO-084 local timezone + countdown formatting.
        assert_eq!(
            codex_window_remaining_percent(codex_snap.primary.as_ref().unwrap()),
            Some(36)
        );
        assert_eq!(
            codex_window_remaining_percent(codex_snap.secondary.as_ref().unwrap()),
            Some(78)
        );
        assert_eq!(codex_window_short_label(Some(300), "主窗口"), "5h");
        assert_eq!(codex_window_short_label(Some(10_080), "副窗口"), "周");
        assert_eq!(codex_window_display_label(Some(300), "主窗口"), "5 小时窗口");
        assert_eq!(codex_window_display_label(Some(10_080), "副窗口"), "周窗口");
        assert_eq!(
            format_codex_reset_time_at(Some(1_798_253_060), 1_797_716_660, Some(8 * 3600)),
            "12-26 10:44 · 6d5h"
        );
        assert_eq!(
            format_codex_reset_time_at(Some(1_798_253_060), 1_798_253_020, Some(8 * 3600)),
            "12-26 10:44 · 即将重置"
        );
        assert_eq!(format_codex_reset_time_display(None), "未知");
    }

    #[test]
    fn wo_101_quota_snap_animation_erodes_from_full_to_remaining_and_stops_cleanly() {
        let seed = quota_snap_seed("agy:0:gemini-5h:5h");
        let remaining = 34.0;

        // 1. t = 0.0 starts at full 100% bar and is not yet finished.
        let start = compute_quota_snap_state(remaining, 0.0, seed);
        assert!((start.displayed_pct - 100.0).abs() < 1e-4);
        assert!(!start.is_finished);

        // 2. Mid-erosion frames lie strictly inside (remaining, 100.0) and emit deterministic particles.
        let mid_early = compute_quota_snap_state(remaining, 0.35, seed);
        let mid_late = compute_quota_snap_state(remaining, 0.65, seed);
        assert!(mid_early.displayed_pct > remaining && mid_early.displayed_pct < 100.0);
        assert!(mid_late.displayed_pct > remaining && mid_late.displayed_pct < mid_early.displayed_pct);
        assert!(!mid_early.is_finished);
        assert!(!mid_late.is_finished);
        assert!(!mid_early.particles.is_empty());
        assert!(!mid_late.particles.is_empty());
        for p in mid_early.particles.iter().chain(mid_late.particles.iter()) {
            assert!((2.0..=4.0).contains(&p.size_px), "particle size out of bounds: {}", p.size_px);
            assert!((0.0..=1.0).contains(&p.alpha), "particle alpha out of bounds: {}", p.alpha);
            assert!((0.0..=1.0).contains(&p.life), "particle life out of bounds: {}", p.life);
        }
        // Determinism check: identical inputs produce identical output.
        assert_eq!(mid_late, compute_quota_snap_state(remaining, 0.65, seed));

        // 3. Tail drift phase (0.95s..1.45s): bar has settled on remaining_pct while tail particles fade.
        let tail = compute_quota_snap_state(remaining, 1.15, seed);
        assert!((tail.displayed_pct - remaining).abs() < 1e-4);
        assert!(!tail.is_finished);
        assert!(!tail.particles.is_empty());

        // 4. At or past 1.45s: settles cleanly on remaining_pct, zero active particles, finished = true.
        for done_t in [QUOTA_SNAP_TOTAL_SECS, 1.5, 5.0] {
            let done = compute_quota_snap_state(remaining, done_t, seed);
            assert!((done.displayed_pct - remaining).abs() < 1e-4);
            assert!(done.particles.is_empty());
            assert!(done.is_finished);
        }

        // 5. Full 100% remaining bar never erodes and emits zero particles.
        for t in [0.0, 0.35, 0.85, 1.45] {
            let full = compute_quota_snap_state(100.0, t, seed);
            assert!((full.displayed_pct - 100.0).abs() < 1e-4);
            assert!(full.particles.is_empty());
            assert!(full.is_finished);
        }
    }

    #[test]
    fn wo_101_quota_backcalc_estimates_remaining_and_total_or_falls_back_honestly() {
        // 1. Standard case: 20% used, $4.00 spent -> total ~$20.0, remaining ~$16.0.
        let est = estimate_quota_backcalc(20.0, 80.0, 4.00, 2_100_000)
            .expect("valid backcalc estimate");
        assert!((est.estimated_total_usd - 20.0).abs() < 1e-6);
        assert!((est.estimated_remaining_usd - 16.0).abs() < 1e-6);
        assert_eq!(est.short_label, "约剩 $16.0 / 总 $20.0");
        assert!(est.tooltip_text.contains("$4.00"));
        assert!(est.tooltip_text.contains("2.1M tok"));
        assert!(est.tooltip_text.contains("按已用 20% 反推窗口总额约 $20.0"));

        // 2. Prompt example: 21% used, $3.30 spent, 2.1M tok -> 约剩 $12.4 / 总 $15.7.
        let ex = estimate_quota_backcalc(21.0, 79.0, 3.30, 2_100_000)
            .expect("example backcalc estimate");
        assert_eq!(ex.short_label, "约剩 $12.4 / 总 $15.7");
        assert_eq!(
            ex.tooltip_text,
            "本窗口本地已耗 $3.30（2.1M tok），按已用 21% 反推窗口总额约 $15.7（仅供参考）"
        );

        // 3. Large dollar values (>= $100) round cleanly to integers so the label never wraps.
        let large = estimate_quota_backcalc(25.0, 75.0, 40.0, 12_000_000)
            .expect("large backcalc estimate");
        assert_eq!(large.short_label, "约剩 $120 / 总 $160");

        // 4. Honest fallback (None -> UI renders `反推待采样`) when used_pct < 1% or spend < $0.01.
        assert!(estimate_quota_backcalc(0.0, 100.0, 4.00, 1_000_000).is_none());
        assert!(estimate_quota_backcalc(0.9, 99.1, 4.00, 1_000_000).is_none());
        assert!(estimate_quota_backcalc(20.0, 80.0, 0.0, 0).is_none());
        assert!(estimate_quota_backcalc(20.0, 80.0, 0.009, 50_000).is_none());
        assert!(estimate_quota_backcalc(f64::NAN, 80.0, 4.00, 100).is_none());

        // 5. Model family matching & window bounds fallback behavior.
        let gemini = QuotaModelFamily::from_group_name(Some("Gemini Models"));
        assert_eq!(gemini, QuotaModelFamily::Gemini);
        assert!(gemini.matches_model("gemini-2.5-pro"));
        assert!(!gemini.matches_model("claude-opus-4-6"));
        assert!(!gemini.matches_model("gpt-5.4"));

        let claude_gpt = QuotaModelFamily::from_group_name(Some("Claude and GPT Models"));
        assert_eq!(claude_gpt, QuotaModelFamily::ClaudeAndGpt);
        assert!(claude_gpt.matches_model("claude-sonnet-4-5"));
        assert!(claude_gpt.matches_model("gpt-5.4"));
        assert!(claude_gpt.matches_model("o1-mini"));
        assert!(claude_gpt.matches_model("o3-pro"));
        assert!(claude_gpt.matches_model("openai/o4-mini"));
        assert!(!claude_gpt.matches_model("gemini-2.5-flash"));

        let now_ms = 1_798_000_000_000_i64;
        let reset_ms = now_ms + 2 * 3_600_000;
        let (start, end) = resolve_quota_window_bounds(Some(reset_ms), QUOTA_FIVE_HOUR_MS, now_ms);
        assert_eq!(start, reset_ms - QUOTA_FIVE_HOUR_MS);
        assert_eq!(end, now_ms + 1);
        let (fb_start, fb_end) = resolve_quota_window_bounds(None, QUOTA_WEEKLY_MS, now_ms);
        assert_eq!(fb_start, now_ms - QUOTA_WEEKLY_MS);
        assert_eq!(fb_end, now_ms + 1);
    }

    #[test]
    fn wo_104_scheme_a_slim_footer_and_wo_101_quota_popover_compatibility() {
        // 1. Threshold highlighting for Scheme A footer meters (context >= 70%, quota <= 20%).
        assert_eq!(context_tone(Some(699)), UsageMetricTone::Muted);
        assert_eq!(context_tone(Some(700)), UsageMetricTone::Caution);
        assert_eq!(context_tone(Some(900)), UsageMetricTone::Danger);
        assert_eq!(quota_tone(69), UsageMetricTone::Muted);
        assert_eq!(quota_tone(80), UsageMetricTone::Caution);
        assert_eq!(quota_tone(92), UsageMetricTone::Danger);

        // 2. Slimmed footer contains ONLY core 3 meters (quota?, context, cost); secondary perf
        //    & cache metrics stay out of `items` while remaining in hover tooltip & detail popover.
        let state = ComposerUsageMetricsState {
            harness: HarnessKind::Agy,
            model_id: Some("gemini-4-neon-high".into()),
            usage: Some(SessionUsageSnapshot {
                context_used_tokens: Some(360_000),
                context_window_tokens: Some(500_000),
                context_usage_permille: Some(720),
                latest_request_ttft_ms: Some(1_800),
                output_tokens_per_sec_x10: Some(712),
                latest_cache_hit_permille: Some(954),
                estimated_cost_micros: Some(1_250_000),
                ..Default::default()
            }),
            ..Default::default()
        };
        let summary = build_usage_strip_summary(&state);
        let ids: Vec<&str> = summary.items.iter().map(|i| i.id).collect();
        assert_eq!(
            ids,
            vec!["usage-strip-quota", "usage-strip-context", "usage-strip-cost"]
        );
        assert_eq!(summary.context_items[0].tone, UsageMetricTone::Caution);
        assert_eq!(summary.context_usage_permille, Some(720));
        assert!(summary.context_tooltip_text.contains("首字 1.8s"));
        assert!(summary.context_tooltip_text.contains("缓存 95.4%"));

        // 3. Static compatibility guard: WO-101 Thanos-snap + backcalc wiring & SVG `.text_color`
        //    must remain 100% intact in `usage_bar.rs`.
        let raw = include_str!("usage_bar.rs");
        let prod = raw.split("#[cfg(test)]").next().expect("prod section");
        assert!(prod.contains("btn-composer-usage-quota-toggle"));
        assert!(prod.contains("btn-composer-usage-context-toggle"));
        assert!(prod.contains("btn-composer-usage-cost-toggle"));
        assert!(prod.contains("this.on_quota_popover_toggled(cx)"));
        assert!(prod.contains("ComposerQuotaVisualState"));
        assert!(prod.contains("compute_quota_snap_state("));
        assert!(prod.contains("progress_bar_with_snap("));
        assert!(prod.contains("render_quota_backcalc_badge("));
        assert!(prod.contains("window.paint_quad("));

        let mut cursor = 0usize;
        while let Some(rel) = prod[cursor..].find("svg()") {
            let start = cursor + rel;
            let mut end = (start + 260).min(prod.len());
            while end < prod.len() && !prod.is_char_boundary(end) {
                end += 1;
            }
            let snippet = &prod[start..end];
            assert!(
                snippet.contains(".text_color("),
                "svg() near byte {start} in usage_bar.rs must set explicit .text_color(...): {snippet}"
            );
            cursor = start + 5;
        }
    }

    #[test]
    fn wo_127_usage_bar_exposes_per_thread_toggle_and_help_popover_for_local_threads_only() {
        // 1. Visibility: existing local thread shows toggle & help; remote & unsaved draft hide them.
        let local_off = ComposerLongSessionState {
            thread_id: Some("thr-local-1".into()),
            enabled: false,
            phase: LongSessionPhase::Normal,
            policy: LongSessionPolicyConfig::default(),
        };
        assert!(local_off.is_visible(false));
        assert!(!local_off.is_visible(true), "remote session must hide long-session controls");
        assert_eq!(local_off.status_label(), "未开");
        assert!(!local_off.is_active_maintenance());

        let draft_no_thread = ComposerLongSessionState {
            thread_id: None,
            enabled: false,
            phase: LongSessionPhase::Normal,
            policy: LongSessionPolicyConfig::default(),
        };
        assert!(
            !draft_no_thread.is_visible(false),
            "unsaved new-session draft must hide per-thread toggle"
        );

        // 2. Status labels for enabled, draining, and compacting phases.
        let local_on = ComposerLongSessionState {
            enabled: true,
            ..local_off.clone()
        };
        assert_eq!(local_on.status_label(), "已开");
        assert!(!local_on.is_active_maintenance());

        let local_draining = ComposerLongSessionState {
            phase: LongSessionPhase::Draining {
                usage_permille: 780,
                active_children: 2,
            },
            ..local_on.clone()
        };
        assert_eq!(local_draining.status_label(), "排空中");
        assert!(local_draining.is_active_maintenance());

        let local_compacting = ComposerLongSessionState {
            phase: LongSessionPhase::Compacting { usage_permille: 860 },
            ..local_on.clone()
        };
        assert_eq!(local_compacting.status_label(), "压缩中");
        assert!(local_compacting.is_active_maintenance());

        // 3. Popover state transitions & remote suppression for UsagePopoverKind::LongSessionHelp.
        let open_help = next_menu_after_usage_trigger_with_long_session(
            None,
            UsagePopoverKind::LongSessionHelp,
            true,
            true,
        );
        assert_eq!(
            open_help,
            Some(ComposerPopupMenu::Usage(UsagePopoverKind::LongSessionHelp))
        );
        assert_eq!(
            resolve_active_usage_popover_with_long_session(open_help, true, true),
            Some(UsagePopoverKind::LongSessionHelp)
        );
        // Switching to remote or unsaved draft auto-suppresses LongSessionHelp.
        assert_eq!(
            resolve_active_usage_popover_with_long_session(open_help, true, false),
            None
        );
        assert_eq!(
            next_menu_after_usage_trigger_with_long_session(
                None,
                UsagePopoverKind::LongSessionHelp,
                true,
                false,
            ),
            None
        );
        // Mutual exclusion with Context & Quota + click-again toggle-off + mouse-down-out close.
        let switched_ctx = next_menu_after_usage_trigger_with_long_session(
            open_help,
            UsagePopoverKind::Context,
            true,
            true,
        );
        assert_eq!(
            switched_ctx,
            Some(ComposerPopupMenu::Usage(UsagePopoverKind::Context))
        );
        assert_eq!(
            next_menu_after_usage_trigger_with_long_session(
                open_help,
                UsagePopoverKind::LongSessionHelp,
                true,
                true,
            ),
            None
        );
        assert_eq!(
            next_menu_after_usage_popover_mouse_down_out(open_help),
            None
        );
        assert_eq!(
            usage_popover_title(UsagePopoverKind::LongSessionHelp),
            "超长会话自动保养（仅当前会话）"
        );
        assert_eq!(
            compute_usage_popover_bounds(UsagePopoverKind::LongSessionHelp, 600.0, 320.0),
            (440.0, 320.0)
        );

        // 4. Static wiring guard: per-thread toggle, `?` help trigger, settings jump & explicit svg color.
        let raw = include_str!("usage_bar.rs");
        let prod = raw.split("#[cfg(test)]").next().expect("prod section");
        assert!(prod.contains("btn-composer-usage-long-session-toggle"));
        assert!(prod.contains("btn-composer-usage-long-session-help"));
        assert!(prod.contains("btn-long-session-help-open-settings"));
        assert!(prod.contains("composer-usage-long-session-help-popover"));
        assert!(prod.contains("this.toggle_active_thread_long_session(cx)"));
        assert!(prod.contains("UsagePopoverKind::LongSessionHelp"));
        assert!(prod.contains("SettingsSection::Background"));
    }
}
