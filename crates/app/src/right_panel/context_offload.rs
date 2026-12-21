//! Right-panel `上下文` Tab section for `billion-context` (`bili`) context offloading (`WO-023`).
//!
//! Design invariants:
//! - Minimal, restrained default-visible overview (status dot pill, refresh/dashboard/config
//!   toggles, honest session compression metrics without fabricating `0%`, independent
//!   `前缀缓存（bili）` label).
//! - Default-collapsed configuration drawer: master toggle, Managed (`18787`) vs External endpoint
//!   (explicit `Input::text_size` for `wo_003`), compact amber install hint + copy command when
//!   `bili` is not detected, and per-engine switches.
//! - High-risk 2-step confirmation with mandatory 5-second cooldown countdown for `agy`
//!   (`⚠ 非官方钩子`, default off) and `Codex` (`⚠ 本地 MITM`, default off).
//! - Reuses `WorkbenchShell::reclaim_idle_process` (`UiCommand::ReclaimIdleProcess`) when
//!   `bili_harness_needs_restart[harness]` is `true`.

use std::time::{Duration, Instant};

use gpui::{
    Context, Entity, FontWeight, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, Task, div, prelude::FluentBuilder as _, px, svg,
};
use gpui_component::input::{Input, InputState};
use gpui_kit_assets::IconName;
use workbench_core::model::{
    BiliHarnessStrategy, BiliOffloadStats, BiliRouteState, BiliRunMode, BiliServiceStatus,
    DEFAULT_BILI_MANAGED_PORT, HarnessKind, WorkbenchStore, format_compact_tokens,
    format_permille_percent, recommended_bili_install_command,
};
use workbench_core::theme::SignalPriority;

use crate::composer::usage_bar::{
    ContextOffloadPhase, ContextOffloadView, format_signed_savings_detail, resolve_offload_phase,
};
use crate::layout::WorkbenchShell;
use crate::theme::GpuiTheme;

/// Mandatory cooldown duration (in whole seconds) before a user can confirm enabling `agy` or
/// `Codex` high-risk `bili` offloading.
pub const RISK_CONFIRM_COOLDOWN_SECS: u64 = 5;

/// Prominent disclaimer headline shown inside the high-risk 2-step confirmation card.
pub const RISK_DISCLAIMER_HEADLINE: &str =
    "封号风险自担，与软件作者无关 · 强烈建议仅使用小号开启";

/// Active inline high-risk confirmation state for `agy` or `Codex` (`WO-023`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RiskConfirmState {
    pub harness: HarnessKind,
    pub started_at: Instant,
    pub cooldown_secs: u64,
}

impl RiskConfirmState {
    /// Starts a new 5-second mandatory cooldown confirmation for `harness`.
    pub fn start(harness: HarnessKind, now: Instant) -> Self {
        Self {
            harness,
            started_at: now,
            cooldown_secs: RISK_CONFIRM_COOLDOWN_SECS,
        }
    }

    /// Returns remaining whole seconds (`5..=0`), rounded up so confirmation stays strictly blocked
    /// until the entire 5.0-second cooldown has elapsed.
    pub fn remaining_secs(&self, now: Instant) -> u64 {
        let elapsed = now.saturating_duration_since(self.started_at);
        let total = Duration::from_secs(self.cooldown_secs);
        if elapsed >= total {
            0
        } else {
            let rem = total - elapsed;
            let secs = rem.as_secs();
            if rem.subsec_nanos() > 0 {
                secs.saturating_add(1)
            } else {
                secs
            }
        }
    }

    /// Returns `true` ONLY once the full mandatory 5-second cooldown has elapsed.
    pub fn can_confirm(&self, now: Instant) -> bool {
        self.remaining_secs(now) == 0
    }

    /// Formats the confirmation button label (`我已了解风险并自担后果 (5s)` → `(1s)` → unlocked).
    pub fn confirm_button_label(&self, now: Instant) -> String {
        let rem = self.remaining_secs(now);
        if rem > 0 {
            format!("我已了解风险并自担后果 ({rem}s)")
        } else {
            "我已了解风险并自担后果".to_string()
        }
    }
}

/// UI state owned by `WorkbenchShell` for the right-panel `上下文卸载（bili）` section.
#[derive(Default)]
pub struct ContextOffloadPanelState {
    /// Config drawer defaults to collapsed (`false`).
    pub config_expanded: bool,
    /// Inline validation error for the external endpoint input.
    pub endpoint_error: Option<String>,
    /// Active inline high-risk 2-step confirmation (`agy` or `Codex`).
    pub risk_confirm: Option<RiskConfirmState>,
    /// Bounded 250ms UI tick task active ONLY while a 5s cooldown countdown is running.
    pub cooldown_tick_task: Option<Task<()>>,
    /// Timestamp of last on-demand service status refresh (for >10s staleness guard).
    pub last_status_refresh: Option<Instant>,
    /// Timestamp of last on-demand per-thread session refresh (for >10s staleness guard).
    pub last_session_refresh: Option<(String, Instant)>,
}

impl ContextOffloadPanelState {
    /// Begins (or resets) the mandatory 5-second cooldown confirmation card for a high-risk harness.
    /// Returns `false` if `harness` does not require risk confirmation (e.g. `Pi`).
    pub fn begin_risk_confirm(&mut self, harness: HarnessKind, now: Instant) -> bool {
        if !BiliHarnessStrategy::for_harness(harness).requires_risk_confirmation() {
            return false;
        }
        self.risk_confirm = Some(RiskConfirmState::start(harness, now));
        true
    }

    /// Cancels any active confirmation card without persisting any preference change.
    pub fn cancel_risk_confirm(&mut self) {
        self.risk_confirm = None;
        self.cooldown_tick_task = None;
    }

    /// Hard gate for confirming a high-risk harness enablement:
    /// returns `true` and clears `risk_confirm` ONLY if `harness` matches AND `can_confirm(now)`
    /// is `true` (i.e. full 5s cooldown elapsed). Otherwise returns `false` and leaves state intact.
    pub fn try_accept_risk_confirm(&mut self, harness: HarnessKind, now: Instant) -> bool {
        let can_accept = self
            .risk_confirm
            .as_ref()
            .is_some_and(|r| r.harness == harness && r.can_confirm(now));
        if !can_accept {
            return false;
        }
        self.risk_confirm = None;
        self.cooldown_tick_task = None;
        true
    }
}

/// Pure, truthful projection of the right-panel `上下文卸载（bili）` overview card.
#[derive(Debug, Clone, PartialEq)]
pub struct OffloadOverviewMetrics {
    pub is_remote: bool,
    pub active_harness: HarnessKind,
    pub phase: ContextOffloadPhase,
    pub status_label: String,
    pub status_priority: SignalPriority,
    pub strategy_label: String,
    pub compression_label: String,
    pub compression_bar_ratio: Option<f32>,
    pub folded_ranges_label: String,
    pub prefix_cache_label: String,
    pub status_note: Option<String>,
    pub dashboard_url: Option<String>,
    pub active_needs_restart: bool,
    pub is_refreshing: bool,
}

