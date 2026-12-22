//! Local usage reports. The settings window owns all tasks and cancels them on exit.
use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::io::Write;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
use std::time::{Duration, Instant};

use gpui::{
    AppContext as _, Context, Div, FontWeight, Hsla, InteractiveElement, IntoElement,
    ParentElement, Render, ScrollHandle, SharedString, Stateful, StatefulInteractiveElement,
    Styled, Task, Window, div, prelude::FluentBuilder as _, px, relative,
};
use workbench_core::harness::pricing::ModelPriceCatalog;
use workbench_core::model::{
    AgyQuotaSnapshot, CodexRateLimitsSnapshot, HarnessKind, QuotaPeriodKind,
};
use workbench_core::store::unix_epoch_ms;
use workbench_core::theme::ToolCategory;
use workbench_core::usage_analytics::{
    BucketPrecision::{self, Day, Hour, Month},
    Connection, UsageAgg, UsageBreakdownRow, UsageFilter, UsageQuery, UsageQueryResult,
    UsageScanProgress, ensure_usage_ledger_schema, export_usage_rows_csv, query_usage_analytics,
    scan_local_usage_sources,
};

use crate::composer::usage_bar::{
    QuotaBackcalcEstimate, QuotaBackcalcWindowSpec, QuotaWindowUsageSample, agy_quota_backcalc_key,
    build_agy_quota_backcalc_specs, build_codex_quota_backcalc_specs, codex_quota_backcalc_key,
    estimate_quota_backcalc,
};
use crate::settings::SettingsWindow;
use crate::theme::GpuiTheme;

const DAY: i64 = 86_400_000;

#[derive(Default, Clone, Copy, PartialEq, Eq)]
enum Preset {
    Today,
    #[default]
    Week,
    Thirty,
    ThisMonth,
    All,
    Custom,
}

// Local wall-clock milliseconds. Only convert to UTC at the core query boundary.
fn range(preset: Preset, custom: Option<[i64; 2]>, now: i64, month: i64, first: i64) -> [i64; 2] {
    let today = now.div_euclid(DAY) * DAY;
    let start = match preset {
        Preset::Today => today,
        Preset::Week => today - 6 * DAY,
        Preset::Thirty => today - 29 * DAY,
        Preset::ThisMonth => month,
        Preset::All => first.min(now).div_euclid(DAY) * DAY,
        Preset::Custom => {
            let [a, b] = custom.unwrap_or([today - 6 * DAY, today]);
            let from = a.min(b).min(today);
            return [from, (a.max(b) + DAY).min(now).max(from + 1)];
        }
    };
    [start, now.max(start + 1)]
}

fn recommend(span: i64) -> BucketPrecision {
    if span <= 2 * DAY {
        Hour
    } else if span <= 91 * DAY {
        Day
    } else {
        Month
    }
}

fn hour_allowed(span: i64) -> bool {
    span <= 31 * DAY
}

fn resolve_precision(span: i64, manual: Option<BucketPrecision>) -> BucketPrecision {
    manual
        .filter(|p| *p != Hour || hour_allowed(span))
        .unwrap_or_else(|| recommend(span))
}

#[derive(Default, Clone, Copy, PartialEq, Eq, Debug)]
enum Tab {
    #[default]
    Harness,
    Model,
    Project,
    Session,
}

impl Tab {
    const ALL: [Self; 4] = [Self::Harness, Self::Model, Self::Project, Self::Session];

    fn label(self) -> &'static str {
        match self {
            Self::Harness => "Harness",
            Self::Model => "模型",
            Self::Project => "项目",
            Self::Session => "会话",
        }
    }

    fn rows(self, data: &UsageQueryResult) -> &[UsageBreakdownRow] {
        match self {
            Self::Harness => &data.by_harness,
            Self::Model => &data.by_model,
            Self::Project => &data.by_project,
            Self::Session => &data.top_sessions,
        }
    }

    fn selected(self, filter: &UsageFilter) -> Option<&str> {
        match self {
            Self::Harness => filter.harness.as_deref(),
            Self::Model => filter.model.as_deref(),
            Self::Project => filter.project.as_deref(),
            Self::Session => None,
        }
    }
}

fn drill(filter: &mut UsageFilter, tab: Tab, key: &str) -> Tab {
    let remove = tab.selected(filter) == Some(key);
    let value = (!remove).then(|| key.to_owned());
    let next = match tab {
        Tab::Harness => {
            filter.harness = value;
            if !remove {
                filter.model = None;
            }
            Tab::Model
        }
        Tab::Model => {
            filter.model = value;
            Tab::Project
        }
        Tab::Project => {
            filter.project = value;
            Tab::Session
        }
        Tab::Session => Tab::Session,
    };
    if remove { tab } else { next }
}

#[derive(Default, Clone, Copy, PartialEq, Eq)]
enum Column {
    #[default]
    Cost,
    Tokens,
    Requests,
    Hit,
}

impl Column {
    fn value(self, a: &UsageAgg) -> u64 {
        match self {
            Self::Cost => a.cost_micros,
            Self::Tokens => a.total_tokens(),
            Self::Requests => a.requests,
            Self::Hit => a.cache_hit_permille().into(),
        }
    }
}

#[derive(Default, Clone, Copy)]
struct Sort {
    column: Column,
    ascending: bool,
}

impl Sort {
    fn toggle(&mut self, column: Column) {
        self.ascending = self.column == column && !self.ascending;
        self.column = column;
    }

    fn compare(self, a: &UsageAgg, b: &UsageAgg) -> Ordering {
        if self.column == Column::Cost {
            let missing = |a: &UsageAgg| a.requests > 0 && a.requests == a.unpriced_requests;
            let order = missing(a).cmp(&missing(b));
            if order != Ordering::Equal {
                return order;
            }
        }
        let cmp = self.column.value(a).cmp(&self.column.value(b));
        if self.ascending { cmp } else { cmp.reverse() }
    }
}

#[derive(Default, Clone)]
struct Selection {
    preset: Preset,
    custom: Option<[i64; 2]>,
    manual: Option<BucketPrecision>,
    filter: UsageFilter,
}

struct Report {
    data: UsageQueryResult,
    // Parallel to by_harness and time buckets. A single harness uses the total directly.
    series: Vec<Vec<UsageAgg>>,
    dates: [String; 2],
    days: [i64; 2],
    span: i64,
    precision: BucketPrecision,
    updated: String,
}

fn open_ledger() -> Result<Connection, String> {
    let path = crate::AutomationConfig::from_args()
        .resolved_db_path()
        .ok_or("回放模式未启用本地用量数据库")?;
    let conn = Connection::open(path).map_err(|e| e.to_string())?;
    conn.execute_batch("PRAGMA foreign_keys=ON;")
        .map_err(|e| e.to_string())?;
    ensure_usage_ledger_schema(&conn).map_err(|e| e.to_string())?;
    Ok(conn)
}

