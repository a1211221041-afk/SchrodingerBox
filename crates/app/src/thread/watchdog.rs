//! Scheme C compact inline watchdog timeline, recovery divider, and high-priority
//! scrolled-away floating tail bubble (`WO-121`).

use std::collections::HashSet;
use std::mem::Discriminant;
use std::time::{Duration, Instant};

use gpui::{
    Animation, AnimationExt as _, AnyElement, FontWeight, Hsla, InteractiveElement, IntoElement,
    ParentElement, SharedString, StatefulInteractiveElement, Styled, WeakEntity, div,
    prelude::FluentBuilder as _, pulsating_between, px, svg,
};
use gpui_component::tooltip::Tooltip;
use gpui_kit_assets::IconName;
use workbench_core::command::{WatchdogAlertEntry, WatchdogEntryPhase};
use workbench_core::theme::SignalPriority;

use crate::layout::WorkbenchShell;
use crate::theme::GpuiTheme;

/// Total duration (seconds) of the anti-false-positive observation window shown in Scheme C.
pub const WATCHDOG_OBSERVATION_WINDOW_SECS: u64 = 30;
/// Auto-fade / expiry lifetime for the pure in-memory recovery convergence notice (`WO-121`).
pub const WATCHDOG_RECOVERED_NOTICE_TTL: Duration = Duration::from_secs(8);

/// Pure UI in-memory notice recorded when an `Observing` or `Judging` watchdog alert disappears
/// naturally without being manually ignored or escalating to `Terminated`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatchdogRecoveredNotice {
    pub thread_id: String,
    pub title: String,
    pub stalled_secs: u64,
    pub recovered_at: Instant,
}

impl WatchdogRecoveredNotice {
    pub fn is_expired(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.recovered_at) >= WATCHDOG_RECOVERED_NOTICE_TTL
    }
}

/// Visual state of a single step node in the Scheme C horizontal timeline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimelineStepState {
    Done,
    Active,
    Pending,
    Error,
}

/// Pure projection of one step in the Scheme C horizontal timeline.
#[derive(Debug, Clone, PartialEq)]
pub struct TimelineStepSpec {
    pub label: String,
    pub state: TimelineStepState,
    /// Optional remaining-window progress ratio in `0.0..=1.0` (`Observing` phase).
    pub progress_ratio: Option<f32>,
}

/// Pure decision for the bottom-center floating tail bubble above the composer dock (`WO-121`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FloatingTailBubble {
    None,
    WatchdogAlert {
        tone: SignalPriority,
        label: String,
        count: usize,
    },
    JumpToBottom {
        label: String,
    },
}

/// Returns a display-safe title for `alert`, falling back to `thread_id` when `title` is blank.
pub fn display_alert_title(alert: &WatchdogAlertEntry) -> &str {
    let trimmed = alert.title.trim();
    if trimmed.is_empty() {
        alert.thread_id.as_str()
    } else {
        trimmed
    }
}

/// Truncates `text` to at most `max_chars` Unicode scalar values, appending `…` when truncated.
pub fn truncate_chars(text: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let mut chars = text.chars();
    let prefix: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{prefix}…")
    } else {
        prefix
    }
}

/// Maps a single [`WatchdogEntryPhase`] to its semantic priority (`Pending` amber or `Error` coral).
pub const fn alert_signal_priority(phase: &WatchdogEntryPhase) -> SignalPriority {
    match phase {
        WatchdogEntryPhase::Terminated => SignalPriority::Error,
        WatchdogEntryPhase::Observing { .. }
        | WatchdogEntryPhase::Judging
        | WatchdogEntryPhase::ParentWakeAttempted => SignalPriority::Pending,
    }
}

/// Maps a slice of visible alerts to their aggregate semantic priority (`Error` if any `Terminated`).
pub fn alerts_overall_priority(alerts: &[WatchdogAlertEntry]) -> SignalPriority {
    if alerts
        .iter()
        .any(|alert| matches!(alert.phase, WatchdogEntryPhase::Terminated))
    {
        SignalPriority::Error
    } else {
        SignalPriority::Pending
    }
}

/// Human-readable Chinese phase label shown in the single-alert Scheme C header.
pub const fn phase_header_label(phase: &WatchdogEntryPhase) -> &'static str {
    match phase {
        WatchdogEntryPhase::Observing { .. } => "防误杀观察中",
        WatchdogEntryPhase::Judging => "模型复核中",
        WatchdogEntryPhase::Terminated => "已确认卡死·已终止",
        WatchdogEntryPhase::ParentWakeAttempted => "主会话已尝试唤醒",
    }
}

/// Compact phase phrase shown on each row of the multi-alert Scheme C view.
pub fn phase_compact_label(phase: &WatchdogEntryPhase) -> String {
    match phase {
        WatchdogEntryPhase::Observing { remaining_secs } => format!("观察 {remaining_secs}s"),
        WatchdogEntryPhase::Judging => "复核中".to_string(),
        WatchdogEntryPhase::Terminated => "已终止".to_string(),
        WatchdogEntryPhase::ParentWakeAttempted => "已唤醒".to_string(),
    }
}