/// Pure formatter for compression before → after + optional bar ratio, strictly obeying honesty:
/// never fabricates `0%` when `tokens_before` or `tokens_after` is absent or `tokens_before == 0`.
pub fn format_compression_metrics(stats: Option<&BiliOffloadStats>) -> (String, Option<f32>) {
    let Some(st) = stats else {
        return ("未知".to_string(), None);
    };
    match (st.tokens_before, st.tokens_after) {
        (Some(0), Some(after)) => (
            format!("0 → {}（压缩比未知）", format_compact_tokens(after)),
            None,
        ),
        (Some(before), Some(after)) => {
            let savings = st
                .saved_permille_signed()
                .map(format_signed_savings_detail)
                .unwrap_or_else(|| "未知".to_string());
            let ratio = st
                .after_ratio_permille()
                .map(|pm| (pm as f32 / 1000.0).clamp(0.0, 1.0));
            (
                format!(
                    "{} → {}（{}）",
                    format_compact_tokens(before),
                    format_compact_tokens(after),
                    savings
                ),
                ratio,
            )
        }
        (Some(before), None) => (format!("{} → 未知", format_compact_tokens(before)), None),
        (None, Some(after)) => (format!("未知 → {}", format_compact_tokens(after)), None),
        (None, None) => ("未知".to_string(), None),
    }
}

/// Pure formatter for folded range count (`Some(0)` is a genuine measurement `"0 段"`, `None` is `"未知"`).
pub fn format_folded_ranges(stats: Option<&BiliOffloadStats>) -> String {
    match stats.and_then(|s| s.folded_ranges) {
        Some(n) => format!("{n} 段"),
        None => "未知".to_string(),
    }
}

/// Pure formatter for bili-side prefix cache hit rate (`None` → `"未知"`, never `"0%"`).
pub fn format_bili_prefix_cache(stats: Option<&BiliOffloadStats>) -> String {
    match stats.and_then(|s| s.prefix_cache_hit_permille) {
        Some(pm) => format_permille_percent(pm),
        None => "未知".to_string(),
    }
}

/// Builds the truthful, pure overview projection from `WorkbenchStore`.
pub fn build_offload_overview_metrics(store: &WorkbenchStore) -> OffloadOverviewMetrics {
    let is_remote = store.active_remote_thread.is_some();
    let active_harness = store.active_harness();
    let config = store.bili_config();
    let runtime = &store.bili_runtime;
    let session = store.active_thread_bili_offload().cloned();
    let active_thread_id = if is_remote {
        None
    } else {
        store.active_thread_id.as_deref()
    };
    let is_refreshing = active_thread_id
        .is_some_and(|tid| store.is_bili_session_refreshing(tid));
    let session_error = active_thread_id
        .and_then(|tid| store.bili_session_error_for(tid))
        .map(str::to_string);
    let harness_enabled = config.is_harness_enabled(active_harness);
    let active_needs_restart = !is_remote && store.bili_harness_needs_restart(active_harness);

    let dashboard_url = runtime.dashboard_url.clone().or_else(|| {
        runtime
            .service_status
            .port()
            .map(|port| format!("http://127.0.0.1:{port}/__bili/"))
    });

    let metrics_state = crate::composer::ComposerUsageMetricsState {
        harness: active_harness,
        model_id: None,
        is_remote,
        turn_metrics: Default::default(),
        usage: None,
        agy_quota: None,
        agy_quota_refreshing: false,
        agy_quota_error: None,
        offload: Some(ContextOffloadView {
            enabled: config.enabled,
            service: runtime.service_status.clone(),
            strategy: BiliHarnessStrategy::for_harness(active_harness),
            harness_enabled,
            needs_engine_restart: active_needs_restart,
            session: session.clone(),
            dashboard_url: dashboard_url.clone(),
            refreshing: is_refreshing,
            last_error: session_error.clone().or_else(|| runtime.last_error.clone()),
        }),
    };
    let phase = resolve_offload_phase(&metrics_state);

    let (status_label, status_priority) = if !config.enabled {
        ("未启用".to_string(), SignalPriority::Idle)
    } else {
        match &runtime.service_status {
            BiliServiceStatus::Running { version, .. } => {
                let v = version.trim();
                if v.is_empty() {
                    ("运行中".to_string(), SignalPriority::Success)
                } else {
                    (format!("运行中 · v{v}"), SignalPriority::Success)
                }
            }
            BiliServiceStatus::Starting => ("启动中…".to_string(), SignalPriority::Running),
            BiliServiceStatus::Degraded(_) => ("降级".to_string(), SignalPriority::Pending),
            BiliServiceStatus::Unreachable(_) => ("离线".to_string(), SignalPriority::Error),
            BiliServiceStatus::Stopped => ("已停止".to_string(), SignalPriority::Idle),
        }
    };

    let strategy_label = if is_remote {
        "远端会话不适用".to_string()
    } else {
        let base = format!(
            "{} · {}",
            active_harness.label(),
            BiliHarnessStrategy::for_harness(active_harness).label()
        );
        if !config.enabled {
            format!("{base}（未启用）")
        } else if !harness_enabled {
            format!("{base}（未接入）")
        } else {
            base
        }
    };

    let stats = if is_remote {
        None
    } else {
        session.as_ref().and_then(|s| s.stats.as_ref())
    };
    let (compression_label, compression_bar_ratio) = format_compression_metrics(stats);
    let folded_ranges_label = format_folded_ranges(stats);
    let prefix_cache_label = format_bili_prefix_cache(stats);

    let status_note = match phase {
        ContextOffloadPhase::NotApplicable => {
            Some("远端会话仅支持本机端侧管理，不适用本地 bili 卸载。".to_string())
        }
        ContextOffloadPhase::Off => None,
        ContextOffloadPhase::HarnessOff => Some(format!(
            "当前引擎（{}）未接入卸载，可展开「配置」按需启用。",
            active_harness.label()
        )),
        ContextOffloadPhase::Starting => Some("bili 服务正在启动，请稍候或点击刷新。".to_string()),
        ContextOffloadPhase::ServiceDown => match &runtime.service_status {
            BiliServiceStatus::Unreachable(err) if !err.trim().is_empty() => {
                Some(format!("bili 离线：{err}"))
            }
            _ => Some("bili 服务未运行，展开「配置」可启动托管服务或检查外部地址。".to_string()),
        },
        ContextOffloadPhase::Degraded => match &runtime.service_status {
            BiliServiceStatus::Degraded(reason) if !reason.trim().is_empty() => {
                Some(format!("bili 服务降级：{reason}"))
            }
            _ => Some("bili 服务处于降级状态。".to_string()),
        },
        ContextOffloadPhase::RestartRequired => Some(format!(
            "接入配置已变更，当前 {} 进程启动于变更前，需空闲回收重启后生效。",
            active_harness.label()
        )),
        ContextOffloadPhase::NotRouted => Some("当前会话请求未经 bili 路由。".to_string()),
        ContextOffloadPhase::ToolsOnly => {
            Some("仅注入上下文工具，请求未经过代理，压缩统计不可用。".to_string())
        }
        ContextOffloadPhase::AwaitingFirstTurn => session_error
            .or_else(|| Some("等待首轮对话产生压缩统计。".to_string())),
        ContextOffloadPhase::Active { .. } => session_error,
    };

    OffloadOverviewMetrics {
        is_remote,
        active_harness,
        phase,
        status_label,
        status_priority,
        strategy_label,
        compression_label,
        compression_bar_ratio,
        folded_ranges_label,
        prefix_cache_label,
        status_note,
        dashboard_url,
        active_needs_restart,
        is_refreshing,
    }
}