fn load_report(mut conn: Connection, selection: Selection, now: i64) -> Result<Report, String> {
    // Use one snapshot even if the incremental scanner commits between harness queries.
    let tx = conn.transaction().map_err(|e| e.to_string())?;
    let (offset_secs, month, first, updated): (i32, i64, Option<i64>, String) = tx
        .query_row(
            "SELECT unixepoch(?1,'unixepoch','localtime')-?1,
                unixepoch(?1,'unixepoch','localtime','start of month')*1000,
                (SELECT min(ts_ms) FROM usage_events),
                time(?1,'unixepoch','localtime')",
            [now / 1000],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .map_err(|e| e.to_string())?;
    let offset = i64::from(offset_secs) * 1000;
    let [start, end] = range(
        selection.preset,
        selection.custom,
        now + offset,
        month,
        first.unwrap_or(now) + offset,
    );
    let span = end - start;
    let precision = resolve_precision(span, selection.manual);
    let mut query = UsageQuery {
        start_ms: start - offset,
        end_ms: end - offset,
        tz_offset_secs: offset_secs,
        precision,
        filter: selection.filter,
    };
    let dates = tx
        .query_row(
            "SELECT date(?1,'unixepoch'), date(?2,'unixepoch')",
            [start.div_euclid(1000), (end - 1).div_euclid(1000)],
            |r| Ok([r.get(0)?, r.get(1)?]),
        )
        .map_err(|e| e.to_string())?;
    let mut data = query_usage_analytics(&tx, &query, now)?;
    if selection.preset == Preset::All {
        data.previous = None;
    } else if selection.preset == Preset::Today {
        let mut yesterday = query.clone();
        yesterday.start_ms -= DAY;
        yesterday.end_ms -= DAY;
        data.previous = Some(query_usage_analytics(&tx, &yesterday, now)?.totals);
    }
    let mut series = Vec::new();
    if data.by_harness.len() > 1 {
        for row in &data.by_harness {
            query.filter.harness = Some(row.key.clone());
            let buckets = query_usage_analytics(&tx, &query, now)?.buckets;
            series.push(buckets.into_iter().map(|b| b.agg).collect());
        }
    }
    tx.commit().map_err(|e| e.to_string())?;
    Ok(Report {
        data,
        series,
        dates,
        days: [start, (end - 1).div_euclid(DAY) * DAY],
        span,
        precision,
        updated,
    })
}

fn export(report: &Report, tab: Tab, sort: Sort) -> Result<String, String> {
    let home = std::env::home_dir().ok_or("未找到用户目录")?;
    let dir = [home.join("Downloads"), home.join("Desktop"), home]
        .into_iter()
        .find(|dir| dir.is_dir())
        .ok_or("未找到导出目录")?;
    let path = dir.join(format!(
        "sb-usage-{}-{}_{}-{}.csv",
        tab.label(),
        report.dates[0],
        report.dates[1],
        unix_epoch_ms()
    ));
    let mut rows = tab.rows(&report.data).to_vec();
    rows.sort_by(|a, b| sort.compare(&a.agg, &b.agg));
    let csv = export_usage_rows_csv(&rows, tab.label());
    std::fs::File::create_new(&path)
        .and_then(|mut f| f.write_all(csv.as_bytes()))
        .map_err(|e| format!("导出失败 · {e}"))?;
    Ok(format!("已导出至 {}", path.display()))
}

/// Classifies a Codex rate-limit window into `FiveHour` or `Weekly` based on its duration (`WO-118`).
pub(crate) fn classify_codex_window_period(
    window_duration_mins: Option<u64>,
    is_secondary: bool,
) -> QuotaPeriodKind {
    match window_duration_mins {
        Some(mins) if mins <= 360 => QuotaPeriodKind::FiveHour,
        Some(mins) if mins >= 1440 => QuotaPeriodKind::Weekly,
        Some(_) => QuotaPeriodKind::Unknown,
        None => {
            if is_secondary {
                QuotaPeriodKind::Weekly
            } else {
                QuotaPeriodKind::FiveHour
            }
        }
    }
}

/// One back-calculated 5h or weekly account quota row shown on the Settings Usage page (`WO-118`).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct UsageQuotaBackcalcRow {
    pub account_label: String,
    pub window_period: QuotaPeriodKind,
    pub window_label: String,
    pub used_percent: u8,
    pub remaining_percent: u8,
    pub spent_usd: f64,
    pub tokens: u64,
    pub estimate: Option<QuotaBackcalcEstimate>,
}

/// Aggregated 5h & weekly quota back-calculation summary for the Settings Usage page (`WO-118`).
#[derive(Debug, Clone, PartialEq, Default)]
pub(crate) struct UsageQuotaBackcalcSummary {
    pub five_hour_rows: Vec<UsageQuotaBackcalcRow>,
    pub weekly_rows: Vec<UsageQuotaBackcalcRow>,
    pub has_any_account_snapshot: bool,
}

/// Projects `AgyQuotaSnapshot` + `CodexRateLimitsSnapshot` + locally queried window spend samples
/// into 5h and weekly back-calculation rows reusing the exact WO-101 formula (`WO-118`).
pub(crate) fn compute_usage_quota_backcalc_summary(
    agy_quota: Option<&AgyQuotaSnapshot>,
    codex_rate_limits: Option<&CodexRateLimitsSnapshot>,
    samples: &BTreeMap<String, QuotaWindowUsageSample>,
) -> UsageQuotaBackcalcSummary {
    let mut summary = UsageQuotaBackcalcSummary::default();

    if let Some(snap) = codex_rate_limits.filter(|s| !s.is_empty()) {
        summary.has_any_account_snapshot = true;
        let account_label = snap
            .plan_type
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|plan| format!("Codex · {plan}"))
            .unwrap_or_else(|| "Codex".to_string());
        for (role, win_opt, is_secondary) in [
            ("primary", snap.primary.as_ref(), false),
            ("secondary", snap.secondary.as_ref(), true),
        ] {
            let Some(win) = win_opt else {
                continue;
            };
            let Some(used_raw) = win.used_percent else {
                continue;
            };
            let used_percent = used_raw.min(100);
            let remaining_percent = 100u8.saturating_sub(used_percent);
            let period = classify_codex_window_period(win.window_duration_mins, is_secondary);
            let window_label = match period {
                QuotaPeriodKind::FiveHour => "5h 窗口".to_string(),
                QuotaPeriodKind::Weekly => "周窗口 (7d)".to_string(),
                QuotaPeriodKind::Unknown => win
                    .window_duration_mins
                    .map(|m| format!("{m}m 窗口"))
                    .unwrap_or_else(|| "配额窗口".to_string()),
            };
            let sample = samples
                .get(&codex_quota_backcalc_key(role))
                .copied()
                .unwrap_or_default();
            let estimate = estimate_quota_backcalc(
                f64::from(used_percent),
                f64::from(remaining_percent),
                sample.cost_usd(),
                sample.tokens,
            );
            let row = UsageQuotaBackcalcRow {
                account_label: account_label.clone(),
                window_period: period,
                window_label,
                used_percent,
                remaining_percent,
                spent_usd: sample.cost_usd(),
                tokens: sample.tokens,
                estimate,
            };
            if period == QuotaPeriodKind::Weekly
                || (period == QuotaPeriodKind::Unknown && is_secondary)
            {
                summary.weekly_rows.push(row);
            } else {
                summary.five_hour_rows.push(row);
            }
        }
    }

    if let Some(snap) = agy_quota.filter(|s| !s.buckets.is_empty()) {
        summary.has_any_account_snapshot = true;
        for bucket in &snap.buckets {
            let group = bucket
                .localized_group_name()
                .unwrap_or_else(|| "默认分组".to_string());
            let sample = samples
                .get(&agy_quota_backcalc_key(bucket))
                .copied()
                .unwrap_or_default();
            let estimate = estimate_quota_backcalc(
                f64::from(bucket.used_percent),
                f64::from(bucket.remaining_percent),
                sample.cost_usd(),
                sample.tokens,
            );
            let row = UsageQuotaBackcalcRow {
                account_label: format!("agy · {group}"),
                window_period: bucket.period,
                window_label: bucket.window_display_label(),
                used_percent: bucket.used_percent,
                remaining_percent: bucket.remaining_percent,
                spent_usd: sample.cost_usd(),
                tokens: sample.tokens,
                estimate,
            };
            if bucket.period == QuotaPeriodKind::Weekly {
                summary.weekly_rows.push(row);
            } else {
                summary.five_hour_rows.push(row);
            }
        }
    }

    summary
}