/// Builds the horizontal timeline steps for a single watchdog alert phase.
pub fn build_timeline_steps(phase: &WatchdogEntryPhase) -> Vec<TimelineStepSpec> {
    match phase {
        WatchdogEntryPhase::Observing { remaining_secs } => {
            let clamped = (*remaining_secs).min(WATCHDOG_OBSERVATION_WINDOW_SECS);
            let ratio = (clamped as f32) / (WATCHDOG_OBSERVATION_WINDOW_SECS as f32);
            vec![
                TimelineStepSpec {
                    label: "60s 无输出".to_string(),
                    state: TimelineStepState::Done,
                    progress_ratio: None,
                },
                TimelineStepSpec {
                    label: format!("观察窗 {remaining_secs}s"),
                    state: TimelineStepState::Active,
                    progress_ratio: Some(ratio.clamp(0.0, 1.0)),
                },
                TimelineStepSpec {
                    label: "模型复核".to_string(),
                    state: TimelineStepState::Pending,
                    progress_ratio: None,
                },
                TimelineStepSpec {
                    label: "自动终止".to_string(),
                    state: TimelineStepState::Pending,
                    progress_ratio: None,
                },
            ]
        }
        WatchdogEntryPhase::Judging => vec![
            TimelineStepSpec {
                label: "60s 无输出".to_string(),
                state: TimelineStepState::Done,
                progress_ratio: None,
            },
            TimelineStepSpec {
                label: "观察窗 30s".to_string(),
                state: TimelineStepState::Done,
                progress_ratio: None,
            },
            TimelineStepSpec {
                label: "模型复核中".to_string(),
                state: TimelineStepState::Active,
                progress_ratio: None,
            },
            TimelineStepSpec {
                label: "自动终止".to_string(),
                state: TimelineStepState::Pending,
                progress_ratio: None,
            },
        ],
        WatchdogEntryPhase::Terminated => vec![
            TimelineStepSpec {
                label: "60s 无输出".to_string(),
                state: TimelineStepState::Done,
                progress_ratio: None,
            },
            TimelineStepSpec {
                label: "观察窗 30s".to_string(),
                state: TimelineStepState::Done,
                progress_ratio: None,
            },
            TimelineStepSpec {
                label: "复核：卡死".to_string(),
                state: TimelineStepState::Done,
                progress_ratio: None,
            },
            TimelineStepSpec {
                label: "已终止".to_string(),
                state: TimelineStepState::Error,
                progress_ratio: None,
            },
        ],
        WatchdogEntryPhase::ParentWakeAttempted => vec![
            TimelineStepSpec {
                label: "60s 无输出".to_string(),
                state: TimelineStepState::Done,
                progress_ratio: None,
            },
            TimelineStepSpec {
                label: "观察窗".to_string(),
                state: TimelineStepState::Done,
                progress_ratio: None,
            },
            TimelineStepSpec {
                label: "已尝试唤醒主会话".to_string(),
                state: TimelineStepState::Active,
                progress_ratio: None,
            },
        ],
    }
}

/// Builds the 4-dot mini progress strip used for each row in the multi-alert view.
pub const fn build_mini_phase_dots(phase: &WatchdogEntryPhase) -> [TimelineStepState; 4] {
    match phase {
        WatchdogEntryPhase::Observing { .. } => [
            TimelineStepState::Done,
            TimelineStepState::Active,
            TimelineStepState::Pending,
            TimelineStepState::Pending,
        ],
        WatchdogEntryPhase::Judging => [
            TimelineStepState::Done,
            TimelineStepState::Done,
            TimelineStepState::Active,
            TimelineStepState::Pending,
        ],
        WatchdogEntryPhase::Terminated => [
            TimelineStepState::Done,
            TimelineStepState::Done,
            TimelineStepState::Done,
            TimelineStepState::Error,
        ],
        WatchdogEntryPhase::ParentWakeAttempted => [
            TimelineStepState::Done,
            TimelineStepState::Done,
            TimelineStepState::Active,
            TimelineStepState::Pending,
        ],
    }
}

/// Formats the compact count summary shown beside the multi-alert header.
pub fn format_multi_alert_summary(alerts: &[WatchdogAlertEntry]) -> String {
    let terminated_count = alerts
        .iter()
        .filter(|alert| matches!(alert.phase, WatchdogEntryPhase::Terminated))
        .count();
    let active_count = alerts.len().saturating_sub(terminated_count);
    match (terminated_count, active_count) {
        (t, a) if t > 0 && a > 0 => format!("{t} 已终止 · {a} 观察/复核中"),
        (t, 0) if t > 0 => format!("{t} 已终止"),
        (0, a) if a > 0 => format!("{a} 观察/复核中"),
        _ => String::new(),
    }
}

/// Detects whether any `Observing` or `Judging` alert from `prev_alerts` disappeared naturally
/// in `next_alerts` (neither manually ignored by the user nor still present / escalated to
/// `Terminated`), returning a lightweight recovery notice for the tail divider.
pub fn detect_watchdog_recovered_notice(
    prev_alerts: &[WatchdogAlertEntry],
    next_alerts: &[WatchdogAlertEntry],
    ignored: &HashSet<(String, Discriminant<WatchdogEntryPhase>)>,
    now: Instant,
) -> Option<WatchdogRecoveredNotice> {
    for prev in prev_alerts {
        if !matches!(
            prev.phase,
            WatchdogEntryPhase::Observing { .. } | WatchdogEntryPhase::Judging
        ) {
            continue;
        }
        let was_ignored =
            ignored.contains(&(prev.thread_id.clone(), std::mem::discriminant(&prev.phase)));
        if was_ignored {
            continue;
        }
        let still_present = next_alerts
            .iter()
            .any(|next| next.thread_id == prev.thread_id);
        if !still_present {
            return Some(WatchdogRecoveredNotice {
                thread_id: prev.thread_id.clone(),
                title: display_alert_title(prev).to_string(),
                stalled_secs: prev.stalled_secs,
                recovered_at: now,
            });
        }
    }
    None
}

/// Resolves which floating bubble (if any) renders at the bottom center of the transcript viewport.
///
/// Priority:
/// 1. When at bottom (`!show_jump_to_bottom`), the Scheme C inline timeline is already directly
///    visible in the stream -> `FloatingTailBubble::None`.
/// 2. When scrolled away (`show_jump_to_bottom`) AND there are visible watchdog alerts ->
///    `FloatingTailBubble::WatchdogAlert`, strictly superseding `JumpToBottom`.
/// 3. Otherwise when scrolled away -> `FloatingTailBubble::JumpToBottom`.
pub fn resolve_floating_tail_bubble(
    visible_alerts: &[WatchdogAlertEntry],
    show_jump_to_bottom: bool,
    jump_to_bottom_label: &str,
) -> FloatingTailBubble {
    if !show_jump_to_bottom {
        return FloatingTailBubble::None;
    }
    if visible_alerts.is_empty() {
        return FloatingTailBubble::JumpToBottom {
            label: jump_to_bottom_label.to_string(),
        };
    }

    let count = visible_alerts.len();
    let tone = alerts_overall_priority(visible_alerts);
    let label = if count == 1 {
        let alert = &visible_alerts[0];
        let short_title = truncate_chars(display_alert_title(alert), 14);
        match alert.phase {
            WatchdogEntryPhase::Observing { remaining_secs } => {
                format!("看门狗 · {short_title} 观察中 {remaining_secs}s")
            }
            WatchdogEntryPhase::Judging => {
                format!("看门狗 · {short_title} 模型复核中")
            }
            WatchdogEntryPhase::Terminated => {
                format!("看门狗 · {short_title} 已确认卡死")
            }
            WatchdogEntryPhase::ParentWakeAttempted => {
                format!("看门狗 · {short_title} 已尝试唤醒")
            }
        }
    } else {
        let term_count = visible_alerts
            .iter()
            .filter(|alert| matches!(alert.phase, WatchdogEntryPhase::Terminated))
            .count();
        if term_count > 0 {
            format!("看门狗 · {count} 个告警（{term_count} 已终止）")
        } else {
            format!("看门狗 · {count} 个子会话需关注")
        }
    };

    FloatingTailBubble::WatchdogAlert { tone, label, count }
}