fn risk_behavior_bullets(harness: HarnessKind) -> &'static [&'static str] {
    match harness {
        HarnessKind::Agy => &[
            "启动 agy acp 子进程时注入未公开环境变量 CLOUD_CODE_URL 指向本机 bili",
            "bili 会改写 Google v1internal 请求体并注入上下文维护代理工具",
            "属非官方风控灰区，可能触发上游风控限制；仅作用于 agy 子进程，不修改全局环境变量",
        ],
        HarnessKind::Codex => &[
            "启动 codex app-server 子进程时注入 HTTPS_PROXY 与 SSL_CERT_FILE（combined-ca.pem）",
            "Codex 的 HTTPS 订阅流量（含认证令牌）将在本机经 bili 本地 MITM 解密转发",
            "属非官方 MITM 灰区；bili 停止时请求会失败，需停用并重启 Codex 恢复直连（不修改系统信任库）",
        ],
        HarnessKind::Pi => &[],
    }
}

fn persistent_risk_hint(harness: HarnessKind) -> Option<&'static str> {
    match harness {
        HarnessKind::Agy => Some("非官方钩子已启用 · 封号风险自担，建议仅用小号"),
        HarnessKind::Codex => Some("本地 MITM 已启用 · 流量经本机 bili 解密转发，封号风险自担"),
        HarnessKind::Pi => None,
    }
}

fn render_kv_metric(
    theme: &GpuiTheme,
    label: &'static str,
    value: String,
    mono: bool,
) -> impl IntoElement {
    div()
        .w_full()
        .flex()
        .items_center()
        .justify_between()
        .gap(px(8.))
        .child(
            div()
                .flex_shrink_0()
                .text_size(theme.fonts.meta())
                .text_color(theme.text_muted)
                .child(label),
        )
        .child(
            div()
                .min_w(px(0.))
                .truncate()
                .when(mono, |el| {
                    el.font(theme.fonts.mono_font.clone())
                        .font_features(theme.tabular_nums())
                })
                .text_size(theme.fonts.meta())
                .text_color(theme.text)
                .child(value),
        )
}

fn render_compact_pill(
    theme: &GpuiTheme,
    id: impl Into<SharedString>,
    label: impl Into<SharedString>,
    selected: bool,
    disabled: bool,
    on_click: impl Fn(&gpui::ClickEvent, &mut gpui::Window, &mut gpui::App) + 'static,
) -> impl IntoElement {
    div()
        .id(id.into())
        .h(px(22.))
        .px(px(8.))
        .rounded(theme.r_control)
        .bg(if selected { theme.active } else { theme.raised })
        .border_1()
        .border_color(if selected { theme.brand } else { theme.line })
        .flex()
        .items_center()
        .text_size(theme.fonts.meta())
        .font_weight(if selected {
            FontWeight::MEDIUM
        } else {
            FontWeight::NORMAL
        })
        .text_color(if selected {
            theme.text
        } else {
            theme.text_muted
        })
        .when(disabled, |el| el.opacity(0.5).cursor_default())
        .when(!disabled, |el| {
            el.cursor_pointer()
                .hover(|s| s.bg(theme.hover))
                .active(|s| s.bg(theme.active))
                .on_click(on_click)
        })
        .child(label.into())
}