fn query_quota_samples_in_conn(
    conn: &Connection,
    agy_quota: Option<&AgyQuotaSnapshot>,
    codex_rate_limits: Option<&CodexRateLimitsSnapshot>,
    now_ms: i64,
) -> BTreeMap<String, QuotaWindowUsageSample> {
    let mut specs: Vec<QuotaBackcalcWindowSpec> = Vec::new();
    if let Some(snap) = agy_quota {
        specs.extend(build_agy_quota_backcalc_specs(snap, now_ms));
    }
    if let Some(snap) = codex_rate_limits {
        specs.extend(build_codex_quota_backcalc_specs(snap, now_ms));
    }
    let mut out = BTreeMap::new();
    if specs.is_empty() {
        return out;
    }
    let mut report_cache: BTreeMap<(HarnessKind, i64, i64), UsageQueryResult> = BTreeMap::new();
    for spec in &specs {
        let range_key = (spec.harness, spec.start_ms, spec.end_ms);
        if !report_cache.contains_key(&range_key) {
            let query = UsageQuery {
                start_ms: spec.start_ms,
                end_ms: spec.end_ms,
                tz_offset_secs: 0,
                precision: Day,
                filter: UsageFilter {
                    machine: None,
                    harness: Some(spec.harness.code().to_string()),
                    model: None,
                    project: None,
                },
            };
            let Ok(fetched) = query_usage_analytics(conn, &query, now_ms) else {
                continue;
            };
            report_cache.insert(range_key, fetched);
        }
        let Some(report) = report_cache.get(&range_key) else {
            continue;
        };
        let mut cost_micros: u64 = 0;
        let mut tokens: u64 = 0;
        for row in &report.by_model {
            if spec.model_family.matches_model(&row.key) {
                cost_micros = cost_micros.saturating_add(row.agg.cost_micros);
                tokens = tokens.saturating_add(row.agg.total_tokens());
            }
        }
        out.insert(
            spec.cache_key.clone(),
            QuotaWindowUsageSample {
                cost_micros,
                tokens,
            },
        );
    }
    out
}

#[derive(Default)]
pub(crate) struct UsageState {
    selection: Selection,
    report: Option<Arc<Report>>,
    quota_samples: BTreeMap<String, QuotaWindowUsageSample>,
    last_agy_quota: Option<AgyQuotaSnapshot>,
    last_codex_rate_limits: Option<CodexRateLimitsSnapshot>,
    tab: Tab,
    sort: Sort,
    expanded: bool,
    tokens: bool,
    stacked: bool,
    chart_scroll: ScrollHandle,
    scan: Option<Task<()>>,
    cancel: Arc<AtomicBool>,
    progress: Option<UsageScanProgress>,
    query: Option<Task<()>>,
    new_events: usize,
    scan_error: Option<String>,
    query_error: Option<String>,
    notice: Option<String>,
}

impl Drop for UsageState {
    fn drop(&mut self) {
        self.stop();
    }
}

impl UsageState {
    pub(crate) fn stop(&mut self) {
        self.cancel.store(true, AtomicOrdering::Relaxed);
        self.scan = None;
        self.query = None;
        self.progress = None;
    }

    pub(crate) fn refresh(
        &mut self,
        agy_quota: Option<AgyQuotaSnapshot>,
        codex_rate_limits: Option<CodexRateLimitsSnapshot>,
        cx: &mut Context<SettingsWindow>,
    ) {
        self.last_agy_quota = agy_quota;
        self.last_codex_rate_limits = codex_rate_limits;
        if self.scan.is_some() {
            return;
        }
        self.scan_error = None;
        self.progress = None;
        self.cancel = Arc::new(AtomicBool::new(false));
        let cancel = self.cancel.clone();
        self.requery(cx);
        self.scan = Some(cx.spawn(async move |weak, cx| {
            let (tx, rx) = flume::bounded(1);
            let worker = cx.background_executor().spawn(async move {
                let mut conn = open_ledger()?;
                let catalog = ModelPriceCatalog::load_default();
                let mut last = Instant::now();
                scan_local_usage_sources(&mut conn, &catalog, &cancel, &mut |p| {
                    if p.done == 1
                        || p.done == p.total
                        || last.elapsed() >= Duration::from_millis(100)
                    {
                        let _ = tx.try_send(p);
                        last = Instant::now();
                    }
                })
            });
            while let Ok(p) = rx.recv_async().await {
                if weak
                    .update(cx, |this, cx| {
                        this.usage.progress = Some(p);
                        cx.notify();
                    })
                    .is_err()
                {
                    return;
                }
            }
            let result = worker.await;
            let _ = weak.update(cx, |this, cx| {
                let state = &mut this.usage;
                state.scan = None;
                state.progress = None;
                match result {
                    Ok(summary) => state.new_events = summary.new_events,
                    Err(e) => state.scan_error = Some(format!("扫描失败 · {e}")),
                }
                state.requery(cx);
            });
        }));
        cx.notify();
    }

    pub(crate) fn requery_with_quota(
        &mut self,
        agy_quota: Option<AgyQuotaSnapshot>,
        codex_rate_limits: Option<CodexRateLimitsSnapshot>,
        cx: &mut Context<SettingsWindow>,
    ) {
        self.last_agy_quota = agy_quota;
        self.last_codex_rate_limits = codex_rate_limits;
        self.requery(cx);
    }

    fn change(&mut self, cx: &mut Context<SettingsWindow>) {
        self.expanded = false;
        self.notice = None;
        self.requery(cx);
    }

