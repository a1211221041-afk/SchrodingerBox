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

use gpui::{
    Context, InteractiveElement, IntoElement, ParentElement, SharedString, StatefulInteractiveElement,
    Styled, Window, div, prelude::FluentBuilder, px,
};
use gpui_component::tooltip::Tooltip;
use workbench_core::model::{
    AgyQuotaSnapshot, HarnessKind, QuotaBucket, SessionUsageSnapshot, TurnMetrics,
    format_compact_tokens, format_cost_micros, format_duration_ms, format_permille_percent,
    format_speed_x10,
};

use crate::composer::ComposerPopupMenu;
use crate::layout::WorkbenchShell;
use crate::theme::GpuiTheme;

/// Per-render snapshot synchronized via `cx.set_global` from `WorkbenchShell::render` for the
/// session-bottom metrics strip and its detail popover.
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

impl gpui::Global for ComposerUsageMetricsState {}

/// Visual tone for one compact metric segment on the bottom strip.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UsageMetricTone {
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

/// Pure, GPUI-free projection of the 5 session-bottom telemetry indicators.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsageStripSummary {
    pub items: Vec<UsageStripItem>,
    pub compact_text: String,
    pub tooltip_text: String,
}

/// Vertical height (DIP) reserved by the single-row session-bottom usage metrics bar
/// (`pt(5) + py(3)*2 + ~19 DIP caption line`), incorporated into `ComposerGeometry` (R-007 P1-7).
pub const COMPOSER_USAGE_BAR_HEIGHT: f32 = 30.0;

/// Computes bounded `(width, max_height)` for the usage detail popover without ever overflowing
/// narrow or short viewports (R-007 P1-7).
pub fn compute_usage_popover_bounds(host_width: f32, max_height: f32) -> (f32, f32) {
    let w = host_width.min(440.0).max(0.0);
    let h = max_height.max(0.0);
    (w, h)
}

/// Formats an ISO-8601 UTC timestamp like `2026-12-20T04:41:26Z` into compact readable text
/// (`12-20 04:41 UTC`), falling back to raw text or `"未知"` when absent.
/// Uses ASCII + `.get(...)` slicing exclusively so non-ASCII strings never panic (R-007 P1-4).
pub fn format_reset_time_display(raw_iso: Option<&str>) -> String {
    let Some(raw) = raw_iso.map(str::trim).filter(|s| !s.is_empty()) else {
        return "未知".to_string();
    };
    if let Some((date_part, time_part)) = raw.split_once('T') {
        let short_date = if date_part.is_ascii() {
            date_part.get(5..10).unwrap_or(date_part)
        } else {
            date_part
        };
        let clean_time = time_part.trim_end_matches('Z');
        let short_time = if clean_time.is_ascii() {
            clean_time.get(..5).unwrap_or(clean_time)
        } else {
            clean_time
        };
        if time_part.ends_with('Z') {
            return format!("{short_date} {short_time} UTC");
        }
        return format!("{short_date} {short_time}");
    }
    raw.to_string()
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
        Some(p) if p >= 750 => UsageMetricTone::Caution,
        _ => UsageMetricTone::Muted,
    }
}

/// Builds the truthful compact summary items for the session-bottom status bar.
///
/// - For `agy` (local), renders all 5 dimensions: `额度 · 上下文 · 性能 · 缓存 · 费用`.
/// - For `Codex` / `Pi` (or remote), renders `上下文 · 性能 · 缓存 · 费用`.
/// - Any unmeasured dimension explicitly renders `—` rather than fabricating zeroes.
pub fn build_usage_strip_summary(state: &ComposerUsageMetricsState) -> UsageStripSummary {
    let usage = state.usage.as_ref();
    let mut items = Vec::with_capacity(5);

    // 1. Quota (agy local)
    if state.harness == HarnessKind::Agy && !state.is_remote {
        let (quota_text, tone) = if let Some(ref snap) = state.agy_quota
            && let Some(bucket) = snap.leading_bucket_for_model(state.model_id.as_deref())
        {
            (
                format!(
                    "额度 {}% ({})",
                    bucket.remaining_percent,
                    bucket.period.short_label()
                ),
                quota_tone(bucket.used_percent),
            )
        } else if state.agy_quota_refreshing {
            ("额度 查询中…".to_string(), UsageMetricTone::Muted)
        } else if state.agy_quota_error.is_some() {
            ("额度 获取失败".to_string(), UsageMetricTone::Caution)
        } else {
            ("额度 —".to_string(), UsageMetricTone::Muted)
        };
        items.push(UsageStripItem {
            id: "usage-strip-quota",
            text: quota_text,
            tone,
        });
    }

    // 2. Context window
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
    items.push(UsageStripItem {
        id: "usage-strip-context",
        text: ctx_text,
        tone: context_tone(ctx_permille),
    });

    // 3. Performance (TTFT / tok/s / turn duration)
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
    items.push(UsageStripItem {
        id: "usage-strip-perf",
        text: perf_text,
        tone: UsageMetricTone::Muted,
    });

    // 4. Cache hit rate
    let cache_text = match usage.and_then(SessionUsageSnapshot::effective_cache_hit_permille) {
        Some(pm) => format!("缓存 {}", format_permille_percent(pm)),
        None => "缓存 —".to_string(),
    };
    items.push(UsageStripItem {
        id: "usage-strip-cache",
        text: cache_text,
        tone: UsageMetricTone::Muted,
    });

    // 5. Estimated token cost
    let cost_text = match usage.and_then(|u| u.estimated_cost_micros) {
        Some(micros) => {
            let has_unpriced = usage.is_some_and(|u| !u.unpriced_models.is_empty());
            format!("费用 {}", format_cost_micros(micros, has_unpriced))
        }
        None => "费用 —".to_string(),
    };
    items.push(UsageStripItem {
        id: "usage-strip-cost",
        text: cost_text,
        tone: UsageMetricTone::Muted,
    });

    let compact_text = items
        .iter()
        .map(|i| i.text.as_str())
        .collect::<Vec<_>>()
        .join(" · ");
    let tooltip_text = format!("{compact_text}（点击展开额度与明细）");

    UsageStripSummary {
        items,
        compact_text,
        tooltip_text,
    }
}