/// Renders the restrained `上下文卸载（bili）` section inside the right-panel `上下文` Tab.
pub fn render_context_offload_section(
    theme: &GpuiTheme,
    store: &WorkbenchStore,
    panel_state: &ContextOffloadPanelState,
    endpoint_input: &Entity<InputState>,
    copied_key: Option<&str>,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    let overview = build_offload_overview_metrics(store);
    let status_sig = theme.signal(overview.status_priority);
    let pending_sig = theme.signal(SignalPriority::Pending);
    let config = store.bili_config();
    let runtime = &store.bili_runtime;
    let is_starting = matches!(runtime.service_status, BiliServiceStatus::Starting);
    let is_managed = matches!(config.mode, BiliRunMode::Managed);
    let managed_port = config.effective_managed_port();
    let dashboard_url = overview.dashboard_url.clone();
    let config_expanded = panel_state.config_expanded;
    let now = Instant::now();
    let install_cmd = recommended_bili_install_command();
    let install_cmd_copied = copied_key == Some("bili-install-cmd");

    div()
        .id("context-section-bili-offload")
        .py(px(16.))
        .border_b_1()
        .border_color(theme.line)
        .flex()
        .flex_col()
        .gap(px(10.))
        // Header row: title + status dot pill + compact icon buttons (refresh / dashboard / config)
        .child(
            div()
                .w_full()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(6.))
                .child(
                    div()
                        .min_w(px(0.))
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .child(
                            div()
                                .flex_shrink_0()
                                .text_size(theme.fonts.ui_sm())
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme.text)
                                .child("上下文卸载"),
                        )
                        .child(
                            div()
                                .px(px(6.))
                                .h(px(20.))
                                .rounded(theme.r_chip)
                                .bg(status_sig.bg)
                                .border_1()
                                .border_color(status_sig.border)
                                .flex()
                                .items_center()
                                .gap(px(5.))
                                .flex_shrink_0()
                                .child(
                                    div()
                                        .size(px(6.))
                                        .rounded_full()
                                        .flex_shrink_0()
                                        .bg(status_sig.dot),
                                )
                                .child(
                                    div()
                                        .text_size(theme.fonts.meta())
                                        .text_color(status_sig.ink)
                                        .child(overview.status_label.clone()),
                                ),
                        ),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .gap(px(4.))
                        // Refresh icon button
                        .child(
                            div()
                                .id("btn-bili-refresh")
                                .h(px(22.))
                                .px(px(6.))
                                .rounded(theme.r_control)
                                .cursor_pointer()
                                .hover(|s| s.bg(theme.hover))
                                .active(|s| s.bg(theme.active))
                                .flex()
                                .items_center()
                                .gap(px(3.))
                                .text_size(theme.fonts.meta())
                                .text_color(theme.text_muted)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.refresh_bili_all(cx);
                                }))
                                .child(
                                    svg()
                                        .path(IconName::RotateCcw.path())
                                        .size(px(11.))
                                        .flex_shrink_0()
                                        .text_color(theme.text_muted),
                                )
                                .child(if overview.is_refreshing {
                                    "刷新中"
                                } else {
                                    "刷新"
                                }),
                        )
                        // Dashboard external link button
                        .child({
                            let has_url = dashboard_url.is_some();
                            let open_url = dashboard_url.clone();
                            div()
                                .id("btn-bili-open-dashboard")
                                .h(px(22.))
                                .px(px(6.))
                                .rounded(theme.r_control)
                                .flex()
                                .items_center()
                                .gap(px(3.))
                                .text_size(theme.fonts.meta())
                                .text_color(if has_url {
                                    theme.text_muted
                                } else {
                                    theme.text_faint
                                })
                                .when(!has_url, |el| el.opacity(0.5).cursor_default())
                                .when(has_url, |el| {
                                    el.cursor_pointer()
                                        .hover(|s| s.bg(theme.hover))
                                        .active(|s| s.bg(theme.active))
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            if let Some(ref url) = open_url {
                                                this.open_bili_dashboard(url.clone(), cx);
                                            }
                                        }))
                                })
                                .child("面板")
                                .child(
                                    svg()
                                        .path(IconName::ArrowUpRight.path())
                                        .size(px(11.))
                                        .flex_shrink_0()
                                        .text_color(if has_url {
                                            theme.text_muted
                                        } else {
                                            theme.text_faint
                                        }),
                                )
                        })
                        // Config drawer toggle
                        .child(
                            div()
                                .id("btn-bili-toggle-config")
                                .h(px(22.))
                                .px(px(6.))
                                .rounded(theme.r_control)
                                .bg(if config_expanded {
                                    theme.active
                                } else {
                                    gpui::transparent_black()
                                })
                                .cursor_pointer()
                                .hover(|s| s.bg(theme.hover))
                                .active(|s| s.bg(theme.active))
                                .flex()
                                .items_center()
                                .gap(px(3.))
                                .text_size(theme.fonts.meta())
                                .text_color(if config_expanded {
                                    theme.text
                                } else {
                                    theme.text_muted
                                })
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.toggle_bili_config_drawer(window, cx);
                                }))
                                .child("配置")
                                .child(
                                    svg()
                                        .path(if config_expanded {
                                            IconName::ChevronUp.path()
                                        } else {
                                            IconName::ChevronDown.path()
                                        })
                                        .size(px(11.))
                                        .flex_shrink_0()
                                        .text_color(theme.text_muted),
                                ),
                        ),
                ),
        )
        // Default-visible concise overview metrics card
        .child(
            div()
                .w_full()
                .p(px(10.))
                .rounded(theme.r_control)
                .bg(theme.raised)
                .border_1()
                .border_color(theme.line)
                .flex()
                .flex_col()
                .gap(px(6.))
                .child(render_kv_metric(
                    theme,
                    "接入方式",
                    overview.strategy_label.clone(),
                    false,
                ))
                .when(!overview.is_remote, |card| {
                    card.child(render_kv_metric(
                        theme,
                        "压缩前 → 后",
                        overview.compression_label.clone(),
                        true,
                    ))
                    .when_some(overview.compression_bar_ratio, |col, ratio| {
                        col.child(
                            div()
                                .w_full()
                                .h(px(4.))
                                .rounded(px(2.))
                                .bg(theme.inset)
                                .overflow_hidden()
                                .child(
                                    div()
                                        .h_full()
                                        .w(gpui::relative(ratio))
                                        .rounded(px(2.))
                                        .bg(theme.brand),
                                ),
                        )
                    })
                    .child(render_kv_metric(
                        theme,
                        "已折叠区间",
                        overview.folded_ranges_label.clone(),
                        true,
                    ))
                    .child(render_kv_metric(
                        theme,
                        "前缀缓存（bili）",
                        overview.prefix_cache_label.clone(),
                        true,
                    ))
                })
                .when_some(overview.status_note.clone(), |card, note| {
                    card.child(
                        div()
                            .pt(px(2.))
                            .text_size(theme.fonts.meta())
                            .text_color(theme.text_muted)
                            .child(note),
                    )
                })
                .when(overview.active_needs_restart && !config_expanded, |card| {
                    let h = overview.active_harness;
                    card.child(
                        div()
                            .pt(px(2.))
                            .flex()
                            .items_center()
                            .justify_end()
                            .child(
                                div()
                                    .id("btn-bili-overview-reclaim-active")
                                    .h(px(24.))
                                    .px(px(8.))
                                    .rounded(theme.r_control)
                                    .bg(pending_sig.bg)
                                    .border_1()
                                    .border_color(pending_sig.border)
                                    .cursor_pointer()
                                    .hover(|s| s.bg(theme.hover))
                                    .flex()
                                    .items_center()
                                    .gap(px(4.))
                                    .text_size(theme.fonts.meta())
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(pending_sig.ink)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.reclaim_idle_process(h, cx);
                                    }))
                                    .child(format!("空闲时重启 {}", h.label())),
                            ),
                    )
                }),
        )
        // Default-collapsed configuration drawer
        .when(config_expanded, |sec| {
            let discovered_binary = runtime.discovered_binary.clone();
            let pi_plugin = runtime.pi_plugin.clone();
            let codex_ca_missing = runtime
                .codex_combined_ca_path
                .is_none()
                .then(|| runtime.codex_ca_missing_reason.clone())
                .flatten();

            sec.child(
                div()
                    .id("bili-config-drawer")
                    .w_full()
                    .p(px(10.))
                    .rounded(theme.r_control)
                    .bg(theme.inset)
                    .border_1()
                    .border_color(theme.line)
                    .flex()
                    .flex_col()
                    .gap(px(10.))
                    // 1. Master switch
                    .child(
                        div()
                            .w_full()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(8.))
                            .child(
                                div()
                                    .text_size(theme.fonts.caption())
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(theme.text)
                                    .child("总开关"),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(4.))
                                    .child(render_compact_pill(
                                        theme,
                                        "btn-bili-master-off",
                                        "关闭",
                                        !config.enabled,
                                        false,
                                        cx.listener(|this, _, _, cx| {
                                            this.set_bili_enabled_action(false, cx);
                                        }),
                                    ))
                                    .child(render_compact_pill(
                                        theme,
                                        "btn-bili-master-on",
                                        "启用",
                                        config.enabled,
                                        false,
                                        cx.listener(|this, _, _, cx| {
                                            this.set_bili_enabled_action(true, cx);
                                        }),
                                    )),
                            ),
                    )
                    // 2. Run mode selector (Managed vs External)
                    .child(
                        div()
                            .w_full()
                            .flex()
                            .flex_col()
                            .gap(px(6.))
                            .child(
                                div()
                                    .text_size(theme.fonts.meta())
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(theme.text_muted)
                                    .child("服务模式"),
                            )
                            .child(
                                div()
                                    .w_full()
                                    .flex()
                                    .items_center()
                                    .gap(px(6.))
                                    .child(
                                        div()
                                            .id("btn-bili-mode-managed")
                                            .flex_1()
                                            .h(px(26.))
                                            .px(px(8.))
                                            .rounded(theme.r_control)
                                            .bg(if is_managed {
                                                theme.active
                                            } else {
                                                theme.raised
                                            })
                                            .border_1()
                                            .border_color(if is_managed {
                                                theme.brand
                                            } else {
                                                theme.line
                                            })
                                            .cursor_pointer()
                                            .hover(|s| s.bg(theme.hover))
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .gap(px(5.))
                                            .text_size(theme.fonts.meta())
                                            .text_color(if is_managed {
                                                theme.text
                                            } else {
                                                theme.text_muted
                                            })
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.select_bili_run_mode(true, window, cx);
                                            }))
                                            .child(
                                                svg()
                                                    .path(IconName::Server.path())
                                                    .size(px(12.))
                                                    .flex_shrink_0()
                                                    .text_color(theme.text_muted),
                                            )
                                            .child(format!("托管 ({DEFAULT_BILI_MANAGED_PORT})")),
                                    )
                                    .child(
                                        div()
                                            .id("btn-bili-mode-external")
                                            .flex_1()
                                            .h(px(26.))
                                            .px(px(8.))
                                            .rounded(theme.r_control)
                                            .bg(if !is_managed {
                                                theme.active
                                            } else {
                                                theme.raised
                                            })
                                            .border_1()
                                            .border_color(if !is_managed {
                                                theme.brand
                                            } else {
                                                theme.line
                                            })
                                            .cursor_pointer()
                                            .hover(|s| s.bg(theme.hover))
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .gap(px(5.))
                                            .text_size(theme.fonts.meta())
                                            .text_color(if !is_managed {
                                                theme.text
                                            } else {
                                                theme.text_muted
                                            })
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.select_bili_run_mode(false, window, cx);
                                            }))
                                            .child(
                                                svg()
                                                    .path(IconName::Plug.path())
                                                    .size(px(12.))
                                                    .flex_shrink_0()
                                                    .text_color(theme.text_muted),
                                            )
                                            .child("连接已有服务"),
                                    ),
                            )
                            // Managed mode details & lifecycle controls
                            .when(is_managed, |col| {
                                col.child(
                                    div()
                                        .w_full()
                                        .flex()
                                        .items_center()
                                        .justify_between()
                                        .gap(px(6.))
                                        .child(
                                            div()
                                                .font(theme.fonts.mono_font.clone())
                                                .font_features(theme.tabular_nums())
                                                .text_size(theme.fonts.meta())
                                                .text_color(theme.text_muted)
                                                .child(format!("127.0.0.1:{managed_port}")),
                                        )
                                        .child(
                                            div()
                                                .flex()
                                                .items_center()
                                                .gap(px(4.))
                                                .child(render_compact_pill(
                                                    theme,
                                                    "btn-bili-start",
                                                    "启动",
                                                    false,
                                                    is_starting,
                                                    cx.listener(|this, _, _, cx| {
                                                        this.start_bili_service(cx);
                                                    }),
                                                ))
                                                .child(render_compact_pill(
                                                    theme,
                                                    "btn-bili-stop",
                                                    "停止",
                                                    false,
                                                    is_starting,
                                                    cx.listener(|this, _, _, cx| {
                                                        this.stop_bili_service(cx);
                                                    }),
                                                ))
                                                .child(render_compact_pill(
                                                    theme,
                                                    "btn-bili-restart",
                                                    "重启",
                                                    false,
                                                    is_starting,
                                                    cx.listener(|this, _, _, cx| {
                                                        this.restart_bili_service(cx);
                                                    }),
                                                )),
                                        ),
                                )
                                .when_some(discovered_binary.clone(), |c, bin| {
                                    c.child(
                                        div()
                                            .font(theme.fonts.mono_font.clone())
                                            .text_size(theme.fonts.meta())
                                            .text_color(theme.text_faint)
                                            .truncate()
                                            .child(format!(
                                                "已发现 ({}) · {}",
                                                bin.source.as_str(),
                                                bin.path.display()
                                            )),
                                    )
                                })
                                // Compact amber install hint when `bili` binary is not detected
                                .when(discovered_binary.is_none(), |c| {
                                    c.child(
                                        div()
                                            .id("bili-missing-install-hint")
                                            .w_full()
                                            .p(px(8.))
                                            .rounded(theme.r_control)
                                            .bg(pending_sig.bg)
                                            .border_1()
                                            .border_color(pending_sig.border)
                                            .flex()
                                            .flex_col()
                                            .gap(px(6.))
                                            .child(
                                                div()
                                                    .text_size(theme.fonts.meta())
                                                    .text_color(pending_sig.ink)
                                                    .child("未探测到本机 bili，可安装后重试或改用「连接已有服务」："),
                                            )
                                            .child(
                                                div()
                                                    .w_full()
                                                    .flex()
                                                    .items_center()
                                                    .gap(px(6.))
                                                    .child(
                                                        div()
                                                            .flex_1()
                                                            .min_w(px(0.))
                                                            .font(theme.fonts.mono_font.clone())
                                                            .text_size(theme.fonts.meta())
                                                            .text_color(theme.text)
                                                            .truncate()
                                                            .child(install_cmd),
                                                    )
                                                    .child(
                                                        div()
                                                            .id("btn-bili-copy-install-cmd")
                                                            .h(px(22.))
                                                            .px(px(6.))
                                                            .rounded(theme.r_control)
                                                            .bg(theme.raised)
                                                            .border_1()
                                                            .border_color(theme.line)
                                                            .cursor_pointer()
                                                            .hover(|s| s.bg(theme.hover))
                                                            .flex()
                                                            .items_center()
                                                            .gap(px(4.))
                                                            .flex_shrink_0()
                                                            .text_size(theme.fonts.meta())
                                                            .text_color(theme.text)
                                                            .on_click(cx.listener(
                                                                move |this, _, _, cx| {
                                                                    this.copy_text_to_clipboard(
                                                                        "bili-install-cmd"
                                                                            .to_string(),
                                                                        install_cmd.to_string(),
                                                                        cx,
                                                                    );
                                                                },
                                                            ))
                                                            .child(
                                                                svg()
                                                                    .path(if install_cmd_copied {
                                                                        IconName::Check.path()
                                                                    } else {
                                                                        IconName::Copy.path()
                                                                    })
                                                                    .size(px(11.))
                                                                    .flex_shrink_0()
                                                                    .text_color(theme.text_muted),
                                                            )
                                                            .child(if install_cmd_copied {
                                                                "已复制"
                                                            } else {
                                                                "复制命令"
                                                            }),
                                                    ),
                                            ),
                                    )
                                })
                            })
                            // External mode endpoint input (explicit `.text_size(...)` for wo_003)
                            .when(!is_managed, |col| {
                                col.child(
                                    div()
                                        .w_full()
                                        .flex()
                                        .flex_col()
                                        .gap(px(6.))
                                        .child(
                                            Input::new(endpoint_input)
                                                .text_size(px(theme.typo.ui_size)),
                                        )
                                        .child(
                                            div()
                                                .w_full()
                                                .flex()
                                                .items_center()
                                                .justify_end()
                                                .gap(px(6.))
                                                .child(render_compact_pill(
                                                    theme,
                                                    "btn-bili-test-endpoint",
                                                    "测试连接",
                                                    false,
                                                    false,
                                                    cx.listener(|this, _, _, cx| {
                                                        this.test_bili_external_endpoint(cx);
                                                    }),
                                                ))
                                                .child(render_compact_pill(
                                                    theme,
                                                    "btn-bili-save-endpoint",
                                                    "应用地址",
                                                    false,
                                                    false,
                                                    cx.listener(|this, _, _, cx| {
                                                        this.save_bili_external_endpoint(cx);
                                                    }),
                                                )),
                                        )
                                        .when_some(
                                            panel_state.endpoint_error.clone(),
                                            |c, err| {
                                                c.child(
                                                    div()
                                                        .text_size(theme.fonts.meta())
                                                        .text_color(theme.signal_error_ink)
                                                        .child(err),
                                                )
                                            },
                                        ),
                                )
                            }),
                    )
                    // 3. Per-engine switches (Pi / agy / Codex)
                    .child(
                        div()
                            .w_full()
                            .flex()
                            .flex_col()
                            .gap(px(6.))
                            .child(
                                div()
                                    .text_size(theme.fonts.meta())
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(theme.text_muted)
                                    .child("分引擎接入"),
                            )
                            // Pi row (native plugin, default on)
                            .child(render_engine_row(
                                theme,
                                HarnessKind::Pi,
                                config.is_harness_enabled(HarnessKind::Pi),
                                store.bili_harness_needs_restart(HarnessKind::Pi),
                                Some(&pi_plugin),
                                None,
                                None,
                                now,
                                cx,
                            ))
                            // agy row (unofficial hook, default off, 5s cooldown confirm)
                            .child(render_engine_row(
                                theme,
                                HarnessKind::Agy,
                                config.is_harness_enabled(HarnessKind::Agy),
                                store.bili_harness_needs_restart(HarnessKind::Agy),
                                None,
                                None,
                                panel_state
                                    .risk_confirm
                                    .as_ref()
                                    .filter(|r| r.harness == HarnessKind::Agy),
                                now,
                                cx,
                            ))
                            // Codex row (local MITM, default off, 5s cooldown confirm)
                            .child(render_engine_row(
                                theme,
                                HarnessKind::Codex,
                                config.is_harness_enabled(HarnessKind::Codex),
                                store.bili_harness_needs_restart(HarnessKind::Codex),
                                None,
                                codex_ca_missing.as_deref(),
                                panel_state
                                    .risk_confirm
                                    .as_ref()
                                    .filter(|r| r.harness == HarnessKind::Codex),
                                now,
                                cx,
                            )),
                    ),
            )
        })
}