fn render_status_dot(
    color: Hsla,
    size_px: f32,
    breathe: bool,
    reduce_motion: bool,
    anim_id: String,
) -> AnyElement {
    let dot = div()
        .size(px(size_px))
        .rounded_full()
        .flex_shrink_0()
        .bg(color);
    if breathe && !reduce_motion {
        div()
            .flex()
            .items_center()
            .justify_center()
            .flex_shrink_0()
            .child(dot)
            .with_animation(
                SharedString::from(anim_id),
                Animation::new(Duration::from_millis(2800))
                    .repeat()
                    .with_easing(pulsating_between(0.32, 1.0)),
                |el, delta| el.opacity(delta),
            )
            .into_any_element()
    } else {
        dot.into_any_element()
    }
}

/// Renders the Scheme C compact inline watchdog timeline (single alert, multi-alert, or recovery
/// convergence divider) at the tail of the conversation stream.
pub fn render_watchdog_inline_timeline(
    theme: &GpuiTheme,
    visible_alerts: &[WatchdogAlertEntry],
    expanded_alert_ids: &HashSet<String>,
    recovered_notice: Option<&WatchdogRecoveredNotice>,
    active_thread_id: Option<&str>,
    shell: WeakEntity<WorkbenchShell>,
) -> Option<AnyElement> {
    if !visible_alerts.is_empty() {
        if visible_alerts.len() == 1 {
            return Some(render_single_alert_timeline(
                theme,
                &visible_alerts[0],
                expanded_alert_ids.contains(&visible_alerts[0].thread_id),
                active_thread_id,
                shell,
            ));
        }
        return Some(render_multi_alert_timeline(
            theme,
            visible_alerts,
            active_thread_id,
            shell,
        ));
    }

    let notice = recovered_notice.filter(|n| !n.is_expired(Instant::now()))?;
    Some(render_recovered_divider(theme, notice))
}