    fn requery(&mut self, cx: &mut Context<SettingsWindow>) {
        let selection = self.selection.clone();
        let agy_quota = self.last_agy_quota.clone();
        let codex_rate_limits = self.last_codex_rate_limits.clone();
        self.query_error = None;
        // Replacing the foreground task drops its receiver, so stale results cannot win.
        self.query = Some(cx.spawn(async move |weak, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    let conn = open_ledger()?;
                    let now = unix_epoch_ms();
                    let quota_samples = query_quota_samples_in_conn(
                        &conn,
                        agy_quota.as_ref(),
                        codex_rate_limits.as_ref(),
                        now,
                    );
                    let report = load_report(conn, selection, now)?;
                    Ok::<_, String>((report, quota_samples))
                })
                .await;
            let _ = weak.update(cx, |this, cx| {
                let state = &mut this.usage;
                state.query = None;
                match result {
                    Ok((report, quota_samples)) => {
                        if state.selection.manual == Some(Hour) && !hour_allowed(report.span) {
                            state.selection.manual = None;
                            state.notice = Some("跨度超过 31 天，已恢复自动精度".into());
                        }
                        if state.selection.preset == Preset::Custom {
                            state.selection.custom = Some(report.days);
                        }
                        if report.data.buckets.len() > 120 {
                            state
                                .chart_scroll
                                .scroll_to_item(report.data.buckets.len() - 1);
                        }
                        state.report = Some(Arc::new(report));
                        state.quota_samples = quota_samples;
                    }
                    Err(e) => {
                        state.report = None;
                        state.query_error = Some(format!("查询失败 · {e}"));
                    }
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn export_csv(&self, cx: &mut Context<SettingsWindow>) {
        let Some(report) = self.report.clone() else {
            return;
        };
        let (tab, sort) = (self.tab, self.sort);
        cx.spawn(async move |weak, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { export(&report, tab, sort) })
                .await;
            let _ = weak.update(cx, |this, cx| {
                this.usage.notice = Some(result.unwrap_or_else(|e| e));
                cx.notify();
            });
        })
        .detach();
    }

    fn select_row(&mut self, tab: Tab, key: &str, cx: &mut Context<SettingsWindow>) {
        self.tab = drill(&mut self.selection.filter, tab, key);
        self.change(cx);
    }
}

fn usd(micros: u64) -> String {
    let dollars = micros as f64 / 1_000_000.;
    if micros > 0 && micros < 100 {
        "<$0.0001".into()
    } else if micros > 0 && micros < 10_000 {
        format!("${dollars:.4}")
    } else {
        format!("${dollars:.2}")
    }
}

fn cost(a: &UsageAgg) -> String {
    if a.requests == 0 {
        "—".into()
    } else if a.unpriced_requests == a.requests {
        "未定价".into()
    } else if a.unpriced_requests > 0 {
        format!("{}*", usd(a.cost_micros))
    } else {
        usd(a.cost_micros)
    }
}

fn compact(n: u64) -> String {
    if n >= 100_000_000 {
        format!("{:.2} 亿", n as f64 / 1e8)
    } else if n >= 10_000 {
        format!("{:.2} 万", n as f64 / 1e4)
    } else {
        n.to_string()
    }
}

fn percent(permille: u16) -> String {
    format!("{:.1}%", f32::from(permille) / 10.)
}

fn row() -> Div {
    div().flex().items_center().gap(px(8.))
}

fn card(theme: &GpuiTheme) -> Div {
    div()
        .flex()
        .flex_col()
        .gap(px(10.))
        .flex_shrink_0()
        .rounded(theme.r_control)
        .bg(theme.panel)
        .border_1()
        .border_color(theme.line)
        .p(px(14.))
}

fn title(theme: &GpuiTheme, text: impl Into<gpui::SharedString>) -> Div {
    div()
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(theme.text)
        .child(text.into())
}

fn button(
    theme: &GpuiTheme,
    id: impl Into<gpui::ElementId>,
    label: impl Into<gpui::SharedString>,
    selected: bool,
) -> Stateful<Div> {
    row()
        .id(id)
        .flex_shrink_0()
        .h(px(32.))
        .px(px(9.))
        .justify_center()
        .rounded(theme.r_control)
        .cursor_pointer()
        .border_1()
        .border_color(if selected { theme.brand } else { theme.line })
        .bg(if selected {
            theme.accent_soft
        } else {
            theme.inset
        })
        .text_color(if selected {
            theme.brand
        } else {
            theme.text_muted
        })
        .hover(|s| s.bg(theme.hover))
        .child(label.into())
}

// GPUI positions tooltips against the window edges and only builds their view on hover.
struct Hint(String);

impl Render for Hint {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.global::<GpuiTheme>();
        card(theme)
            .bg(theme.floating)
            .shadow(theme.sh_floating.clone())
            .max_w(px(480.))
            .text_color(theme.text)
            .text_size(px(theme.typo.ui_size.max(15.)))
            .gap(px(4.))
            .children(self.0.lines().map(|s| div().child(s.to_owned())))
    }
}

fn hint(el: Stateful<Div>, text: String) -> Stateful<Div> {
    el.tooltip(move |_, cx| cx.new(|_| Hint(text.clone())).into())
        .tooltip_show_delay(Duration::from_millis(100))
}

fn meter(theme: &GpuiTheme, fraction: f32, color: Hsla) -> Div {
    div()
        .w_full()
        .h(px(6.))
        .rounded_full()
        .overflow_hidden()
        .bg(theme.inset)
        .child(div().h_full().w(relative(fraction.clamp(0., 1.))).bg(color))
}

fn controls(theme: &GpuiTheme, state: &UsageState, cx: &mut Context<SettingsWindow>) -> Div {
    let selection = &state.selection;
    let report = state.report.as_deref();
    let mut presets = row().flex_wrap().gap(px(3.));
    for (i, (preset, label)) in [
        (Preset::Today, "今天"),
        (Preset::Week, "近 7 天"),
        (Preset::Thirty, "近 30 天"),
        (Preset::ThisMonth, "本月"),
        (Preset::All, "全部"),
        (Preset::Custom, "自定义"),
    ]
    .into_iter()
    .enumerate()
    {
        presets = presets.child(
            button(theme, ("usage-range", i), label, selection.preset == preset).on_click(
                cx.listener(move |this, _, _, cx| {
                    let s = &mut this.usage;
                    if preset == Preset::Custom && s.selection.custom.is_none() {
                        s.selection.custom = s.report.as_ref().map(|r| r.days);
                    }
                    s.selection.preset = preset;
                    s.change(cx);
                }),
            ),
        );
    }
    let mut precision = row().gap(px(3.)).child("精度 ");
    for (i, (p, label)) in [(Hour, "时"), (Day, "天"), (Month, "月")]
        .into_iter()
        .enumerate()
    {
        let disabled = p == Hour && report.is_some_and(|r| !hour_allowed(r.span));
        let el = button(
            theme,
            ("usage-precision", i),
            label,
            report.is_some_and(|r| r.precision == p),
        );
        precision = precision.child(if disabled {
            hint(
                el.cursor_default().opacity(0.55),
                "按小时统计最多支持 31 天".into(),
            )
        } else {
            el.on_click(cx.listener(move |this, _, _, cx| {
                let s = &mut this.usage;
                s.selection.manual = s
                    .report
                    .as_ref()
                    .and_then(|r| (recommend(r.span) != p).then_some(p));
                s.change(cx);
            }))
        });
    }
    if selection.manual.is_some() {
        precision = precision.child(button(theme, "usage-auto", "恢复自动", false).on_click(
            cx.listener(|this, _, _, cx| {
                this.usage.selection.manual = None;
                this.usage.change(cx);
            }),
        ));
    }
    let progress = state.progress.as_ref();
    let status = if let Some(p) = progress {
        format!("扫描 {}/{}", p.done, p.total)
    } else if state.scan.is_some() {
        "正在读取本地会话".into()
    } else if state.query.is_some() {
        "汇总中…".into()
    } else {
        report.map_or_else(String::new, |r| format!("更新于 {}", r.updated))
    };
    let actions = row()
        .flex_wrap()
        .child(hint(
            div()
                .id("usage-status")
                .w(px(150.))
                .truncate()
                .text_color(theme.text_faint)
                .child(status),
            format!(
                "本次扫描新增 {} 条请求",
                progress.map_or(state.new_events, |p| p.new_events)
            ),
        ))
        .child(
            button(theme, "usage-csv", "导出 CSV", false)
                .when(report.is_none() || state.query.is_some(), |b| {
                    b.opacity(0.5).cursor_default()
                })
                .when(report.is_some() && state.query.is_none(), |b| {
                    b.on_click(cx.listener(|this, _, _, cx| {
                        this.usage.export_csv(cx);
                    }))
                }),
        )
        .child(
            button(theme, "usage-refresh", "刷新", false).on_click(cx.listener(
                |this, _, _, cx| {
                    let agy = this.snapshot.agy_quota.clone();
                    let codex = this.snapshot.codex_rate_limits.clone();
                    this.usage.refresh(agy, codex, cx);
                },
            )),
        );
    let mut filters = row().flex_wrap().min_h(px(32.));
    for (i, tab) in Tab::ALL.into_iter().enumerate() {
        if let Some(key) = tab.selected(&selection.filter) {
            let label = if key.is_empty() { "未知" } else { key };
            let full = format!("{} · {label}", tab.label());
            let key = key.to_owned();
            let chip = button(theme, ("usage-filter", i), "", true)
                .gap(px(4.))
                .child(div().max_w(px(175.)).truncate().child(full.clone()))
                .child("×")
                .on_click(cx.listener(move |this, _, _, cx| {
                    drill(&mut this.usage.selection.filter, tab, &key);
                    this.usage.change(cx);
                }));
            filters = filters.child(hint(chip, full));
        }
    }
    if selection.filter != UsageFilter::default() {
        filters = filters.child(button(theme, "usage-clear", "清除筛选", false).on_click(
            cx.listener(|this, _, _, cx| {
                this.usage.selection.filter = UsageFilter::default();
                this.usage.change(cx);
            }),
        ));
    } else {
        filters = filters.child("点击明细行可下钻筛选");
    }
    let mut second = row().flex_wrap().justify_between().child(filters);
    if let Some(r) = report {
        if selection.preset == Preset::Custom {
            let mut dates = row().flex_wrap();
            for i in 0..2 {
                let mut field = row().gap(px(4.)).child(if i == 0 { "从" } else { "至" });
                for (j, (delta, label)) in [(-30, "«"), (-1, "−"), (1, "+"), (30, "»")]
                    .into_iter()
                    .enumerate()
                {
                    if j == 2 {
                        field = field.child(title(theme, r.dates[i].clone()));
                    }
                    field = field.child(hint(
                        button(theme, ("usage-step", 4 * i + j), label, false).on_click(
                            cx.listener(move |this, _, _, cx| {
                                let s = &mut this.usage;
                                if let Some(days) = &mut s.selection.custom {
                                    days[i] += delta * DAY;
                                    days.sort();
                                    s.change(cx);
                                }
                            }),
                        ),
                        format!("{delta:+} 天"),
                    ));
                }
                dates = dates.child(field);
            }
            second = second.child(dates);
        } else {
            second = second.child(format!("{}  –  {}", r.dates[0], r.dates[1]));
        }
    }
    let mut panel = card(theme)
        .relative()
        .py(px(10.))
        .child(
            row()
                .flex_wrap()
                .justify_between()
                .child(presets)
                .child(precision)
                .child(actions),
        )
        .child(second);
    if state.scan.is_some() || state.query.is_some() {
        let fraction = progress.map_or(0.18, |p| p.done as f32 / p.total.max(1) as f32);
        panel = panel.child(
            div()
                .absolute()
                .bottom_0()
                .left_0()
                .h(px(2.))
                .w(relative(fraction.max(0.02)))
                .bg(theme.brand),
        );
    }
    panel
}

fn kpis(theme: &GpuiTheme, report: &Report, narrow: bool) -> Div {
    let a = &report.data.totals;
    let priced = a.requests.saturating_sub(a.unpriced_requests);
    let avg = |n: u64, d: u64| n.checked_div(d).map(usd).unwrap_or_else(|| "—".into());
    let days = ((report.days[1] - report.days[0]) / DAY + 1) as u64;
    let comparison = match report.data.previous.as_ref() {
        None => "无对比周期".into(),
        Some(prev) if prev.unpriced_requests > 0 || a.unpriced_requests > 0 => "环比不可用".into(),
        Some(prev) if prev.cost_micros > 0 => format!(
            "环比 {:+.1}%",
            (a.cost_micros as f64 / prev.cost_micros as f64 - 1.) * 100.
        ),
        _ => "上期无费用".into(),
    };
    let value = |s: String| {
        title(theme, s)
            .text_size(px(theme.typo.ui_size.max(15.) * 2.))
            .truncate()
    };
    let base = || {
        card(theme)
            .min_w(px(0.))
            .when(!narrow, |c| c.flex_1())
            .when(narrow, |c| c.w_full())
    };
    let footer = || {
        row()
            .flex_wrap()
            .justify_between()
            .border_t_1()
            .border_color(theme.line)
            .pt(px(8.))
    };
    let mut fees = base()
        .child(
            row()
                .justify_between()
                .child(title(theme, "总费用"))
                .child(comparison),
        )
        .child(value(cost(a)));
    if a.unpriced_requests > 0 {
        fees = fees.child(hint(
            div()
                .id("usage-unpriced")
                .text_color(theme.caution)
                .child(format!(
                    "含 {} 条未定价 · * 仅计已定价请求",
                    a.unpriced_requests
                )),
            format!("未定价模型\n{}", report.data.unpriced_models.join("、")),
        ));
    } else {
        fees = fees.child("按请求估算 · USD");
    }
    let daily = if priced > 0 {
        avg(a.cost_micros, days)
    } else {
        "—".into()
    };
    let saved = if priced > 0 {
        usd(a.cache_saved_micros)
    } else {
        "—".into()
    };
    fees = fees.child(div().flex_1()).child(
        footer()
            .child(format!("缓存节省 ≈ {saved}"))
            .child(format!("日均 {daily}")),
    );

    let total = a.total_tokens();
    let mut bar = row()
        .gap(px(0.))
        .h(px(7.))
        .rounded_full()
        .overflow_hidden()
        .bg(theme.inset);
    let mut legend = footer().gap(px(4.));
    for (label, n, color) in [
        (
            "未缓存输入",
            a.input_uncached,
            theme.category_color(ToolCategory::Read),
        ),
        (
            "缓存读写",
            a.cache_read + a.cache_write,
            theme.category_color(ToolCategory::Agent).opacity(0.65),
        ),
        ("输出", a.output, theme.brand),
    ] {
        let fraction = n as f32 / total.max(1) as f32;
        bar = bar.child(div().h_full().w(relative(fraction)).bg(color));
        legend = legend.child(
            div()
                .child(row().gap(px(4.)).child(dot(color)).child(label))
                .child(title(
                    theme,
                    format!("{} · {:.0}%", compact(n), fraction * 100.),
                )),
        );
    }
    let tokens = base()
        .child(title(theme, "总 Token"))
        .child(
            row()
                .flex_wrap()
                .child(value(compact(total)))
                .when(total >= 10_000, |r| r.child(total.to_string())),
        )
        .child(bar)
        .child(div().flex_1())
        .child(legend);
    let hit = a.cache_hit_permille();
    let hit_card = base()
        .child(title(theme, "缓存命中率"))
        .child(value(if a.input_uncached + a.cache_read == 0 {
            "—".into()
        } else {
            percent(hit)
        }))
        .child(meter(theme, f32::from(hit) / 1000., theme.good))
        .child(div().flex_1())
        .child(
            footer()
                .child(format!("{} 次请求", a.requests))
                .child(format!("{} 个活跃会话", a.session_count)),
        )
        .child(
            row()
                .flex_wrap()
                .justify_between()
                .child(format!(
                    "单轮 {} Token",
                    total
                        .checked_div(a.requests)
                        .map(compact)
                        .unwrap_or_else(|| "—".into())
                ))
                .child(format!(
                    "{} {}",
                    if a.unpriced_requests > 0 {
                        "已定价单轮"
                    } else {
                        "单轮费用"
                    },
                    avg(a.cost_micros, priced)
                )),
        );
    div()
        .flex()
        .gap(px(16.))
        .flex_shrink_0()
        .when(narrow, |d| d.flex_col())
        .child(fees)
        .child(tokens)
        .child(hit_card)
}

fn dot(color: Hsla) -> Div {
    div().size(px(8.)).rounded_full().bg(color).flex_shrink_0()
}

fn harness_color(theme: &GpuiTheme, key: &str) -> Hsla {
    match key {
        "codex" => theme.category_color(ToolCategory::Exec),
        "agy" => theme.category_color(ToolCategory::Web),
        "pi" => theme.signal_idle,
        _ => theme.brand,
    }
}

fn bucket_hint(report: &Report, index: usize, stacked: bool) -> String {
    let b = &report.data.buckets[index];
    let a = &b.agg;
    let part = |amount| {
        if a.requests == a.unpriced_requests {
            "—".to_owned()
        } else {
            usd(amount)
        }
    };
    let mut tip = format!(
        "{}{}\n{}  ·  {} Token\n未缓存输入  {}  ·  {}\n缓存读取 {}  /  写入 {}  ·  {}\n输出  {}  ·  {}\n{} 次请求  ·  命中 {}  ·  {} 个会话",
        b.full_label,
        if b.partial { " · 进行中" } else { "" },
        cost(a),
        a.total_tokens(),
        a.input_uncached,
        part(a.cost_in_micros),
        a.cache_read,
        a.cache_write,
        part(a.cost_cache_micros),
        a.output,
        part(a.cost_out_micros),
        a.requests,
        percent(a.cache_hit_permille()),
        a.session_count
    );
    if a.unpriced_requests > 0 {
        tip.push_str(&format!(
            "\n含 {} 条未定价，仅汇总已知费用",
            a.unpriced_requests
        ));
    }
    if stacked {
        for (h, series) in report.data.by_harness.iter().zip(&report.series) {
            let a = &series[index];
            tip.push_str(&format!(
                "\n{}  ·  {}  ·  {} Token",
                h.label,
                cost(a),
                a.total_tokens()
            ));
        }
    }
    tip
}

fn chart(
    theme: &GpuiTheme,
    state: &UsageState,
    report: &Arc<Report>,
    width: f32,
    cx: &mut Context<SettingsWindow>,
) -> Div {
    let data = &report.data;
    let metric = if state.tokens {
        Column::Tokens
    } else {
        Column::Cost
    };
    let mut legend = row().flex_wrap().child(title(theme, "用量趋势"));
    if state.stacked {
        for h in &data.by_harness {
            legend = legend.child(
                row()
                    .gap(px(4.))
                    .child(dot(harness_color(theme, &h.key)))
                    .child(h.label.clone()),
            );
        }
    }
    if data.buckets.last().is_some_and(|b| b.partial) {
        legend = legend.child(div().text_color(theme.text_faint).child("浅色为进行中"));
    }
    let mut toggles = row().flex_wrap().gap(px(4.));
    for (i, (label, selected)) in [
        ("费用", !state.tokens),
        ("Token", state.tokens),
        ("总量", !state.stacked),
        ("按 Harness 堆叠", state.stacked),
    ]
    .into_iter()
    .enumerate()
    {
        toggles = toggles.child(
            button(theme, ("usage-chart-switch", i), label, selected)
                .when(i == 2, |b| b.ml(px(8.)))
                .on_click(cx.listener(move |this, _, _, cx| {
                    if i < 2 {
                        this.usage.tokens = i == 1;
                    } else {
                        this.usage.stacked = i == 3;
                    }
                    cx.notify();
                })),
        );
    }
    let panel = card(theme).child(
        row()
            .flex_wrap()
            .justify_between()
            .child(legend)
            .child(toggles),
    );
    let peak = data
        .buckets
        .iter()
        .map(|b| metric.value(&b.agg))
        .max()
        .unwrap_or(0);
    if peak == 0 {
        let message = if data.totals.requests == 0 {
            "该时间段与筛选条件下没有用量记录"
        } else if !state.tokens && data.totals.unpriced_requests == data.totals.requests {
            "当前请求均未定价，请切换至 Token 查看趋势"
        } else {
            "该时段所选指标为零"
        };
        return panel.child(
            row()
                .h(px(160.))
                .justify_center()
                .flex_wrap()
                .child(message)
                .when(state.selection.filter != UsageFilter::default(), |r| {
                    r.child(
                        button(theme, "usage-empty-clear", "清除筛选", false).on_click(
                            cx.listener(|this, _, _, cx| {
                                this.usage.selection.filter = UsageFilter::default();
                                this.usage.change(cx);
                            }),
                        ),
                    )
                }),
        );
    }
    let unit = 10_f64.powf((peak as f64 / 4.).log10().floor());
    let step = [1., 2., 2.5, 5., 10.]
        .into_iter()
        .map(|n: f64| (n * unit).ceil() as u64)
        .find(|n| *n >= peak.div_ceil(4))
        .unwrap_or(peak);
    let ceiling = step.saturating_mul(4);
    let mut axis = div()
        .w(px(100.))
        .h(px(184.))
        .flex_shrink_0()
        .flex()
        .flex_col()
        .justify_between();
    for i in (0..=4).rev() {
        let tick = step.saturating_mul(i);
        axis = axis.child(div().text_right().child(if state.tokens {
            compact(tick)
        } else {
            usd(tick)
        }));
    }
    let n = data.buckets.len();
    let dense = n > 120;
    let slot = if dense {
        16.
    } else {
        ((width - 155.) / n as f32).max(5.)
    };
    let stride = (76_f32 / slot).ceil() as usize;
    let mut bars = div()
        .id("usage-bars")
        .flex()
        .min_w(px(0.))
        .flex_1()
        .h(px(192.))
        .overflow_x_scroll()
        .track_scroll(&state.chart_scroll);
    for (i, b) in data.buckets.iter().enumerate() {
        let amount = metric.value(&b.agg);
        let mut bar = div()
            .flex()
            .flex_col()
            .justify_end()
            .w(relative(0.78))
            .max_w(px(58.))
            .h(relative(amount as f32 / ceiling as f32))
            .when(amount > 0, |d| d.min_h(px(2.)))
            .rounded_t(px(3.))
            .overflow_hidden()
            .when(b.partial, |d| d.opacity(0.48));
        if state.stacked && amount > 0 {
            for (j, h) in data.by_harness.iter().enumerate() {
                let value = report
                    .series
                    .get(j)
                    .map_or(amount, |series| metric.value(&series[i]));
                if value > 0 {
                    bar = bar.child(
                        div()
                            .w_full()
                            .h(relative(value as f32 / amount as f32))
                            .bg(harness_color(theme, &h.key)),
                    );
                }
            }
        } else {
            bar = bar.bg(theme.brand);
        }
        let source = report.clone();
        let stacked = state.stacked;
        let bucket = div()
            .id(("usage-bucket", i))
            .relative()
            .flex()
            .flex_col()
            .when(dense, |d| d.w(px(16.)).flex_shrink_0())
            .when(!dense, |d| d.flex_1().min_w(px(0.)))
            .hover(|s| s.bg(theme.hover))
            .child(
                row()
                    .h(px(164.))
                    .items_end()
                    .justify_center()
                    .border_b_1()
                    .border_color(theme.line_strong)
                    .child(bar),
            )
            .when(
                i % stride == 0 && (i == 0 || slot >= 76. || i + stride <= n),
                |d| {
                    let label = if report.precision == Hour && (i == 0 || b.label == "00:00") {
                        b.full_label.chars().skip(5).take(5).collect::<String>()
                    } else {
                        b.label.clone()
                    };
                    d.child(
                        div()
                            .absolute()
                            .bottom_0()
                            .left_0()
                            .w(px(76.))
                            .when(slot >= 76., |l| l.w_full().text_center())
                            .child(label),
                    )
                },
            )
            .tooltip(move |_, cx| cx.new(|_| Hint(bucket_hint(&source, i, stacked))).into())
            .tooltip_show_delay(Duration::from_millis(60));
        bars = bars.child(bucket);
    }
    let mut plot = div().relative().flex_1().min_w(px(0.)).mt(px(10.)).flex();
    for i in 0..4 {
        plot = plot.child(
            div()
                .absolute()
                .left_0()
                .right_0()
                .top(px(i as f32 * 41.))
                .h(px(1.))
                .bg(theme.line),
        );
    }
    panel.child(
        div()
            .flex()
            .gap(px(10.))
            .child(axis)
            .child(plot.child(bars)),
    )
}

fn cell(text: impl Into<gpui::SharedString>) -> Div {
    div()
        .w(px(99.))
        .flex_shrink_0()
        .text_right()
        .truncate()
        .child(text.into())
}

fn detail_card(
    theme: &GpuiTheme,
    state: &UsageState,
    report: &Report,
    cx: &mut Context<SettingsWindow>,
) -> Div {
    let tab = state.tab;
    let mut tabs = row().flex_wrap().gap(px(4.));
    for (i, t) in Tab::ALL.into_iter().enumerate() {
        let count = t.rows(&report.data).len();
        let label = if t == Tab::Session {
            format!("会话 Top 20 · {count}")
        } else {
            format!("按 {} · {count}", t.label())
        };
        tabs = tabs.child(
            button(theme, ("usage-tab", i), label, t == tab).on_click(cx.listener(
                move |this, _, _, cx| {
                    this.usage.tab = t;
                    this.usage.expanded = false;
                    cx.notify();
                },
            )),
        );
    }
    let mut header = row()
        .h(px(36.))
        .px(px(8.))
        .bg(theme.inset)
        .child(div().flex_1().child(tab.label()))
        .child(div().w(px(135.)).child(if state.tokens {
            "Token 占比"
        } else {
            "费用占比"
        }));
    for (i, (col, label)) in [
        (Column::Requests, "请求数"),
        (Column::Tokens, "Token"),
        (Column::Hit, "缓存命中率"),
        (Column::Cost, "费用"),
    ]
    .into_iter()
    .enumerate()
    {
        if col == Column::Hit {
            for label in ["输入", "缓存读写", "输出"] {
                header = header.child(cell(label));
            }
        }
        let active = state.sort.column == col;
        let arrow = if !active {
            ""
        } else if state.sort.ascending {
            " ↑"
        } else {
            " ↓"
        };
        header = header.child(
            cell(format!("{label}{arrow}"))
                .id(("usage-sort", i))
                .cursor_pointer()
                .when(active, |d| d.text_color(theme.brand))
                .hover(|s| s.text_color(theme.text))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.usage.sort.toggle(col);
                    cx.notify();
                })),
        );
    }
    let mut rows: Vec<_> = tab.rows(&report.data).iter().collect();
    rows.sort_by(|a, b| state.sort.compare(&a.agg, &b.agg));
    let mut table = div()
        .flex_shrink_0()
        .w_full()
        .min_w(px(1090.))
        .flex()
        .flex_col()
        .tab_group()
        .child(header);
    let metrics = |d: Div, a: &UsageAgg| {
        d.child(cell(a.requests.to_string()))
            .child(cell(compact(a.total_tokens())))
            .child(cell(compact(a.input_uncached)))
            .child(cell(compact(a.cache_read + a.cache_write)))
            .child(cell(compact(a.output)))
            .child(cell(percent(a.cache_hit_permille())))
            .child(cell(cost(a)).text_color(theme.text))
    };
    let limit = if state.expanded || tab == Tab::Session {
        rows.len()
    } else {
        8
    };
    for (i, r) in rows.iter().take(limit).enumerate() {
        let key = r.key.clone();
        let active = tab.selected(&state.selection.filter) == Some(key.as_str());
        let share = if state.tokens {
            r.share_token_permille
        } else {
            r.share_cost_permille
        };
        let mut name = row().flex_1().min_w(px(0.));
        if let Some(h) = &r.harness {
            name = name.child(dot(harness_color(theme, h)));
        }
        let sub = match tab {
            Tab::Session => r.subtitle.clone(),
            Tab::Model => r.harness.clone(),
            Tab::Project => Some(format!("{} 个会话", r.agg.session_count)),
            Tab::Harness => None,
        };
        name = name.child(
            div()
                .flex_1()
                .min_w(px(0.))
                .child(title(theme, r.label.clone()).truncate())
                .when_some(sub, |d, text| d.child(div().truncate().child(text))),
        );
        let share_label =
            if !state.tokens && (r.all_unpriced || report.data.totals.cost_micros == 0) {
                "—".into()
            } else {
                percent(share)
            };
        let line = row()
            .px(px(8.))
            .py(px(7.))
            .border_b_1()
            .border_color(theme.line)
            .child(name)
            .child(
                row()
                    .w(px(135.))
                    .child(
                        div()
                            .flex_1()
                            .child(meter(theme, share as f32 / 1000., theme.brand)),
                    )
                    .child(div().w(px(62.)).text_right().child(share_label)),
            );
        let line = metrics(line, &r.agg)
            .id(("usage-detail", i))
            .when(active, |d| d.bg(theme.accent_soft))
            .when(tab != Tab::Session, |d| {
                d.tab_index(i as isize)
                    .cursor_pointer()
                    .hover(|s| s.bg(theme.hover))
                    .focus(|s| s.bg(theme.active))
                    .when(state.query.is_none(), |d| {
                        d.on_click(cx.listener(move |this, _, _, cx| {
                            this.usage.select_row(tab, &key, cx);
                        }))
                    })
            });
        let mut tip = format!(
            "{}\n{} Token  ·  {}",
            r.label,
            r.agg.total_tokens(),
            cost(&r.agg)
        );
        if r.agg.unpriced_requests > 0 {
            tip.push_str(&format!("\n含 {} 条未定价", r.agg.unpriced_requests));
        }
        table = table.child(hint(line, tip));
    }
    if rows.is_empty() {
        table = table.child(div().p(px(16.)).child("暂无明细"));
    } else {
        table = table.child(metrics(
            row()
                .px(px(8.))
                .py(px(8.))
                .bg(theme.inset)
                .child(title(theme, "全部合计").flex_1())
                .child(div().w(px(135.))),
            &report.data.totals,
        ));
    }
    card(theme)
        .child(tabs)
        .child(
            div()
                .id("usage-table")
                .w_full()
                .overflow_x_scroll()
                .child(table),
        )
        .when(rows.len() > 8 && tab != Tab::Session, |d| {
            d.child(
                row().justify_center().child(
                    button(
                        theme,
                        "usage-expand",
                        if state.expanded {
                            "收起".to_owned()
                        } else {
                            format!("展开全部 {} 行", rows.len())
                        },
                        false,
                    )
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.usage.expanded = !this.usage.expanded;
                        cx.notify();
                    })),
                ),
            )
        })
}