#[allow(clippy::too_many_arguments)]
fn render_engine_row(
    theme: &GpuiTheme,
    harness: HarnessKind,
    enabled: bool,
    needs_restart: bool,
    pi_plugin: Option<&workbench_core::model::BiliPiPluginStatus>,
    codex_ca_missing: Option<&str>,
    risk_confirm: Option<&RiskConfirmState>,
    now: Instant,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    let strategy = BiliHarnessStrategy::for_harness(harness);
    let is_high_risk = strategy.requires_risk_confirmation();
    let pending_sig = theme.signal(SignalPriority::Pending);
    let h_key = match harness {
        HarnessKind::Pi => "pi",
        HarnessKind::Agy => "agy",
        HarnessKind::Codex => "codex",
    };

    div()
        .id(SharedString::from(format!("bili-engine-row-{h_key}")))
        .w_full()
        .p(px(8.))
        .rounded(theme.r_control)
        .bg(theme.raised)
        .border_1()
        .border_color(theme.line)
        .flex()
        .flex_col()
        .gap(px(6.))
        // Engine header + strategy badge + opt-in/out pills
        .child(
            div()
                .w_full()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(6.))
                .child(
                    div()
                        .min_w(px(0.))
                        .flex()
                        .items_center()
                        .gap(px(5.))
                        .child(
                            div()
                                .text_size(theme.fonts.caption())
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme.text)
                                .child(harness.label()),
                        )
                        .child(
                            div()
                                .px(px(5.))
                                .h(px(18.))
                                .rounded(theme.r_chip)
                                .bg(if is_high_risk {
                                    pending_sig.bg
                                } else {
                                    theme.inset
                                })
                                .border_1()
                                .border_color(if is_high_risk {
                                    pending_sig.border
                                } else {
                                    theme.line
                                })
                                .flex()
                                .items_center()
                                .gap(px(3.))
                                .when(is_high_risk, |badge| {
                                    badge.child(
                                        svg()
                                            .path(IconName::ShieldAlert.path())
                                            .size(px(11.))
                                            .flex_shrink_0()
                                            .text_color(pending_sig.ink),
                                    )
                                })
                                .child(
                                    div()
                                        .text_size(theme.fonts.meta())
                                        .text_color(if is_high_risk {
                                            pending_sig.ink
                                        } else {
                                            theme.text_muted
                                        })
                                        .child(strategy.label()),
                                ),
                        ),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .gap(px(4.))
                        .child(render_compact_pill(
                            theme,
                            format!("btn-bili-harness-{h_key}-off"),
                            "不接入",
                            !enabled && risk_confirm.is_none(),
                            false,
                            cx.listener(move |this, _, _, cx| {
                                this.request_bili_harness_toggle(harness, false, cx);
                            }),
                        ))
                        .child(render_compact_pill(
                            theme,
                            format!("btn-bili-harness-{h_key}-on"),
                            "接入",
                            enabled,
                            false,
                            cx.listener(move |this, _, _, cx| {
                                this.request_bili_harness_toggle(harness, true, cx);
                            }),
                        )),
                ),
        )
        // Pi plugin status + install/repair button
        .when_some(pi_plugin, |row, plugin| {
            let status_text = match plugin.installed {
                Some(true) => "已安装",
                Some(false) => "未安装",
                None => "未知",
            };
            row.child(
                div()
                    .w_full()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(6.))
                    .child(
                        div()
                            .text_size(theme.fonts.meta())
                            .text_color(theme.text_muted)
                            .child(format!("插件状态：{status_text}")),
                    )
                    .child(render_compact_pill(
                        theme,
                        "btn-bili-install-pi-plugin",
                        "安装/修复",
                        false,
                        false,
                        cx.listener(|this, _, _, cx| {
                            this.install_bili_pi_plugin(cx);
                        }),
                    )),
            )
        })
        // Inline high-risk 2-step confirmation card with 5-second mandatory cooldown
        .when_some(risk_confirm, |row, confirm| {
            let can_confirm = confirm.can_confirm(now);
            let confirm_label = confirm.confirm_button_label(now);
            let bullets = risk_behavior_bullets(harness);
            row.child(
                div()
                    .id(SharedString::from(format!("bili-risk-confirm-card-{h_key}")))
                    .w_full()
                    .p(px(10.))
                    .rounded(theme.r_control)
                    .bg(pending_sig.bg)
                    .border_1()
                    .border_color(pending_sig.border)
                    .flex()
                    .flex_col()
                    .gap(px(8.))
                    // Prominent large-font disclaimer headline (>= 15px for wo_003)
                    .child(
                        div()
                            .flex()
                            .items_start()
                            .gap(px(6.))
                            .child(
                                svg()
                                    .path(IconName::ShieldAlert.path())
                                    .size(px(16.))
                                    .mt(px(3.))
                                    .flex_shrink_0()
                                    .text_color(pending_sig.ink),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(0.))
                                    .text_size(px(16.))
                                    .line_height(px(22.))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(pending_sig.ink)
                                    .child(RISK_DISCLAIMER_HEADLINE),
                            ),
                    )
                    // Per-engine risk behavior explanation
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(4.))
                            .children(bullets.iter().map(|line| {
                                div()
                                    .text_size(theme.fonts.meta())
                                    .text_color(theme.text)
                                    .child(format!("· {line}"))
                            })),
                    )
                    // Cancel & cooldown-gated Confirm action row
                    .child(
                        div()
                            .w_full()
                            .flex()
                            .items_center()
                            .justify_end()
                            .gap(px(6.))
                            .child(
                                div()
                                    .id(SharedString::from(format!(
                                        "btn-bili-risk-cancel-{h_key}"
                                    )))
                                    .h(px(26.))
                                    .px(px(10.))
                                    .rounded(theme.r_control)
                                    .bg(theme.raised)
                                    .border_1()
                                    .border_color(theme.line)
                                    .cursor_pointer()
                                    .hover(|s| s.bg(theme.hover))
                                    .flex()
                                    .items_center()
                                    .text_size(theme.fonts.meta())
                                    .text_color(theme.text)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.cancel_bili_risk_confirm(cx);
                                    }))
                                    .child("取消"),
                            )
                            .child(
                                div()
                                    .id(SharedString::from(format!(
                                        "btn-bili-risk-confirm-{h_key}"
                                    )))
                                    .h(px(26.))
                                    .px(px(10.))
                                    .rounded(theme.r_control)
                                    .bg(if can_confirm {
                                        theme.ink
                                    } else {
                                        theme.inset
                                    })
                                    .border_1()
                                    .border_color(if can_confirm {
                                        theme.ink
                                    } else {
                                        theme.line
                                    })
                                    .flex()
                                    .items_center()
                                    .font_features(theme.tabular_nums())
                                    .text_size(theme.fonts.meta())
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(if can_confirm {
                                        theme.ink_fg
                                    } else {
                                        theme.text_muted
                                    })
                                    .when(!can_confirm, |el| el.opacity(0.6).cursor_default())
                                    .when(can_confirm, |el| {
                                        el.cursor_pointer()
                                            .hover(|s| s.opacity(0.9))
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.confirm_bili_risk_harness(harness, cx);
                                            }))
                                    })
                                    .child(confirm_label),
                            ),
                    ),
            )
        })
        // Single-line persistent risk hint once enabled (and not currently confirming)
        .when(enabled && risk_confirm.is_none(), |row| {
            row.when_some(persistent_risk_hint(harness), |r, hint| {
                r.child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(5.))
                        .child(
                            svg()
                                .path(IconName::ShieldAlert.path())
                                .size(px(11.))
                                .flex_shrink_0()
                                .text_color(pending_sig.ink),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.))
                                .text_size(theme.fonts.meta())
                                .text_color(pending_sig.ink)
                                .child(hint),
                        ),
                )
            })
        })
        // Truthful Codex missing combined-ca.pem explanation when relevant
        .when(
            (enabled || risk_confirm.is_some()) && codex_ca_missing.is_some(),
            |row| {
                row.when_some(codex_ca_missing, |r, reason| {
                    r.child(
                        div()
                            .text_size(theme.fonts.meta())
                            .text_color(theme.signal_error_ink)
                            .child(reason.to_string()),
                    )
                })
            },
        )
        // Stale spawn-fingerprint restart prompt reusing `ReclaimIdleProcess`
        .when(needs_restart, |row| {
            row.child(
                div()
                    .w_full()
                    .pt(px(2.))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(6.))
                    .child(
                        div()
                            .text_size(theme.fonts.meta())
                            .text_color(pending_sig.ink)
                            .child("配置已变更，需重启生效"),
                    )
                    .child(
                        div()
                            .id(SharedString::from(format!("btn-bili-reclaim-{h_key}")))
                            .h(px(22.))
                            .px(px(8.))
                            .rounded(theme.r_control)
                            .bg(pending_sig.bg)
                            .border_1()
                            .border_color(pending_sig.border)
                            .cursor_pointer()
                            .hover(|s| s.bg(theme.hover))
                            .flex()
                            .items_center()
                            .text_size(theme.fonts.meta())
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(pending_sig.ink)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.reclaim_idle_process(harness, cx);
                            }))
                            .child(format!("空闲时重启 {}", harness.label())),
                    ),
            )
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::AssetSource;
    use workbench_core::model::{BiliConfig, BiliSessionOffload};

    #[test]
    fn wo_023_honest_invariants_never_fabricate_zero_percent_for_missing_stats() {
        // 1. Missing stats -> "未知" everywhere, no progress bar, zero fabricated "0%"
        let (label, ratio) = format_compression_metrics(None);
        assert_eq!(label, "未知");
        assert_eq!(ratio, None);
        assert_eq!(format_folded_ranges(None), "未知");
        assert_eq!(format_bili_prefix_cache(None), "未知");

        // 2. Partial stats: before present, after absent -> "412k → 未知", no progress bar, no "0%"
        let partial = BiliOffloadStats {
            tokens_before: Some(412_000),
            tokens_after: None,
            folded_ranges: None,
            prefix_cache_hit_permille: None,
        };
        let (p_label, p_ratio) = format_compression_metrics(Some(&partial));
        assert_eq!(p_label, "412k → 未知");
        assert!(!p_label.contains("0%"));
        assert_eq!(p_ratio, None);

        // 3. Zero before -> never divide by zero or fabricate "0%"
        let zero_before = BiliOffloadStats {
            tokens_before: Some(0),
            tokens_after: Some(12_000),
            folded_ranges: Some(0),
            prefix_cache_hit_permille: None,
        };
        let (z_label, z_ratio) = format_compression_metrics(Some(&zero_before));
        assert_eq!(z_label, "0 → 12.0k（压缩比未知）");
        assert_eq!(z_ratio, None);
        // Real measured 0 folded ranges renders truthfully as "0 段"
        assert_eq!(format_folded_ranges(Some(&zero_before)), "0 段");

        // 4. Real measured compression stats render exact signed savings, bar ratio, and bili prefix cache
        let active = BiliOffloadStats {
            tokens_before: Some(412_000),
            tokens_after: Some(156_000),
            folded_ranges: Some(7),
            prefix_cache_hit_permille: Some(974),
        };
        let (a_label, a_ratio) = format_compression_metrics(Some(&active));
        assert_eq!(a_label, "412k → 156k（−62.1%）");
        assert!(a_ratio.is_some());
        assert_eq!(format_folded_ranges(Some(&active)), "7 段");
        assert_eq!(format_bili_prefix_cache(Some(&active)), "97.4%");

        // 5. Expansion (after > before) renders honest "+5%" sign
        let expanded = BiliOffloadStats {
            tokens_before: Some(100_000),
            tokens_after: Some(105_000),
            folded_ranges: Some(1),
            prefix_cache_hit_permille: Some(500),
        };
        let (e_label, _) = format_compression_metrics(Some(&expanded));
        assert_eq!(e_label, "100k → 105k（+5%）");

        // 6. Store overview projection defaults cleanly without fabricating zeroes
        let mut store = WorkbenchStore::empty_state();
        store.apply_bili_config(BiliConfig {
            enabled: true,
            ..BiliConfig::default()
        });
        let ov = build_offload_overview_metrics(&store);
        assert_eq!(ov.compression_label, "未知");
        assert_eq!(ov.compression_bar_ratio, None);
        assert_eq!(ov.folded_ranges_label, "未知");
        assert_eq!(ov.prefix_cache_label, "未知");

        // Active thread session with real stats projects cleanly
        let tid = store
            .active_thread_id
            .clone()
            .unwrap_or_else(|| "thr-bili-test".into());
        store.active_thread_id = Some(tid.clone());
        store.apply_bili_session_offload_updated(
            &tid,
            Some(BiliSessionOffload {
                route: Some(BiliRouteState::Routed),
                stats: Some(active),
                sampled_at: Some("14:52:30".into()),
                phase: None,
                native_session_id: None,
                source_endpoint: None,
            }),
            false,
            None,
        );
        let ov_active = build_offload_overview_metrics(&store);
        assert_eq!(ov_active.compression_label, "412k → 156k（−62.1%）");
        assert_eq!(ov_active.folded_ranges_label, "7 段");
        assert_eq!(ov_active.prefix_cache_label, "97.4%");
    }

    #[test]
    fn wo_023_high_risk_five_second_cooldown_blocks_early_confirm_and_cancel_does_not_persist() {
        let t0 = Instant::now();
        let mut panel = ContextOffloadPanelState::default();

        // Pi (native plugin) never enters the high-risk cooldown flow.
        assert!(!panel.begin_risk_confirm(HarnessKind::Pi, t0));
        assert!(panel.risk_confirm.is_none());

        // Disclaimer must prominently state self-assumed ban risk & alt-account recommendation.
        assert!(RISK_DISCLAIMER_HEADLINE.contains("封号风险自担，与软件作者无关"));
        assert!(RISK_DISCLAIMER_HEADLINE.contains("小号"));

        for harness in [HarnessKind::Agy, HarnessKind::Codex] {
            let other = if harness == HarnessKind::Agy {
                HarnessKind::Codex
            } else {
                HarnessKind::Agy
            };
            assert!(panel.begin_risk_confirm(harness, t0));
            let confirm = panel.risk_confirm.as_ref().expect("confirm card active");
            assert_eq!(confirm.remaining_secs(t0), 5);
            assert!(!confirm.can_confirm(t0));
            assert_eq!(
                confirm.confirm_button_label(t0),
                "我已了解风险并自担后果 (5s)"
            );

            // Strictly blocked throughout the entire 5.0-second cooldown window.
            let t_1ms = t0 + Duration::from_millis(1);
            assert_eq!(confirm.remaining_secs(t_1ms), 5);
            assert!(!panel.try_accept_risk_confirm(harness, t_1ms));
            assert!(panel.risk_confirm.is_some());

            let t_2s = t0 + Duration::from_secs(2);
            assert_eq!(
                panel.risk_confirm.as_ref().unwrap().remaining_secs(t_2s),
                3
            );
            assert_eq!(
                panel
                    .risk_confirm
                    .as_ref()
                    .unwrap()
                    .confirm_button_label(t_2s),
                "我已了解风险并自担后果 (3s)"
            );
            assert!(!panel.try_accept_risk_confirm(harness, t_2s));

            let t_4999ms = t0 + Duration::from_millis(4_999);
            assert_eq!(
                panel
                    .risk_confirm
                    .as_ref()
                    .unwrap()
                    .remaining_secs(t_4999ms),
                1
            );
            assert!(!panel.try_accept_risk_confirm(harness, t_4999ms));
            assert!(panel.risk_confirm.is_some());

            // Mismatched harness must still be rejected even after 5 seconds.
            let t_5s = t0 + Duration::from_secs(5);
            assert!(!panel.try_accept_risk_confirm(other, t_5s));
            assert!(panel.risk_confirm.is_some());

            // Cancel immediately collapses card without accepting.
            panel.cancel_risk_confirm();
            assert!(panel.risk_confirm.is_none());
            assert!(!panel.try_accept_risk_confirm(harness, t_5s));

            // Re-open and wait full 5 seconds -> unlocked and accepted once.
            assert!(panel.begin_risk_confirm(harness, t0));
            assert!(panel.risk_confirm.as_ref().unwrap().can_confirm(t_5s));
            assert_eq!(
                panel
                    .risk_confirm
                    .as_ref()
                    .unwrap()
                    .confirm_button_label(t_5s),
                "我已了解风险并自担后果"
            );
            assert!(panel.try_accept_risk_confirm(harness, t_5s));
            assert!(panel.risk_confirm.is_none());
        }
    }

    #[test]
    fn wo_023_workbench_icons_embeds_all_bili_and_context_tool_svg_assets() {
        let required_icons = [
            IconName::RotateCcw,
            IconName::ArrowUpRight,
            IconName::ChevronDown,
            IconName::ChevronUp,
            IconName::Server,
            IconName::Plug,
            IconName::Copy,
            IconName::Check,
            IconName::ShieldAlert,
            IconName::FoldVertical,
            IconName::UnfoldVertical,
            IconName::TextSearch,
            IconName::Gauge,
        ];
        for icon in required_icons {
            let path = icon.path();
            let bytes = crate::WorkbenchIcons
                .load(path.as_ref())
                .expect("WorkbenchIcons::load should not error")
                .unwrap_or_else(|| {
                    panic!("WorkbenchIcons missing embedded SVG asset for {path}")
                });
            assert!(
                !bytes.is_empty(),
                "WorkbenchIcons returned empty SVG bytes for {path}"
            );
        }

        // Verify every `svg()` call in production source of context_offload.rs explicitly sets `.text_color(`.
        let raw = include_str!("context_offload.rs");
        let prod = raw
            .split("#[cfg(test)]")
            .next()
            .expect("context_offload.rs production section");
        let svg_chunks: Vec<&str> = prod.split("svg()").skip(1).collect();
        assert!(
            svg_chunks.len() >= 8,
            "expected at least 8 svg() calls in context_offload.rs, got {}",
            svg_chunks.len()
        );
        for (ix, chunk) in svg_chunks.iter().enumerate() {
            let window: String = chunk.lines().take(12).collect::<Vec<_>>().join("\n");
            assert!(
                window.contains(".text_color("),
                "svg() #{} in context_offload.rs is missing explicit .text_color(...): {}",
                ix + 1,
                window
            );
        }

        // Verify zero-intrusion redlines: SettingsSection::ALL stays 8 items, and Context popover stays clean.
        assert_eq!(crate::settings::SettingsSection::ALL.len(), 8);
        let usage_bar_raw = include_str!("../composer/usage_bar.rs");
        let usage_bar_prod = usage_bar_raw
            .split("#[cfg(test)]")
            .next()
            .expect("usage_bar.rs production section");
        let ctx_pop_start = usage_bar_prod
            .find("fn render_context_popover_body(")
            .expect("render_context_popover_body");
        let ctx_pop_body = &usage_bar_prod[ctx_pop_start..];
        assert!(
            !ctx_pop_body.contains("上下文卸载"),
            "UsagePopoverKind::Context popover must not contain bili sections"
        );
    }
}