fn render_single_alert_timeline(
    theme: &GpuiTheme,
    alert: &WatchdogAlertEntry,
    expanded: bool,
    active_thread_id: Option<&str>,
    shell: WeakEntity<WorkbenchShell>,
) -> AnyElement {
    let priority = alert_signal_priority(&alert.phase);
    let signal = theme.signal(priority);
    let pending_sig = theme.signal(SignalPriority::Pending);
    let error_sig = theme.signal(SignalPriority::Error);
    let terminated = matches!(alert.phase, WatchdogEntryPhase::Terminated);
    let is_current_thread = active_thread_id == Some(alert.thread_id.as_str());
    let title = display_alert_title(alert);
    let subject_prefix = if alert.is_parent { "主会话" } else { "子会话" };
    let steps = build_timeline_steps(&alert.phase);
    let detail_trimmed = alert.detail.trim();
    let show_detail_section = terminated || !detail_trimmed.is_empty();
    let summary_text = if !detail_trimmed.is_empty() {
        detail_trimmed.to_string()
    } else {
        "看门狗已自动终止该静默会话".to_string()
    };

    let mut steps_row = div().flex().flex_row().flex_wrap().items_center();

    for (idx, step) in steps.iter().enumerate() {
        let node_el: AnyElement = match step.state {
            TimelineStepState::Done => div()
                .size(px(8.))
                .rounded_full()
                .flex_shrink_0()
                .bg(theme.text_muted)
                .into_any_element(),
            TimelineStepState::Active => render_status_dot(
                pending_sig.dot,
                8.0,
                true,
                theme.reduce_motion,
                format!("watchdog-step-dot-{}-{idx}", alert.thread_id),
            ),
            TimelineStepState::Error => div()
                .size(px(8.))
                .rounded_full()
                .flex_shrink_0()
                .bg(error_sig.dot)
                .into_any_element(),
            TimelineStepState::Pending => div()
                .size(px(8.))
                .rounded_full()
                .flex_shrink_0()
                .border_1()
                .border_color(theme.line_strong)
                .into_any_element(),
        };

        let label_color = match step.state {
            TimelineStepState::Done => theme.text_muted,
            TimelineStepState::Active => pending_sig.ink,
            TimelineStepState::Error => error_sig.ink,
            TimelineStepState::Pending => theme.text_faint,
        };

        let step_el = div()
            .flex()
            .flex_row()
            .items_center()
            .py(px(2.))
            .gap(px(6.))
            .whitespace_nowrap()
            .child(node_el)
            .child(
                div()
                    .text_size(px(theme.typo.caption_size))
                    .font_features(theme.tabular_nums())
                    .text_color(label_color)
                    .child(step.label.clone()),
            )
            .when_some(step.progress_ratio, |row, ratio| {
                let fill_px = (46.0 * ratio.clamp(0.0, 1.0)).round();
                row.child(
                    div()
                        .w(px(46.))
                        .h(px(2.))
                        .rounded(px(1.))
                        .bg(pending_sig.border)
                        .overflow_hidden()
                        .flex_shrink_0()
                        .child(div().h_full().w(px(fill_px)).bg(pending_sig.dot)),
                )
            });

        steps_row = steps_row.child(step_el);

        if let Some(next_step) = steps.get(idx + 1) {
            let line_on = matches!(step.state, TimelineStepState::Done)
                && !matches!(next_step.state, TimelineStepState::Pending);
            steps_row = steps_row.child(
                div()
                    .w(px(22.))
                    .h(px(1.))
                    .mx(px(8.))
                    .flex_shrink_0()
                    .bg(if line_on {
                        theme.text_muted
                    } else {
                        theme.line_strong
                    }),
            );
        }
    }

    let expand_tid = alert.thread_id.clone();
    let expand_shell = shell.clone();
    let view_tid = alert.thread_id.clone();
    let view_shell = shell.clone();
    let stop_tid = alert.thread_id.clone();
    let stop_shell = shell.clone();
    let ignore_tid = alert.thread_id.clone();
    let ignore_phase = alert.phase.clone();
    let ignore_shell = shell;

    div()
        .id(SharedString::from(format!(
            "watchdog-inline-single-{}",
            alert.thread_id
        )))
        .w_full()
        .border_l_2()
        .border_color(signal.border)
        .pl(px(14.))
        .ml(px(4.))
        .py(px(2.))
        .flex()
        .flex_col()
        .gap(px(8.))
        // Header row
        .child(
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap(px(8.))
                .child(render_status_dot(
                    signal.dot,
                    6.0,
                    !terminated,
                    theme.reduce_motion,
                    format!("watchdog-hdr-dot-{}", alert.thread_id),
                ))
                .child(
                    div()
                        .min_w(px(0.))
                        .text_size(px(theme.typo.ui_sm_size))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.text)
                        .child(format!(
                            "{subject_prefix}「{title}」{}",
                            phase_header_label(&alert.phase)
                        )),
                )
                .child(
                    div()
                        .font(theme.fonts.mono_font.clone())
                        .font_features(theme.tabular_nums())
                        .text_size(px(theme.typo.caption_size))
                        .text_color(theme.text_faint)
                        .child(format!("已静默 {}s", alert.stalled_secs)),
                ),
        )
        // Horizontal 4-node timeline
        .child(steps_row)
        // Compact summary + collapsible diagnostics detail
        .when(show_detail_section, |col| {
            let full_detail = if detail_trimmed.is_empty() {
                "无额外诊断明细".to_string()
            } else {
                detail_trimmed.to_string()
            };
            let tid_display = alert.thread_id.clone();
            let parent_display = alert.parent_thread_id.clone();
            let stalled_secs = alert.stalled_secs;
            col.child(
                div()
                    .w_full()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.))
                    .child(
                        div()
                            .min_w(px(0.))
                            .flex_1()
                            .truncate()
                            .text_size(px(theme.typo.caption_size))
                            .text_color(theme.text_muted)
                            .child(summary_text.clone()),
                    )
                    .child(
                        div()
                            .id(SharedString::from(format!(
                                "watchdog-detail-toggle-{}",
                                alert.thread_id
                            )))
                            .h(px(24.))
                            .px(px(8.))
                            .rounded(theme.r_control)
                            .flex_shrink_0()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(4.))
                            .cursor_pointer()
                            .text_size(px(theme.typo.caption_size))
                            .text_color(theme.text_muted)
                            .hover(|s| s.bg(theme.hover).text_color(theme.text))
                            .active(|s| s.bg(theme.active))
                            .on_click(move |_, _, cx| {
                                cx.stop_propagation();
                                let _ = expand_shell.update(cx, |this, cx| {
                                    this.toggle_watchdog_alert_expanded(expand_tid.clone(), cx);
                                });
                            })
                            .child(if expanded { "收起" } else { "详情" })
                            .child(
                                svg()
                                    .path(if expanded {
                                        IconName::ChevronUp.path()
                                    } else {
                                        IconName::ChevronDown.path()
                                    })
                                    .size(px(12.))
                                    .text_color(theme.text_faint),
                            ),
                    ),
            )
            .when(expanded, |col| {
                col.child(
                    div()
                        .id(SharedString::from(format!(
                            "watchdog-detail-box-{}",
                            alert.thread_id
                        )))
                        .w_full()
                        .bg(theme.inset)
                        .border_1()
                        .border_color(theme.line)
                        .rounded(theme.r_md)
                        .px(px(11.))
                        .py(px(9.))
                        .flex()
                        .flex_col()
                        .gap(px(5.))
                        .child(render_diag_row(
                            theme,
                            "诊断详情",
                            full_detail,
                            false,
                        ))
                        .child(render_diag_row(
                            theme,
                            "目标会话",
                            tid_display,
                            true,
                        ))
                        .when_some(parent_display, |box_el, pid| {
                            box_el.child(render_diag_row(theme, "所属主会话", pid, true))
                        })
                        .child(render_diag_row(
                            theme,
                            "静默时长",
                            format!("{stalled_secs}s"),
                            true,
                        )),
                )
            })
        })
        // Lightweight ghost action row
        .child(
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap(px(4.))
                .ml(px(-8.))
                .child(if is_current_thread {
                    div()
                        .id(SharedString::from(format!(
                            "watchdog-view-current-{}",
                            alert.thread_id
                        )))
                        .h(px(24.))
                        .px(px(8.))
                        .rounded(theme.r_control)
                        .flex()
                        .items_center()
                        .text_size(px(theme.typo.caption_size))
                        .text_color(theme.disabled_text_color())
                        .cursor_default()
                        .child("查看")
                        .into_any_element()
                } else {
                    div()
                        .id(SharedString::from(format!(
                            "watchdog-view-{}",
                            alert.thread_id
                        )))
                        .h(px(24.))
                        .px(px(8.))
                        .rounded(theme.r_control)
                        .flex()
                        .items_center()
                        .cursor_pointer()
                        .text_size(px(theme.typo.caption_size))
                        .text_color(theme.text_muted)
                        .hover(|s| s.bg(theme.hover).text_color(theme.text))
                        .active(|s| s.bg(theme.active))
                        .on_click(move |_, window, cx| {
                            cx.stop_propagation();
                            let _ = view_shell.update(cx, |this, cx| {
                                this.select_thread(view_tid.clone(), None, window, cx);
                            });
                        })
                        .child("查看")
                        .into_any_element()
                })
                .when(!terminated, |row| {
                    row.child(
                        div()
                            .id(SharedString::from(format!(
                                "watchdog-stop-{}",
                                alert.thread_id
                            )))
                            .h(px(24.))
                            .px(px(8.))
                            .rounded(theme.r_control)
                            .flex()
                            .items_center()
                            .cursor_pointer()
                            .text_size(px(theme.typo.caption_size))
                            .text_color(error_sig.ink)
                            .hover(|s| s.bg(error_sig.bg))
                            .active(|s| s.bg(theme.press_danger_bg()))
                            .on_click(move |_, _, cx| {
                                cx.stop_propagation();
                                let _ = stop_shell.update(cx, |this, cx| {
                                    this.stop_watchdog_alert_thread(stop_tid.clone(), cx);
                                });
                            })
                            .child("终止"),
                    )
                })
                .child(
                    div()
                        .id(SharedString::from(format!(
                            "watchdog-ignore-{}",
                            alert.thread_id
                        )))
                        .h(px(24.))
                        .px(px(8.))
                        .rounded(theme.r_control)
                        .flex()
                        .items_center()
                        .cursor_pointer()
                        .text_size(px(theme.typo.caption_size))
                        .text_color(theme.text_muted)
                        .hover(|s| s.bg(theme.hover).text_color(theme.text))
                        .active(|s| s.bg(theme.active))
                        .on_click(move |_, _, cx| {
                            cx.stop_propagation();
                            let _ = ignore_shell.update(cx, |this, cx| {
                                this.ignore_watchdog_alert(
                                    ignore_tid.clone(),
                                    ignore_phase.clone(),
                                    cx,
                                );
                            });
                        })
                        .child("忽略"),
                ),
        )
        .into_any_element()
}