fn quota_backcalc_card(
    theme: &GpuiTheme,
    view: &SettingsWindow,
    narrow: bool,
    cx: &mut Context<SettingsWindow>,
) -> Div {
    let snap = view.snapshot();
    let summary = compute_usage_quota_backcalc_summary(
        snap.agy_quota.as_ref(),
        snap.codex_rate_limits.as_ref(),
        &view.usage.quota_samples,
    );

    let header = row()
        .flex_wrap()
        .justify_between()
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(2.))
                .child(title(theme, "账号额度反推（5h 窗口 & 周窗口）"))
                .child(
                    div()
                        .text_size(px(theme.typo.caption_size))
                        .text_color(theme.text_faint)
                        .child("基于 WO-101 反推口径：按窗口内本地估算费用与已用百分比反推剩余美元与总美元估值（仅供参考）"),
                ),
        )
        .child(
            button(theme, "usage-refresh-agy-quota", "刷新 agy 额度", false).on_click(cx.listener(
                |this, _, _, cx| {
                    this.refresh_agy_quota_from_settings(cx);
                },
            )),
        );

    let mut panel = card(theme).child(header);
    if !summary.has_any_account_snapshot {
        return panel.child(
            div()
                .py(px(6.))
                .text_size(px(theme.typo.caption_size))
                .text_color(theme.text_faint)
                .child("尚未获取到账号 5h / 周额度快照（反推待采样）。发起 Codex 会话或点击右侧「刷新 agy 额度」后将自动展示反推估值。"),
        );
    }

    let render_bucket_group = |group_title: &'static str,
                               empty_note: &'static str,
                               rows: &[UsageQuotaBackcalcRow],
                               id_prefix: &'static str| {
        let mut col = div()
            .min_w(px(0.))
            .when(!narrow, |c| c.flex_1())
            .when(narrow, |c| c.w_full())
            .rounded(theme.r_control)
            .bg(theme.inset)
            .border_1()
            .border_color(theme.line)
            .p(px(10.))
            .flex()
            .flex_col()
            .gap(px(8.))
            .child(
                div()
                    .font(theme.fonts.mono_font.clone())
                    .text_size(px(theme.typo.caption_size))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme.text)
                    .pb(px(6.))
                    .border_b_1()
                    .border_color(theme.line)
                    .child(group_title),
            );
        if rows.is_empty() {
            col = col.child(
                div()
                    .py(px(6.))
                    .text_size(px(theme.typo.caption_size))
                    .text_color(theme.text_faint)
                    .child(empty_note),
            );
            return col;
        }
        let len = rows.len();
        for (idx, item) in rows.iter().enumerate() {
            let meter_color = if item.used_percent >= 85 {
                theme.bad
            } else if item.used_percent >= 65 {
                theme.caution
            } else {
                theme.brand
            };
            let backcalc_el = match &item.estimate {
                Some(est) => hint(
                    div()
                        .id(SharedString::from(format!("{id_prefix}-{idx}")))
                        .font(theme.fonts.mono_font.clone())
                        .font_features(theme.tabular_nums())
                        .text_size(px(theme.typo.caption_size))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.brand)
                        .child(est.short_label.clone()),
                    est.tooltip_text.clone(),
                ),
                None => hint(
                    div()
                        .id(SharedString::from(format!("{id_prefix}-{idx}")))
                        .text_size(px(theme.typo.caption_size))
                        .text_color(theme.text_faint)
                        .child("反推待采样"),
                    "当前窗口已用不足 1% 或本地费用低于 $0.01，数据不足暂不反推".to_string(),
                ),
            };
            col = col.child(
                div()
                    .pb(if idx + 1 == len { px(0.) } else { px(8.) })
                    .when(idx + 1 < len, |r| r.border_b_1().border_color(theme.line))
                    .flex()
                    .flex_col()
                    .gap(px(4.))
                    .child(
                        row()
                            .justify_between()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(0.))
                                    .truncate()
                                    .text_size(px(theme.typo.caption_size))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(theme.text)
                                    .child(format!("{} · {}", item.account_label, item.window_label)),
                            )
                            .child(
                                div()
                                    .font(theme.fonts.mono_font.clone())
                                    .font_features(theme.tabular_nums())
                                    .text_size(px(theme.typo.caption_size))
                                    .text_color(theme.text_muted)
                                    .child(format!(
                                        "已用 {}% · 剩余 {}%",
                                        item.used_percent, item.remaining_percent
                                    )),
                            ),
                    )
                    .child(meter(theme, f32::from(item.used_percent) / 100.0, meter_color))
                    .child(
                        row()
                            .justify_between()
                            .child(
                                div()
                                    .font(theme.fonts.mono_font.clone())
                                    .font_features(theme.tabular_nums())
                                    .text_size(px(theme.typo.caption_size))
                                    .text_color(theme.text_faint)
                                    .child(if item.spent_usd >= 0.01 {
                                        format!("本窗口本地已耗 ${:.2}", item.spent_usd)
                                    } else {
                                        "本窗口本地采样 <$0.01".to_string()
                                    }),
                            )
                            .child(backcalc_el),
                    ),
            );
        }
        col
    };

    let mut columns = div()
        .flex()
        .gap(px(12.))
        .when(narrow, |d| d.flex_col());

    if !summary.five_hour_rows.is_empty() {
        columns = columns.child(render_bucket_group(
            "5h 额度窗口反推",
            "无 5h 额度窗口",
            &summary.five_hour_rows,
            "usage-backcalc-5h",
        ));
    }

    if !summary.weekly_rows.is_empty() {
        columns = columns.child(render_bucket_group(
            "周额度窗口反推（7d / weekly）",
            "无周窗口",
            &summary.weekly_rows,
            "usage-backcalc-weekly",
        ));
    } else {
        columns = columns.child(render_bucket_group(
            "周额度窗口反推（7d / weekly）",
            "当前账号无周窗口（7d）",
            &summary.weekly_rows,
            "usage-backcalc-weekly",
        ));
    }

    panel = panel.child(columns);
    panel
}