fn tone_color(theme: &GpuiTheme, tone: UsageMetricTone) -> gpui::Hsla {
    match tone {
        UsageMetricTone::Muted => theme.text_muted,
        UsageMetricTone::Caution => theme.signal_pending_ink,
        UsageMetricTone::Danger => theme.signal_error_ink,
    }
}

fn bar_fill_color(theme: &GpuiTheme, tone: UsageMetricTone) -> gpui::Hsla {
    match tone {
        UsageMetricTone::Muted => theme.brand,
        UsageMetricTone::Caution => theme.signal_pending,
        UsageMetricTone::Danger => theme.signal_error,
    }
}

/// Renders the low-profile 5-metric status bar directly below the composer box.
pub fn render_usage_metrics_bar(
    theme: &GpuiTheme,
    state: &ComposerUsageMetricsState,
    popover_open: bool,
    host_width: f32,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    let summary = build_usage_strip_summary(state);
    let show_refresh_btn = state.harness == HarnessKind::Agy && !state.is_remote;
    let refreshing = state.agy_quota_refreshing;
    let tooltip = summary.tooltip_text.clone();
    let show_chevron = host_width >= 380.0;

    div()
        .id("composer-usage-metrics-bar")
        .w_full()
        .pt(px(5.))
        .px(px(6.))
        .flex()
        .items_center()
        .justify_between()
        .gap(px(8.))
        .child(
            div()
                .id("btn-composer-usage-metrics-toggle")
                .flex_1()
                .min_w(px(0.))
                .px(px(8.))
                .py(px(3.))
                .rounded(theme.r_control)
                .when(popover_open, |el| el.bg(theme.active))
                .cursor_pointer()
                .hover(|s| s.bg(theme.hover))
                .flex()
                .items_center()
                .gap(px(6.))
                .overflow_hidden()
                .tooltip(move |window, cx| Tooltip::new(tooltip.clone()).build(window, cx))
                .on_click(cx.listener(|this, _, _, cx| {
                    this.toggle_composer_menu(ComposerPopupMenu::UsageMetrics, cx);
                }))
                .children(summary.items.into_iter().enumerate().flat_map(|(idx, item)| {
                    let mut nodes: Vec<gpui::AnyElement> = Vec::with_capacity(2);
                    if idx > 0 {
                        nodes.push(
                            div()
                                .flex_shrink_0()
                                .text_size(theme.fonts.meta())
                                .text_color(theme.text_faint)
                                .child("·")
                                .into_any_element(),
                        );
                    }
                    nodes.push(
                        div()
                            .id(SharedString::from(item.id))
                            .flex_shrink_0()
                            .text_size(theme.fonts.meta())
                            .text_color(tone_color(theme, item.tone))
                            .whitespace_nowrap()
                            .child(item.text)
                            .into_any_element(),
                    );
                    nodes
                }))
                .when(show_chevron, |row| {
                    row.child(
                        div()
                            .ml(px(2.))
                            .flex_shrink_0()
                            .text_size(theme.fonts.meta())
                            .text_color(theme.text_faint)
                            .child(if popover_open { "▴" } else { "▾" }),
                    )
                }),
        )
        .when(show_refresh_btn, |bar| {
            bar.child(
                div()
                    .id("btn-composer-refresh-agy-quota")
                    .flex_shrink_0()
                    .px(px(8.))
                    .py(px(3.))
                    .rounded(theme.r_control)
                    .text_size(theme.fonts.meta())
                    .text_color(if refreshing {
                        theme.text_faint
                    } else {
                        theme.text_muted
                    })
                    .when(!refreshing, |btn| {
                        btn.cursor_pointer()
                            .hover(|s| s.bg(theme.hover).text_color(theme.text))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.refresh_agy_quota(true, cx);
                            }))
                    })
                    .tooltip(|window, cx| {
                        Tooltip::new("手动刷新 agy 账户额度（agy --print=/usage）")
                            .build(window, cx)
                    })
                    .child(if refreshing { "刷新中…" } else { "刷新额度" }),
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
    let clamped = fill_ratio.clamp(0.0, 1.0);
    div()
        .w_full()
        .h(px(4.))
        .my(px(3.))
        .rounded(px(2.))
        .bg(theme.inset)
        .overflow_hidden()
        .child(
            div()
                .h_full()
                .w(gpui::relative(clamped))
                .rounded(px(2.))
                .bg(bar_fill_color(theme, tone)),
        )
}