fn render_diag_row(theme: &GpuiTheme, label: &str, value: String, mono: bool) -> AnyElement {
    let val_el = div()
        .min_w(px(0.))
        .flex_1()
        .text_size(px(if mono {
            theme.typo.code_size
        } else {
            theme.typo.caption_size
        }))
        .text_color(theme.text)
        .when(mono, |el| {
            el.font(theme.fonts.mono_font.clone())
                .font_features(theme.tabular_nums())
        })
        .child(value);

    div()
        .w_full()
        .flex()
        .flex_row()
        .items_start()
        .gap(px(12.))
        .child(
            div()
                .w(px(72.))
                .flex_shrink_0()
                .text_size(px(theme.typo.caption_size))
                .text_color(theme.text_faint)
                .child(label.to_string()),
        )
        .child(val_el)
        .into_any_element()
}

fn render_multi_alert_timeline(
    theme: &GpuiTheme,
    visible_alerts: &[WatchdogAlertEntry],
    active_thread_id: Option<&str>,
    shell: WeakEntity<WorkbenchShell>,
) -> AnyElement {
    let overall_priority = alerts_overall_priority(visible_alerts);
    let overall_signal = theme.signal(overall_priority);
    let pending_sig = theme.signal(SignalPriority::Pending);
    let error_sig = theme.signal(SignalPriority::Error);
    let summary_counts = format_multi_alert_summary(visible_alerts);

    let mut rows_col = div().w_full().flex().flex_col().gap(px(2.));
    for (idx, alert) in visible_alerts.iter().enumerate() {
        let row_priority = alert_signal_priority(&alert.phase);
        let row_signal = theme.signal(row_priority);
        let terminated = matches!(alert.phase, WatchdogEntryPhase::Terminated);
        let is_current_thread = active_thread_id == Some(alert.thread_id.as_str());
        let title = display_alert_title(alert).to_string();
        let tooltip_text = if alert.detail.trim().is_empty() {
            format!("{title} · 已静默 {}s", alert.stalled_secs)
        } else {
            format!(
                "{title} · 已静默 {}s · {}",
                alert.stalled_secs,
                alert.detail.trim()
            )
        };
        let dots = build_mini_phase_dots(&alert.phase);
        let mut mini_dots = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(3.))
            .flex_shrink_0();
        for (dot_idx, dot_state) in dots.iter().enumerate() {
            let dot_color = match dot_state {
                TimelineStepState::Done => theme.text_muted,
                TimelineStepState::Active => pending_sig.dot,
                TimelineStepState::Error => error_sig.dot,
                TimelineStepState::Pending => theme.line_strong,
            };
            mini_dots = mini_dots.child(
                div()
                    .size(px(5.))
                    .rounded_full()
                    .flex_shrink_0()
                    .bg(dot_color),
            );
            if dot_idx + 1 < dots.len() {
                mini_dots = mini_dots.child(
                    div()
                        .w(px(8.))
                        .h(px(1.))
                        .flex_shrink_0()
                        .bg(theme.line_strong),
                );
            }
        }

        let view_tid = alert.thread_id.clone();
        let view_shell = shell.clone();
        let stop_tid = alert.thread_id.clone();
        let stop_shell = shell.clone();
        let ignore_tid = alert.thread_id.clone();
        let ignore_phase = alert.phase.clone();
        let ignore_shell = shell.clone();

        let row = div()
            .id(SharedString::from(format!(
                "watchdog-multi-row-{}-{idx}",
                alert.thread_id
            )))
            .w_full()
            .h(px(28.))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.))
            .tooltip(move |window, cx| Tooltip::new(tooltip_text.clone()).build(window, cx))
            .child(render_status_dot(
                row_signal.dot,
                6.0,
                !terminated,
                theme.reduce_motion,
                format!("watchdog-multi-dot-{}-{idx}", alert.thread_id),
            ))
            .child(
                div()
                    .w(px(136.))
                    .min_w(px(0.))
                    .truncate()
                    .text_size(px(theme.typo.caption_size))
                    .text_color(theme.text)
                    .child(title),
            )
            .child(mini_dots)
            .child(
                div()
                    .min_w(px(76.))
                    .flex_shrink_0()
                    .font(theme.fonts.mono_font.clone())
                    .font_features(theme.tabular_nums())
                    .text_size(px(theme.typo.caption_size))
                    .text_color(row_signal.ink)
                    .child(phase_compact_label(&alert.phase)),
            )
            .child(div().flex_1())
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(2.))
                    .flex_shrink_0()
                    .child(if is_current_thread {
                        div()
                            .id(SharedString::from(format!(
                                "watchdog-multi-view-cur-{}-{idx}",
                                alert.thread_id
                            )))
                            .h(px(24.))
                            .px(px(8.))
                            .rounded(theme.r_control)
                            .flex()
                            .items_center()
                            .text_size(px(theme.typo.caption_size))
                            .text_color(theme.disabled_text_color())
                            .cursor_default()
                            .child("查看")
                            .into_any_element()
                    } else {
                        div()
                            .id(SharedString::from(format!(
                                "watchdog-multi-view-{}-{idx}",
                                alert.thread_id
                            )))
                            .h(px(24.))
                            .px(px(8.))
                            .rounded(theme.r_control)
                            .flex()
                            .items_center()
                            .cursor_pointer()
                            .text_size(px(theme.typo.caption_size))
                            .text_color(theme.text_muted)
                            .hover(|s| s.bg(theme.hover).text_color(theme.text))
                            .active(|s| s.bg(theme.active))
                            .on_click(move |_, window, cx| {
                                cx.stop_propagation();
                                let _ = view_shell.update(cx, |this, cx| {
                                    this.select_thread(view_tid.clone(), None, window, cx);
                                });
                            })
                            .child("查看")
                            .into_any_element()
                    })
                    .when(!terminated, |actions| {
                        actions.child(
                            div()
                                .id(SharedString::from(format!(
                                    "watchdog-multi-stop-{}-{idx}",
                                    alert.thread_id
                                )))
                                .h(px(24.))
                                .px(px(8.))
                                .rounded(theme.r_control)
                                .flex()
                                .items_center()
                                .cursor_pointer()
                                .text_size(px(theme.typo.caption_size))
                                .text_color(error_sig.ink)
                                .hover(|s| s.bg(error_sig.bg))
                                .active(|s| s.bg(theme.press_danger_bg()))
                                .on_click(move |_, _, cx| {
                                    cx.stop_propagation();
                                    let _ = stop_shell.update(cx, |this, cx| {
                                        this.stop_watchdog_alert_thread(stop_tid.clone(), cx);
                                    });
                                })
                                .child("终止"),
                        )
                    })
                    .child(
                        div()
                            .id(SharedString::from(format!(
                                "watchdog-multi-ignore-{}-{idx}",
                                alert.thread_id
                            )))
                            .h(px(24.))
                            .px(px(8.))
                            .rounded(theme.r_control)
                            .flex()
                            .items_center()
                            .cursor_pointer()
                            .text_size(px(theme.typo.caption_size))
                            .text_color(theme.text_muted)
                            .hover(|s| s.bg(theme.hover).text_color(theme.text))
                            .active(|s| s.bg(theme.active))
                            .on_click(move |_, _, cx| {
                                cx.stop_propagation();
                                let _ = ignore_shell.update(cx, |this, cx| {
                                    this.ignore_watchdog_alert(
                                        ignore_tid.clone(),
                                        ignore_phase.clone(),
                                        cx,
                                    );
                                });
                            })
                            .child("忽略"),
                    ),
            );
        rows_col = rows_col.child(row);
    }

    div()
        .id("watchdog-inline-multi")
        .w_full()
        .border_l_2()
        .border_color(overall_signal.border)
        .pl(px(14.))
        .ml(px(4.))
        .py(px(2.))
        .flex()
        .flex_col()
        .gap(px(8.))
        .child(
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap(px(8.))
                .child(render_status_dot(
                    overall_signal.dot,
                    6.0,
                    overall_priority == SignalPriority::Pending,
                    theme.reduce_motion,
                    "watchdog-multi-hdr-dot".to_string(),
                ))
                .child(
                    div()
                        .text_size(px(theme.typo.ui_sm_size))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.text)
                        .child(format!("后台 {} 个子会话需关注", visible_alerts.len())),
                )
                .when(!summary_counts.is_empty(), |row| {
                    row.child(
                        div()
                            .font(theme.fonts.mono_font.clone())
                            .font_features(theme.tabular_nums())
                            .text_size(px(theme.typo.caption_size))
                            .text_color(theme.text_faint)
                            .child(summary_counts),
                    )
                }),
        )
        .child(rows_col)
        .into_any_element()
}