pub(crate) fn pinned(window: &Window) -> bool {
    let size = window.viewport_size();
    f32::from(size.width) >= 1050. && f32::from(size.height) >= 650.
}

pub(super) fn render_page(
    theme: &GpuiTheme,
    view: &SettingsWindow,
    window: &mut Window,
    cx: &mut Context<SettingsWindow>,
) -> Div {
    let state = &view.usage;
    let fixed = pinned(window);
    let width = f32::from(window.viewport_size().width) - crate::settings::SETTINGS_NAV_WIDTH - 40.;
    let mut content = div()
        .id("usage-content")
        .flex()
        .flex_col()
        .gap(px(16.))
        .when(fixed, |d| d.flex_1().min_h(px(0.)).overflow_y_scroll())
        .when(!fixed, |d| d.flex_shrink_0());
    if let Some(error) = state.query_error.as_ref().or(state.scan_error.as_ref()) {
        content = content.child(div().text_color(theme.bad).child(error.clone()));
    }
    if let Some(report) = &state.report {
        content = content
            .child(kpis(theme, report, width < 920.))
            .child(quota_backcalc_card(theme, view, width < 920., cx))
            .child(chart(theme, state, report, width, cx))
            .child(detail_card(theme, state, report, cx));
    } else if state.query.is_some() {
        content = content
            .child(quota_backcalc_card(theme, view, width < 920., cx))
            .child(card(theme).child("正在汇总本地用量…"));
    } else {
        content = content.child(quota_backcalc_card(theme, view, width < 920., cx));
    }
    div()
        .flex()
        .flex_col()
        .gap(px(16.))
        .text_size(px(theme.typo.ui_size.max(15.)))
        .text_color(theme.text_muted)
        .when(fixed, |d| d.flex_1().min_h(px(0.)))
        .when(!fixed, |d| d.flex_shrink_0())
        .child(controls(theme, state, cx))
        .when_some(state.notice.as_ref(), |d, notice| {
            d.child(hint(
                div()
                    .id("usage-notice")
                    .text_color(theme.brand)
                    .truncate()
                    .child(notice.clone()),
                notice.clone(),
            ))
        })
        .child(content)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn harness_stacks_match_each_bucket_including_unpriced_tokens() {
        let conn = Connection::open_in_memory().unwrap();
        ensure_usage_ledger_schema(&conn).unwrap();
        conn.execute_batch(
            "
            INSERT INTO usage_sources(id,harness,path) VALUES (1,'codex','a'),(2,'pi','b');
            INSERT INTO usage_events(source_id,native_session,seq,ts_ms,harness,
                input_uncached,output,cost_micros) VALUES
                (1,'a',1,1700000000000,'codex',10,4,100),
                (2,'b',1,1700000000000,'pi',5,6,NULL),
                (2,'b',2,1700003600000,'pi',2,3,30);
        ",
        )
        .unwrap();
        let selection = Selection {
            manual: Some(Hour),
            ..Default::default()
        };
        let report = load_report(conn, selection, 1_700_004_000_000).unwrap();
        assert_eq!(report.series.len(), 2);
        assert_eq!(report.data.totals.total_tokens(), 30);
        assert_eq!(report.data.totals.unpriced_requests, 1);
        for (i, b) in report.data.buckets.iter().enumerate() {
            for column in [Column::Tokens, Column::Cost] {
                let sum: u64 = report.series.iter().map(|s| column.value(&s[i])).sum();
                assert_eq!(sum, column.value(&b.agg));
            }
        }
    }

    #[test]
    fn local_presets_include_today_and_custom_end_is_inclusive() {
        let now = 40 * DAY + DAY / 2;
        let bounds = |preset, custom| range(preset, custom, now, 31 * DAY, 3 * DAY + 1);
        assert_eq!(bounds(Preset::Today, None), [40 * DAY, now]);
        assert_eq!(bounds(Preset::Week, None), [34 * DAY, now]);
        assert_eq!(bounds(Preset::Thirty, None), [11 * DAY, now]);
        assert_eq!(bounds(Preset::ThisMonth, None), [31 * DAY, now]);
        assert_eq!(bounds(Preset::All, None), [3 * DAY, now]);
        assert_eq!(
            bounds(Preset::Custom, Some([20 * DAY, 23 * DAY])),
            [20 * DAY, 24 * DAY]
        );
        assert_eq!(
            bounds(Preset::Custom, Some([41 * DAY, 38 * DAY])),
            [38 * DAY, now]
        );
    }

    #[test]
    fn precision_limits_match_core_validation() {
        assert_eq!(recommend(2 * DAY), Hour);
        assert_eq!(recommend(2 * DAY + 1), Day);
        assert_eq!(recommend(91 * DAY), Day);
        assert_eq!(recommend(91 * DAY + 1), Month);
        for span in [31 * DAY, 31 * DAY + 1] {
            let query = UsageQuery {
                start_ms: 0,
                end_ms: span,
                tz_offset_secs: 0,
                precision: Hour,
                filter: UsageFilter::default(),
            };
            assert_eq!(hour_allowed(span), query.validate().is_ok());
            assert_eq!(
                resolve_precision(span, Some(Hour)),
                if span == 31 * DAY { Hour } else { Day }
            );
        }
    }

    #[test]
    fn sorting_reverses_and_switching_columns_returns_to_descending() {
        let a = UsageAgg {
            cost_micros: 1,
            requests: 3,
            cache_read: 20,
            ..Default::default()
        };
        let b = UsageAgg {
            cost_micros: 2,
            requests: 2,
            input_uncached: 10,
            ..Default::default()
        };
        let mut sort = Sort::default();
        assert!(sort.compare(&a, &b).is_gt());
        sort.toggle(Column::Cost);
        assert!(sort.compare(&a, &b).is_lt());
        for column in [Column::Requests, Column::Tokens, Column::Hit] {
            sort.toggle(column);
            assert!(sort.compare(&a, &b).is_lt());
        }
    }

    #[test]
    fn drill_advances_and_selected_rows_toggle_off() {
        let mut filters = UsageFilter::default();
        assert_eq!(drill(&mut filters, Tab::Harness, "codex"), Tab::Model);
        assert_eq!(drill(&mut filters, Tab::Model, "gpt"), Tab::Project);
        assert_eq!(drill(&mut filters, Tab::Project, ""), Tab::Session);
        assert_eq!(filters.project.as_deref(), Some(""));
        assert_eq!(drill(&mut filters, Tab::Project, ""), Tab::Project);
        assert!(filters.project.is_none());
        drill(&mut filters, Tab::Harness, "pi");
        assert!(filters.model.is_none());
        assert_eq!(drill(&mut filters, Tab::Harness, "pi"), Tab::Harness);
        assert_eq!(filters, UsageFilter::default());
    }

    #[test]
    fn usage_text_respects_the_font_floor() {
        let production = include_str!("usage.rs")
            .split("#[cfg(test)]")
            .next()
            .unwrap();
        for line in production
            .lines()
            .filter(|line| line.contains(".text_size("))
        {
            assert!(line.contains("theme.typo.ui_size.max(15.)"), "{line}");
        }
    }

    #[test]
    fn missing_prices_never_read_as_zero() {
        let mut a = UsageAgg {
            requests: 2,
            unpriced_requests: 2,
            ..Default::default()
        };
        assert_eq!(cost(&a), "未定价");
        a.unpriced_requests = 1;
        a.cost_micros = 1_250_000;
        assert_eq!(cost(&a), "$1.25*");
    }
}