fn render_quota_bucket_card(
    theme: &GpuiTheme,
    bucket: &QuotaBucket,
    is_leading: bool,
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
        .child(progress_bar(
            theme,
            (bucket.remaining_permille as f32) / 1000.0,
            tone,
        ))
        .child(
            div()
                .text_size(theme.fonts.meta())
                .text_color(theme.text_faint)
                .child(reset_text),
        )
}

/// Renders the floating usage/quota/performance/cache/cost detail popover above the composer card.
pub fn render_usage_metrics_popover(
    theme: &GpuiTheme,
    state: &ComposerUsageMetricsState,
    host_width: f32,
    max_height: f32,
    _window: &Window,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    let (popover_w, popover_max_h) = compute_usage_popover_bounds(host_width, max_height);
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
    let is_agy_local = state.harness == HarnessKind::Agy && !state.is_remote;
    let refreshing = state.agy_quota_refreshing;
    let quota_error = state.agy_quota_error.clone();

    div()
        .id("composer-usage-metrics-popover")
        .absolute()
        .bottom_full()
        .left_0()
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
                        .child("会话额度、性能与费用明细"),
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
                                    }))
                            })
                            .child(if refreshing { "刷新中…" } else { "刷新额度" }),
                    )
                }),
        )
        // 1. Account Quota section
        .child(detail_section_heading(theme, "账户额度（agy）"))
        .when(!is_agy_local, |col| {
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
        .when(is_agy_local && !ordered_buckets.is_empty(), |col| {
            col.child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(6.))
                    .children(
                        ordered_buckets
                            .iter()
                            .enumerate()
                            .map(|(i, bucket)| render_quota_bucket_card(theme, bucket, i == 0)),
                    ),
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
        // 2. Context window section
        .child(detail_section_heading(theme, "上下文用量"))
        .child(detail_row(theme, "已用 / 上限", ctx_value))
        .when_some(ctx_permille, |col, pm| {
            col.child(progress_bar(
                theme,
                (pm as f32) / 1000.0,
                context_tone(Some(pm)),
            ))
        })
        // 3. Performance section
        .child(detail_section_heading(theme, "性能指标"))
        .child(detail_row(theme, "首字延迟 (TTFT)", ttft_value))
        .child(detail_row(theme, "输出速率", speed_value))
        .child(detail_row(theme, "回合耗时", duration_value))
        // 4. Cache section
        .child(detail_section_heading(theme, "缓存指标"))
        .child(detail_row(theme, "缓存命中率", cache_hit_value))
        .child(detail_row(theme, "缓存读 / 写", cache_tokens_value))
        // 5. Tokens & Cost section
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
        assert_eq!(summary.items.len(), 5);
        assert_eq!(summary.items[0].text, "额度 —");
        assert_eq!(summary.items[1].text, "上下文 —");
        assert_eq!(summary.items[2].text, "性能 —");
        assert_eq!(summary.items[3].text, "缓存 —");
        assert_eq!(summary.items[4].text, "费用 —");

        let codex_empty = ComposerUsageMetricsState {
            harness: HarnessKind::Codex,
            ..Default::default()
        };
        let codex_summary = build_usage_strip_summary(&codex_empty);
        assert_eq!(codex_summary.items.len(), 4);
        assert_eq!(codex_summary.items[0].text, "上下文 —");
        assert_eq!(codex_summary.items[3].text, "费用 —");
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
        assert_eq!(summary.items[0].text, "额度 24% (5h)");
        assert_eq!(summary.items[0].tone, UsageMetricTone::Caution);
        assert_eq!(summary.items[1].text, "上下文 10% (100k/1.0M)");
        assert_eq!(summary.items[2].text, "首字 1.1s · 84.5 tok/s · 12s");
        assert_eq!(summary.items[3].text, "缓存 80%");
        assert_eq!(summary.items[4].text, "费用 $0.095");
        assert_eq!(
            format_reset_time_display(Some("2026-12-20T04:41:26Z")),
            "12-20 04:41 UTC"
        );
        assert_eq!(format_reset_time_display(None), "未知");
        // P1-4: Non-ASCII reset_time must never panic on UTF-8 boundaries.
        assert_eq!(
            format_reset_time_display(Some("2026年12月20日T上午04时")),
            "2026年12月20日 上午04时"
        );
        // P1-7: Narrow / short viewport popover bounds must strictly honor viewport limits.
        let (nw, nh) = compute_usage_popover_bounds(240.0, 160.0);
        assert_eq!(nw, 240.0);
        assert_eq!(nh, 160.0);
        let (ww, wh) = compute_usage_popover_bounds(720.0, 320.0);
        assert_eq!(ww, 440.0);
        assert_eq!(wh, 320.0);
    }
}