fn render_recovered_divider(theme: &GpuiTheme, notice: &WatchdogRecoveredNotice) -> AnyElement {
    div()
        .id(SharedString::from(format!(
            "watchdog-recovered-{}",
            notice.thread_id
        )))
        .w_full()
        .py(px(4.))
        .flex()
        .flex_row()
        .items_center()
        .gap(px(10.))
        .child(div().flex_1().h(px(1.)).bg(theme.line))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(5.))
                .font_features(theme.tabular_nums())
                .text_size(px(theme.typo.caption_size))
                .child(
                    svg()
                        .path(IconName::Check.path())
                        .size(px(12.))
                        .flex_shrink_0()
                        .text_color(theme.signal_success_ink),
                )
                .child(
                    div()
                        .text_color(theme.text_muted)
                        .child(format!(
                            "「{}」静默 {}s 后恢复输出",
                            notice.title, notice.stalled_secs
                        )),
                ),
        )
        .child(div().flex_1().h(px(1.)).bg(theme.line))
        .into_any_element()
}

/// Renders the high-priority scrolled-away floating watchdog bubble (`WO-121`), sharing the same
/// floating capsule visual family as the standard "回到底部" bubble.
pub fn render_floating_watchdog_bubble(
    theme: &GpuiTheme,
    tone: SignalPriority,
    label: String,
    count: usize,
    shell: WeakEntity<WorkbenchShell>,
) -> AnyElement {
    let signal = theme.signal(tone);
    let tooltip_text = if count > 1 {
        format!("{count} 个看门狗告警 · 点击回到底部查看时间轴")
    } else {
        "点击回到底部查看看门狗内联时间轴".to_string()
    };
    div()
        .absolute()
        .bottom(px(12.))
        .left_0()
        .right_0()
        .flex()
        .justify_center()
        .child(
            div()
                .id("btn-watchdog-jump-to-bottom")
                .h(px(32.))
                .px(px(13.))
                .rounded(theme.r_control)
                .bg(theme.floating)
                .border_1()
                .border_color(signal.border)
                .shadow(theme.sh_floating.clone())
                .cursor_pointer()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(7.))
                .hover(|s| s.bg(theme.hover))
                .active(|s| s.bg(theme.active))
                .tooltip(move |window, cx| Tooltip::new(tooltip_text.clone()).build(window, cx))
                .on_click(move |_, _, cx| {
                    cx.stop_propagation();
                    let _ = shell.update(cx, |this, cx| {
                        this.jump_transcript_to_bottom(cx);
                    });
                })
                .child(render_status_dot(
                    signal.dot,
                    6.0,
                    tone == SignalPriority::Pending,
                    theme.reduce_motion,
                    "watchdog-float-dot".to_string(),
                ))
                .child(
                    div()
                        .font_features(theme.tabular_nums())
                        .text_size(px(theme.typo.ui_sm_size))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(signal.ink)
                        .child(label),
                )
                .child(
                    svg()
                        .path(IconName::ArrowDown.path())
                        .size(px(13.))
                        .text_color(signal.ink),
                ),
        )
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_alert(
        thread_id: &str,
        title: &str,
        stalled_secs: u64,
        phase: WatchdogEntryPhase,
    ) -> WatchdogAlertEntry {
        WatchdogAlertEntry {
            thread_id: thread_id.to_string(),
            parent_thread_id: Some("parent-1".to_string()),
            title: title.to_string(),
            is_parent: false,
            stalled_secs,
            phase,
            detail: "工具已启动，等待 stdout".to_string(),
        }
    }

    #[test]
    fn wo_121_resolve_floating_tail_bubble_prioritizes_watchdog_over_jump_to_bottom() {
        let obs = sample_alert(
            "thr-1",
            "施工子会话",
            72,
            WatchdogEntryPhase::Observing { remaining_secs: 18 },
        );
        let judging = sample_alert("thr-2", "审查子会话", 92, WatchdogEntryPhase::Judging);
        let term = sample_alert("thr-3", "黑盒验收", 131, WatchdogEntryPhase::Terminated);
        let wake = sample_alert(
            "thr-4",
            "主监督",
            95,
            WatchdogEntryPhase::ParentWakeAttempted,
        );

        // At bottom: inline Scheme C is visible -> no floating bubble even with active alerts.
        assert_eq!(
            resolve_floating_tail_bubble(&[obs.clone()], false, "回到底部"),
            FloatingTailBubble::None
        );
        assert_eq!(
            resolve_floating_tail_bubble(&[], false, "回到底部"),
            FloatingTailBubble::None
        );

        // Scrolled away with no alerts -> standard JumpToBottom bubble.
        assert_eq!(
            resolve_floating_tail_bubble(&[], true, "回到底部 · 2 条新消息"),
            FloatingTailBubble::JumpToBottom {
                label: "回到底部 · 2 条新消息".to_string(),
            }
        );

        // Scrolled away with single Observing alert -> Pending WatchdogAlert supersedes JumpToBottom.
        assert_eq!(
            resolve_floating_tail_bubble(&[obs.clone()], true, "回到底部"),
            FloatingTailBubble::WatchdogAlert {
                tone: SignalPriority::Pending,
                label: "看门狗 · 施工子会话 观察中 18s".to_string(),
                count: 1,
            }
        );

        // Scrolled away with single Judging alert -> Pending tone.
        assert_eq!(
            resolve_floating_tail_bubble(&[judging.clone()], true, "回到底部"),
            FloatingTailBubble::WatchdogAlert {
                tone: SignalPriority::Pending,
                label: "看门狗 · 审查子会话 模型复核中".to_string(),
                count: 1,
            }
        );

        // Scrolled away with single Terminated alert -> Error tone.
        assert_eq!(
            resolve_floating_tail_bubble(&[term.clone()], true, "回到底部"),
            FloatingTailBubble::WatchdogAlert {
                tone: SignalPriority::Error,
                label: "看门狗 · 黑盒验收 已确认卡死".to_string(),
                count: 1,
            }
        );

        // Scrolled away with single ParentWakeAttempted alert -> Pending tone.
        assert_eq!(
            resolve_floating_tail_bubble(&[wake], true, "回到底部"),
            FloatingTailBubble::WatchdogAlert {
                tone: SignalPriority::Pending,
                label: "看门狗 · 主监督 已尝试唤醒".to_string(),
                count: 1,
            }
        );

        // Multi-alert without Terminated -> Pending tone.
        assert_eq!(
            resolve_floating_tail_bubble(&[obs.clone(), judging.clone()], true, "回到底部"),
            FloatingTailBubble::WatchdogAlert {
                tone: SignalPriority::Pending,
                label: "看门狗 · 2 个子会话需关注".to_string(),
                count: 2,
            }
        );

        // Multi-alert containing Terminated -> Error tone with terminated count.
        assert_eq!(
            resolve_floating_tail_bubble(&[obs, term, judging], true, "回到底部"),
            FloatingTailBubble::WatchdogAlert {
                tone: SignalPriority::Error,
                label: "看门狗 · 3 个告警（1 已终止）".to_string(),
                count: 3,
            }
        );
    }

    #[test]
    fn wo_121_timeline_steps_mapping_and_progress_bounds() {
        // Observing at 0s, 15s, 30s, and >30s clamping.
        let s0 = build_timeline_steps(&WatchdogEntryPhase::Observing { remaining_secs: 0 });
        assert_eq!(s0.len(), 4);
        assert_eq!(s0[0].state, TimelineStepState::Done);
        assert_eq!(s0[1].state, TimelineStepState::Active);
        assert_eq!(s0[1].label, "观察窗 0s");
        assert_eq!(s0[1].progress_ratio, Some(0.0));
        assert_eq!(s0[2].state, TimelineStepState::Pending);
        assert_eq!(s0[3].state, TimelineStepState::Pending);

        let s15 = build_timeline_steps(&WatchdogEntryPhase::Observing { remaining_secs: 15 });
        assert!((s15[1].progress_ratio.unwrap() - 0.5).abs() < 1e-6);

        let s30 = build_timeline_steps(&WatchdogEntryPhase::Observing { remaining_secs: 30 });
        assert_eq!(s30[1].progress_ratio, Some(1.0));

        let s45 = build_timeline_steps(&WatchdogEntryPhase::Observing { remaining_secs: 45 });
        assert_eq!(s45[1].progress_ratio, Some(1.0));
        assert_eq!(s45[1].label, "观察窗 45s");

        // Judging
        let sj = build_timeline_steps(&WatchdogEntryPhase::Judging);
        assert_eq!(sj.len(), 4);
        assert_eq!(sj[0].state, TimelineStepState::Done);
        assert_eq!(sj[1].state, TimelineStepState::Done);
        assert_eq!(sj[2].state, TimelineStepState::Active);
        assert_eq!(sj[2].label, "模型复核中");
        assert_eq!(sj[3].state, TimelineStepState::Pending);

        // Terminated
        let st = build_timeline_steps(&WatchdogEntryPhase::Terminated);
        assert_eq!(st.len(), 4);
        assert_eq!(st[0].state, TimelineStepState::Done);
        assert_eq!(st[1].state, TimelineStepState::Done);
        assert_eq!(st[2].state, TimelineStepState::Done);
        assert_eq!(st[2].label, "复核：卡死");
        assert_eq!(st[3].state, TimelineStepState::Error);
        assert_eq!(st[3].label, "已终止");

        // ParentWakeAttempted
        let sw = build_timeline_steps(&WatchdogEntryPhase::ParentWakeAttempted);
        assert_eq!(sw.len(), 3);
        assert_eq!(sw[0].state, TimelineStepState::Done);
        assert_eq!(sw[1].state, TimelineStepState::Done);
        assert_eq!(sw[2].state, TimelineStepState::Active);
        assert_eq!(sw[2].label, "已尝试唤醒主会话");

        // 4-dot mini strip
        assert_eq!(
            build_mini_phase_dots(&WatchdogEntryPhase::Observing { remaining_secs: 10 }),
            [
                TimelineStepState::Done,
                TimelineStepState::Active,
                TimelineStepState::Pending,
                TimelineStepState::Pending,
            ]
        );
        assert_eq!(
            build_mini_phase_dots(&WatchdogEntryPhase::Judging),
            [
                TimelineStepState::Done,
                TimelineStepState::Done,
                TimelineStepState::Active,
                TimelineStepState::Pending,
            ]
        );
        assert_eq!(
            build_mini_phase_dots(&WatchdogEntryPhase::Terminated),
            [
                TimelineStepState::Done,
                TimelineStepState::Done,
                TimelineStepState::Done,
                TimelineStepState::Error,
            ]
        );
    }

    #[test]
    fn wo_121_detect_watchdog_recovered_notice_handles_natural_ignored_and_escalated() {
        let now = Instant::now();
        let obs = sample_alert(
            "thr-1",
            "施工子会话",
            64,
            WatchdogEntryPhase::Observing { remaining_secs: 26 },
        );
        let judging = sample_alert("thr-2", "复核子会话", 91, WatchdogEntryPhase::Judging);
        let term = sample_alert("thr-1", "施工子会话", 95, WatchdogEntryPhase::Terminated);
        let empty_ignored = HashSet::new();

        // Observing disappears naturally -> triggers recovered notice.
        let notice = detect_watchdog_recovered_notice(&[obs.clone()], &[], &empty_ignored, now)
            .expect("Observing disappearing naturally should produce recovered notice");
        assert_eq!(notice.thread_id, "thr-1");
        assert_eq!(notice.title, "施工子会话");
        assert_eq!(notice.stalled_secs, 64);
        assert!(!notice.is_expired(now + Duration::from_secs(7)));
        assert!(notice.is_expired(now + WATCHDOG_RECOVERED_NOTICE_TTL));

        // Judging disappears naturally -> triggers recovered notice.
        let notice_j =
            detect_watchdog_recovered_notice(&[judging.clone()], &[], &empty_ignored, now)
                .expect("Judging disappearing naturally should produce recovered notice");
        assert_eq!(notice_j.thread_id, "thr-2");
        assert_eq!(notice_j.stalled_secs, 91);

        // User manually ignored Observing -> disappearing must NOT produce recovered notice.
        let mut ignored = HashSet::new();
        ignored.insert((obs.thread_id.clone(), std::mem::discriminant(&obs.phase)));
        assert_eq!(
            detect_watchdog_recovered_notice(&[obs.clone()], &[], &ignored, now),
            None
        );

        // Observing escalates to Terminated -> must NOT produce recovered notice.
        assert_eq!(
            detect_watchdog_recovered_notice(&[obs.clone()], &[term.clone()], &empty_ignored, now),
            None
        );

        // Terminated disappears (dismissed) -> must NOT produce recovered notice.
        assert_eq!(
            detect_watchdog_recovered_notice(&[term], &[], &empty_ignored, now),
            None
        );
    }

    #[test]
    fn wo_121_multi_alert_summary_and_title_helpers() {
        let obs = sample_alert(
            "thr-1",
            "   ",
            61,
            WatchdogEntryPhase::Observing { remaining_secs: 29 },
        );
        let term = sample_alert("thr-2", "黑盒验收", 120, WatchdogEntryPhase::Terminated);

        assert_eq!(display_alert_title(&obs), "thr-1");
        assert_eq!(display_alert_title(&term), "黑盒验收");
        assert_eq!(truncate_chars("一二三四五六七八", 5), "一二三四五…");
        assert_eq!(truncate_chars("短标题", 5), "短标题");
        assert_eq!(
            format_multi_alert_summary(&[obs.clone(), term.clone()]),
            "1 已终止 · 1 观察/复核中"
        );
        assert_eq!(format_multi_alert_summary(&[term]), "1 已终止");
        assert_eq!(format_multi_alert_summary(&[obs]), "1 观察/复核中");
    }
}
