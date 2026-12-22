//! Three-column adaptive workbench shell hosting sidebar, center thread sheet
//! (virtualized transcript + reading anchor + selection/copy), interactive right-panel
//! left-edge resizer, floating composer with IME guard & model/thinking pickers,
//! real Windows process memory telemetry, and M0 60 token/s streaming benchmark runner.

mod automation;
mod compose;
mod events;
mod files;
pub mod import_sessions;
mod navigation;
pub(crate) use navigation::PendingLibraryAssetJump;
#[cfg(test)]
pub(crate) use navigation::{LibraryAssetJumpPlan, resolve_library_asset_jump_plan};
mod palette;
#[allow(dead_code)] // `open_peer_manager_modal` left unreferenced after wo-070/071 moved peer config to Settings
mod peers;
pub mod session_tabs;
#[cfg(test)]
mod tests;
mod transcript;
mod view;

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use compose::{SubmitGuardState, ThreadMessageQueueState};
#[cfg(test)]
use compose::{
    PendingSubmitKind, QUEUED_SUBMIT_ORIGIN_PREFIX, QueuedMessage, ResolvedQueuedSubmission,
    SUBMIT_GUARD_TIMEOUT, apply_queued_message_to_store_in_memory, enqueue_draft_into_queue,
    is_queued_submit_origin, is_thread_running_for_queue, merge_queued_messages_for_steer,
    restore_queued_message_to_store_draft, should_auto_dequeue_after_state_transition,
};
use gpui::{
    AnyWindowHandle, AppContext as _, Context, Entity, Focusable as _, Global, ScrollHandle,
    Subscription, Task, WeakEntity, Window,
};
use gpui_base::TextSelectionScopeId;
use gpui_component::input::{InputEvent, InputState, TextareaState};
use gpui_component::tree::TreeEvent;
#[cfg(test)]
use peers::REMOTE_SYNC_IN_FLIGHT_TIMEOUT;
use peers::{RemoteHostSyncTracker, extract_remote_error_host_id};
use crate::theme::motion::{
    BottomEdgeSweepState, ColdStartIgnitionClaimed, ColdStartIgnitionState, TurnStartSweepState,
};
use workbench_core::command::{
    CoreEvent, CoreHandle, DEFAULT_EVENT_CHANNEL_CAPACITY, EventSeqGuard, SequencedEvent,
    UiCommand, WatchdogAlertEntry, WatchdogEntryPhase,
};
use workbench_core::control::SubscriberFrame;
use workbench_core::store::WorkspaceThreadCounts;
use workbench_core::layout::{LayoutState, MainContentResizeSide};
use workbench_core::lifecycle::{ProcessReclaimReport, ReclaimPhase};
#[cfg(test)]
use workbench_core::model::SubmitOrigin;
use workbench_core::model::{
    AGY_MODE_DEFAULT, AgyModeOption, CodexRateLimitsSnapshot, ComposerEnterAction,
    DEFAULT_THREAD_SEARCH_PAGE_SIZE, DEFAULT_TRANSCRIPT_PAGE_SIZE, DraftPayload, HarnessKind,
    InteractionPayload, MemoryReadings, SlashPromptTemplate, ThinkingLevel, TranscriptItem,
    WorkbenchStore, attachments_dir_for_db_path, decide_composer_enter_action,
    find_model_option_for_harness, normalize_codex_permission_mode,
};
use workbench_core::peer::IssuedPairingCode;
use workbench_core::process::memory::{EngineMemoryBreakdown, ProcessBucket};
use workbench_core::process::{
    ProcessMemorySample, ProcessTreeTelemetry, sample_current_process_memory,
};
use workbench_core::replay::ReplayBenchStats;
use workbench_core::theme::ThemeMode;

use crate::AutomationConfig;
use crate::composer::ComposerPopupMenu;
use crate::right_panel::{InspectorPage, RightPanelViewTab};
use crate::right_panel::files::RightPanelFilesState;
use crate::thread::table::{ParsedTableBlock, TableLightbox};
use crate::sidebar::{
    ArchiveThreadConfirmState, PeerHostGroupState, PeerModalFeedback, RenameThreadModalState,
    SidebarHostFilter, ThreadContextMenuState, ThreadDragThresholdTracker,
    WorkspaceContextMenuState,
};
use navigation::WorkspaceEmptyDraftCache;
#[cfg(test)]
use navigation::resolve_new_thread_harness;
use crate::thread::TranscriptController;
use crate::thread::annotations::{BtwQueueItem, PendingAnnotationPopover};
use crate::window::LaunchConfig;

#[allow(dead_code)]
const MEMORY_POLL_INTERVAL: Duration = Duration::from_secs(5);
const TOPBAR_MEMORY_POLL_INTERVAL: Duration = Duration::from_secs(5);
const RUNTIME_MONITOR_POLL_INTERVAL: Duration = Duration::from_secs(2);
const REMOTE_SYNC_POLL_INTERVAL: Duration = Duration::from_millis(2500);
pub(crate) const CURSOR_BLINK_IDLE_TIMEOUT: Duration = Duration::from_secs(5);

const CODEX_CONFIG_WARNING_TOAST_MAX_CHARS: usize = 96;
pub(super) const FORK_IN_PROGRESS_TOAST: &str = "正在分叉会话…";
pub(super) const FORK_BUSY_TOAST: &str = "正在分叉会话，请稍候…";
pub(super) const FORK_SUCCESS_TOAST: &str = "已分叉至新会话";

/// Deduplicates a static Codex configuration warning across the current process lifetime and
/// returns a concise single-line toast summary on first occurrence (`WO-057`).
pub(super) fn record_codex_config_warning_toast(
    seen: &mut BTreeSet<String>,
    raw_message: &str,
) -> Option<String> {
    let normalized = raw_message
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if normalized.is_empty() || !seen.insert(normalized.clone()) {
        return None;
    }
    let summary = if normalized.chars().count() > CODEX_CONFIG_WARNING_TOAST_MAX_CHARS {
        let truncated: String = normalized
            .chars()
            .take(CODEX_CONFIG_WARNING_TOAST_MAX_CHARS)
            .collect();
        format!("{truncated}…")
    } else {
        normalized
    };
    Some(format!("Codex 配置提示：{summary}"))
}

/// Guards async `UiCommand::ForkThread` dispatch against rapid duplicate clicks (`WO-057`).
pub(super) fn try_begin_async_fork(
    forking_in_progress: &mut bool,
) -> Result<&'static str, &'static str> {
    if *forking_in_progress {
        Err(FORK_BUSY_TOAST)
    } else {
        *forking_in_progress = true;
        Ok(FORK_IN_PROGRESS_TOAST)
    }
}

/// Clears the in-flight fork guard upon `CoreEvent::ThreadForked` (`WO-057`).
pub(super) fn finish_fork_success(forking_in_progress: &mut bool) -> &'static str {
    *forking_in_progress = false;
    FORK_SUCCESS_TOAST
}

/// Clears the in-flight fork guard and formats the error toast when `CoreEvent::Error`
/// reports a `ForkThread` failure (`WO-057`).
pub(super) fn finish_fork_error(
    forking_in_progress: &mut bool,
    operation: &str,
    message: &str,
) -> Option<String> {
    if operation == "ForkThread" {
        *forking_in_progress = false;
        Some(format!("分叉失败：{message}"))
    } else {
        None
    }
}

/// Bounded ring buffer storing recent main-process private working set samples (in KiB)
/// for the topbar memory pill and runtime monitor sparkline (`WO-048`), plus cumulative
/// startup-to-now average and strictly main-process peak tracking (`WO-107`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct MemoryHistoryRing {
    samples_kib: Vec<u64>,
    total_samples_kib: u128,
    sample_count: u64,
    peak_kib: Option<u64>,
}

impl MemoryHistoryRing {
    pub(crate) const MAX_SAMPLES: usize = 20;

    pub(crate) fn new() -> Self {
        Self {
            samples_kib: Vec::with_capacity(Self::MAX_SAMPLES),
            total_samples_kib: 0,
            sample_count: 0,
            peak_kib: None,
        }
    }

    pub(crate) fn push(&mut self, kib: u64) {
        if self.samples_kib.len() >= Self::MAX_SAMPLES {
            let overflow = self.samples_kib.len() + 1 - Self::MAX_SAMPLES;
            self.samples_kib.drain(0..overflow);
        }
        self.samples_kib.push(kib);
        self.total_samples_kib = self.total_samples_kib.saturating_add(u128::from(kib));
        self.sample_count = self.sample_count.saturating_add(1);
        self.peak_kib = Some(self.peak_kib.map_or(kib, |prev| prev.max(kib)));
    }

    #[cfg(test)]
    pub(crate) fn samples(&self) -> &[u64] {
        &self.samples_kib
    }

    pub(crate) fn sample_count(&self) -> u64 {
        self.sample_count
    }

    #[cfg(test)]
    pub(crate) fn total_samples_kib(&self) -> u128 {
        self.total_samples_kib
    }

    /// Returns the cumulative average main-process private working set (in KiB) across every
    /// sample collected since startup (not just the bounded 20-point sparkline window).
    pub(crate) fn average_kib(&self) -> Option<u64> {
        if self.sample_count == 0 {
            None
        } else {
            let denom = u128::from(self.sample_count);
            let rounded = self.total_samples_kib.saturating_add(denom / 2) / denom;
            u64::try_from(rounded).ok()
        }
    }

    /// Returns the strictly main-process private working set peak (in KiB) since startup.
    pub(crate) fn peak_kib(&self) -> Option<u64> {
        self.peak_kib
    }

    #[cfg(test)]
    pub(crate) fn latest_kib(&self) -> Option<u64> {
        self.samples_kib.last().copied()
    }

    /// Formats a memory reading in KiB as compact `XX.X MB` for the topbar pill and monitor readout.
    pub(crate) fn format_compact_mb(kib: Option<u64>) -> String {
        match kib {
            Some(v) => format!("{:.1} MB", (v as f64) / 1024.0),
            None => "待采样".to_string(),
        }
    }

    /// Normalizes recorded history samples into `[0.0, 1.0]` Y-coordinates (`0.0` = bottom, `1.0` = top)
    /// for rendering the trend sparkline without division-by-zero or `NaN`.
    pub(crate) fn normalized_points(&self) -> Vec<f32> {
        match self.samples_kib.as_slice() {
            [] => Vec::new(),
            [_single] => vec![0.5, 0.5],
            samples => {
                let min_kib = samples.iter().copied().min().unwrap_or(0);
                let max_kib = samples.iter().copied().max().unwrap_or(min_kib);
                let span = max_kib.saturating_sub(min_kib);
                if span < 64 {
                    let mid = (min_kib as f32 + max_kib as f32) * 0.5;
                    samples
                        .iter()
                        .map(|&v| (((v as f32 - mid) / 64.0).clamp(-0.35, 0.35) + 0.5))
                        .collect()
                } else {
                    let span_f = span as f32;
                    samples
                        .iter()
                        .map(|&v| ((v.saturating_sub(min_kib)) as f32 / span_f).clamp(0.0, 1.0))
                        .collect()
                }
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RuntimeMonitorProcessTone {
    Success,
    Pending,
    Error,
    Running,
    Muted,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct RuntimeMonitorProcessRow {
    pub name: String,
    pub pid_text: String,
    pub status_text: String,
    pub tone: RuntimeMonitorProcessTone,
    pub mem_text: String,
}

pub(super) fn format_runtime_monitor_pid_list(pids: &[u32]) -> String {
    match pids {
        [] => "—".to_string(),
        [single] => single.to_string(),
        [first, rest @ ..] => format!("{first} (+{})", rest.len()),
    }
}

pub(super) fn format_primary_memory_subtitle(
    app_pid: u32,
    avg_kib: Option<u64>,
    peak_kib: Option<u64>,
) -> String {
    let avg_label = MemoryHistoryRing::format_compact_mb(avg_kib);
    let peak_label = MemoryHistoryRing::format_compact_mb(peak_kib);
    format!("Workbench · PID {app_pid} · 均值 {avg_label} · 峰值 {peak_label}")
}

/// Builds mutually-exclusive subprocess rows (`codex`, `pi`, `agy`, and optional `child / MCP`)
/// for the runtime monitor modal (`WO-107`). Engines that are reclaimed or have zero live PIDs
/// always display `0.0 MB` and `—`, never inheriting another bucket's memory.
pub(super) fn build_runtime_monitor_process_rows(
    reclaim_reports: [ProcessReclaimReport; 3],
    breakdown: Option<&EngineMemoryBreakdown>,
    telemetry: Option<&ProcessTreeTelemetry>,
    readings: &MemoryReadings,
) -> (Vec<RuntimeMonitorProcessRow>, usize) {
    let mut rows = Vec::with_capacity(4);
    let mut active_proc_count = 0usize;

    for (harness, rep) in [HarnessKind::Codex, HarnessKind::Pi, HarnessKind::Agy]
        .into_iter()
        .zip(reclaim_reports)
    {
        let bucket = match harness {
            HarnessKind::Codex => ProcessBucket::Codex,
            HarnessKind::Pi => ProcessBucket::Pi,
            HarnessKind::Agy => ProcessBucket::Agy,
        };
        let fully_reclaimed = rep.phase == ReclaimPhase::Reclaimed && !rep.process_running;

        let (pids, mem_kib, is_alive) = if let Some(bd) = breakdown {
            let bucket_pids = bd.pids_for(bucket);
            let alive = !bucket_pids.is_empty() && !fully_reclaimed;
            if alive {
                (bucket_pids.to_vec(), bd.private_ws_kib_for(bucket), true)
            } else {
                (Vec::new(), 0, false)
            }
        } else if harness == HarnessKind::Codex {
            let codex_pid = telemetry.and_then(|t| t.codex_pid);
            let alive = !fully_reclaimed && (rep.process_running || codex_pid.is_some());
            let pids = if alive {
                codex_pid.into_iter().collect()
            } else {
                Vec::new()
            };
            let kib = if alive {
                readings.codex_private_ws_kib.unwrap_or(0)
            } else {
                0
            };
            (pids, kib, alive)
        } else {
            let alive = !fully_reclaimed && rep.process_running && rep.alive_child_processes > 0;
            (Vec::new(), 0, alive)
        };

        if is_alive {
            active_proc_count += pids.len().max(1);
        }

        let pid_text = if !pids.is_empty() {
            format_runtime_monitor_pid_list(&pids)
        } else if is_alive && breakdown.is_none() && rep.alive_child_processes > 0 {
            format!("{} 进程", rep.alive_child_processes)
        } else {
            "—".to_string()
        };

        let (status_text, tone) = match rep.phase {
            ReclaimPhase::Reclaiming => ("回收中".to_string(), RuntimeMonitorProcessTone::Pending),
            ReclaimPhase::Blocked => ("受阻/活跃".to_string(), RuntimeMonitorProcessTone::Pending),
            ReclaimPhase::Failed => ("异常".to_string(), RuntimeMonitorProcessTone::Error),
            ReclaimPhase::Reclaimed if is_alive => {
                ("运行中".to_string(), RuntimeMonitorProcessTone::Success)
            }
            ReclaimPhase::Reclaimed => ("已回收".to_string(), RuntimeMonitorProcessTone::Success),
            ReclaimPhase::Idle if is_alive => {
                ("运行中".to_string(), RuntimeMonitorProcessTone::Success)
            }
            ReclaimPhase::Idle => ("空闲待命".to_string(), RuntimeMonitorProcessTone::Muted),
        };

        let mem_text = MemoryHistoryRing::format_compact_mb(Some(mem_kib));
        rows.push(RuntimeMonitorProcessRow {
            name: harness.code().to_string(),
            pid_text,
            status_text,
            tone,
            mem_text,
        });
    }

    if let Some(bd) = breakdown {
        if !bd.mcp_other_pids.is_empty() {
            active_proc_count += bd.mcp_other_pids.len();
            rows.push(RuntimeMonitorProcessRow {
                name: "child / MCP".to_string(),
                pid_text: format_runtime_monitor_pid_list(&bd.mcp_other_pids),
                status_text: "存活".to_string(),
                tone: RuntimeMonitorProcessTone::Running,
                mem_text: MemoryHistoryRing::format_compact_mb(Some(
                    bd.mcp_other_private_ws_kib(),
                )),
            });
        }
    } else if let Some(tel) = telemetry {
        let extra_pids: Vec<u32> = tel
            .alive_child_pids
            .iter()
            .copied()
            .filter(|&pid| Some(pid) != tel.codex_pid)
            .collect();
        if !extra_pids.is_empty() {
            active_proc_count += extra_pids.len();
            rows.push(RuntimeMonitorProcessRow {
                name: "child / MCP".to_string(),
                pid_text: format_runtime_monitor_pid_list(&extra_pids),
                status_text: "存活".to_string(),
                tone: RuntimeMonitorProcessTone::Running,
                mem_text: MemoryHistoryRing::format_compact_mb(Some(
                    tel.other_children_private_ws_kib(),
                )),
            });
        }
    }

    let live_badge_count = if breakdown.is_some() {
        active_proc_count
    } else {
        readings.active_harness_processes.max(active_proc_count)
    };
    (rows, live_badge_count)
}

/// Computes a safe, non-panicking summary of local SQLite DB + attachment cache sizes on a background thread.
pub(crate) fn compute_local_storage_summary(
    db_path: Option<&std::path::Path>,
    attachments_dir: &std::path::Path,
) -> String {
    fn format_bytes(bytes: u64) -> String {
        if bytes >= 1024 * 1024 {
            format!("{:.1} MB", (bytes as f64) / (1024.0 * 1024.0))
        } else if bytes >= 1024 {
            format!("{:.1} KB", (bytes as f64) / 1024.0)
        } else {
            format!("{bytes} B")
        }
    }

    fn dir_bytes_bounded(root: &std::path::Path, max_entries: usize) -> u64 {
        let mut total = 0u64;
        let mut seen = 0usize;
        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                seen += 1;
                if seen > max_entries {
                    return total;
                }
                let Ok(meta) = entry.metadata() else {
                    continue;
                };
                if meta.is_file() {
                    total = total.saturating_add(meta.len());
                } else if meta.is_dir() {
                    stack.push(entry.path());
                }
            }
        }
        total
    }

    let db_part = match db_path {
        Some(path) => {
            let mut db_bytes = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
            for suffix in ["-wal", "-shm"] {
                let mut sidecar = path.as_os_str().to_os_string();
                sidecar.push(suffix);
                if let Ok(meta) = std::fs::metadata(std::path::PathBuf::from(sidecar)) {
                    db_bytes = db_bytes.saturating_add(meta.len());
                }
            }
            format!("SQLite {}", format_bytes(db_bytes))
        }
        None => "回放模式（无本地库）".to_string(),
    };

    let cache_bytes = dir_bytes_bounded(attachments_dir, 4096);
    format!("{db_part} · 附件缓存 {}", format_bytes(cache_bytes))
}

/// Configures the global GPUI cursor blink policy to stop blinking after 5 seconds of input idle
/// so focused inputs never cause infinite background repaints (`V4-01`).
pub(crate) fn install_idle_cursor_blink_policy(cx: &mut gpui::App) {
    let policy =
        gpui_component::input::CursorBlink::default().with_idle_timeout(CURSOR_BLINK_IDLE_TIMEOUT);
    if cx.has_global::<gpui_component::Theme>() {
        gpui_component::Theme::update(cx, |theme| {
            theme.cursor_blink = policy;
        });
    } else if cx.has_global::<gpui_base::Theme>() {
        cx.global_mut::<gpui_base::Theme>().cursor_blink = policy;
    } else {
        let mut base_theme = gpui_base::Theme::default();
        base_theme.cursor_blink = policy;
        cx.set_global(base_theme);
    }
}

#[derive(Debug, PartialEq, Eq)]
enum TranscriptLink<'a> {
    Local(String),
    Remote(String, String),
    InvalidThread,
    Anchor(&'a str, usize),
    External,
}

fn parse_transcript_link(url: &str, allow_anchor_links: bool) -> TranscriptLink<'_> {
    let url = url.trim();
    if url.starts_with("thread://")
        || url.starts_with("sb://")
        || url.starts_with("workbench://")
    {
        return match crate::thread::watch_notice::parse_notice_uri_target(url) {
            (Some(id), _) => TranscriptLink::Local(id),
            (_, Some((host, id))) => TranscriptLink::Remote(host, id),
            _ => TranscriptLink::InvalidThread,
        };
    }
    if allow_anchor_links
        && let Some((item_id, index)) = workbench_core::model::parse_workbench_anchor_url(url)
    {
        return TranscriptLink::Anchor(item_id, index);
    }
    TranscriptLink::External
}

/// Cross-window global bridge connecting secondary `SettingsWindow` actions to the active
/// `WorkbenchShell` via deferred updates (`V4-27` / `V4-28`, never synchronous cross-entity lease).
#[derive(Clone)]
pub(crate) struct MainShellBridge {
    pub shell: WeakEntity<WorkbenchShell>,
    pub main_window: AnyWindowHandle,
    pub monitor_live_gate: Arc<AtomicBool>,
}

impl Global for MainShellBridge {}

pub(crate) fn set_monitor_live_gate(enabled: bool, cx: &gpui::App) {
    if let Some(bridge) = cx.try_global::<MainShellBridge>() {
        bridge.monitor_live_gate.store(enabled, Ordering::Release);
    }
}

pub(crate) fn monitor_live_gate_arc(cx: &gpui::App) -> Option<Arc<AtomicBool>> {
    cx.try_global::<MainShellBridge>()
        .map(|b| Arc::clone(&b.monitor_live_gate))
}

pub(crate) fn apply_main_shell_monitor_live(enabled: bool, cx: &mut gpui::App) {
    let Some(bridge) = cx.try_global::<MainShellBridge>().cloned() else {
        return;
    };
    bridge.monitor_live_gate.store(enabled, Ordering::Release);
    if let Some(shell) = bridge.shell.upgrade() {
        shell.update(cx, |this, cx| {
            this.set_memory_telemetry_live_enabled(enabled, cx);
        });
    }
}

pub(crate) fn apply_main_shell_default_harness(_harness: HarnessKind, cx: &mut gpui::App) {
    let Some(shell) = cx
        .try_global::<MainShellBridge>()
        .and_then(|b| b.shell.upgrade())
    else {
        return;
    };
    shell.update(cx, |this, cx| {
        this.sync_global_default_harness(cx);
    });
}

/// Applies a `SessionNavMode` change initiated from Settings to the live main shell (`WO-026`).
pub(crate) fn apply_main_shell_session_nav_mode(
    mode: crate::theme::SessionNavMode,
    cx: &mut gpui::App,
) {
    let Some(shell) = cx
        .try_global::<MainShellBridge>()
        .and_then(|b| b.shell.upgrade())
    else {
        return;
    };
    shell.update(cx, |this, cx| {
        this.apply_session_nav_mode(mode, cx);
    });
}

pub(crate) fn apply_main_shell_new_session_model_prefs(
    changed_harness: Option<HarnessKind>,
    cx: &mut gpui::App,
) {
    let Some(shell) = cx
        .try_global::<MainShellBridge>()
        .and_then(|b| b.shell.upgrade())
    else {
        return;
    };
    shell.update(cx, |this, cx| {
        this.sync_new_session_default_model_prefs(changed_harness, cx);
    });
}

pub(crate) fn apply_main_shell_new_session_thinking_pref(
    changed_harness: Option<HarnessKind>,
    cx: &mut gpui::App,
) {
    let Some(shell) = cx
        .try_global::<MainShellBridge>()
        .and_then(|b| b.shell.upgrade())
    else {
        return;
    };
    shell.update(cx, |this, cx| {
        this.sync_new_session_default_thinking_pref(changed_harness, cx);
    });
}

pub(crate) fn apply_main_shell_new_session_mode_prefs(cx: &mut gpui::App) {
    let Some(shell) = cx
        .try_global::<MainShellBridge>()
        .and_then(|b| b.shell.upgrade())
    else {
        return;
    };
    shell.update(cx, |this, cx| {
        this.sync_new_session_default_mode_prefs(cx);
    });
}

pub(crate) fn sync_main_shell_slash_templates(
    templates: Vec<SlashPromptTemplate>,
    cx: &mut gpui::App,
) {
    let Some(shell) = cx
        .try_global::<MainShellBridge>()
        .and_then(|b| b.shell.upgrade())
    else {
        return;
    };
    shell.update(cx, |this, cx| {
        this.store.set_slash_templates(templates);
        cx.notify();
    });
}

pub(crate) fn request_main_shell_memory_sample(cx: &mut gpui::App) {
    let Some(shell) = cx
        .try_global::<MainShellBridge>()
        .and_then(|b| b.shell.upgrade())
    else {
        return;
    };
    shell.update(cx, |this, cx| {
        this.refresh_memory_sample(cx);
    });
}

pub(crate) fn request_main_shell_reclaim_idle(harness: HarnessKind, cx: &mut gpui::App) {
    let Some(shell) = cx
        .try_global::<MainShellBridge>()
        .and_then(|b| b.shell.upgrade())
    else {
        return;
    };
    shell.update(cx, |this, cx| {
        this.reclaim_idle_process(harness, cx);
    });
}

/// Opens an archived thread in the main window for viewing/inspection and brings the main window
/// to front (`WO-007`). Safe to invoke from `SettingsWindow` via `cx.defer`.
pub(crate) fn open_archived_thread_in_main_window(thread_id: String, cx: &mut gpui::App) {
    let Some(bridge) = cx.try_global::<MainShellBridge>().cloned() else {
        crate::open_or_focus_main_window(cx);
        return;
    };
    let Some(shell) = bridge.shell.upgrade() else {
        crate::open_or_focus_main_window(cx);
        return;
    };
    let ok = bridge.main_window.update(cx, |_, window, cx| {
        shell.update(cx, |this, cx| {
            this.open_archived_thread(thread_id.clone(), window, cx);
        });
        window.activate_window();
        cx.activate(true);
    });
    if ok.is_err() {
        crate::open_or_focus_main_window(cx);
    }
}

/// Restores an archived thread in replay/demo mode when no `CoreHandle` is attached (`WO-007`).
pub(crate) fn unarchive_thread_in_main_window(
    thread_id: String,
    include_descendants: bool,
    cx: &mut gpui::App,
) {
    let Some(shell) = cx
        .try_global::<MainShellBridge>()
        .and_then(|b| b.shell.upgrade())
    else {
        return;
    };
    shell.update(cx, |this, cx| {
        this.unarchive_thread_local_from_settings(thread_id, include_descendants, cx);
    });
}

pub(crate) const MODEL_SYNC_IN_FLIGHT_TIMEOUT: Duration = Duration::from_secs(20);

/// Deduplicates per-harness `RefreshModels` requests and protects explicit user model/thinking/mode
/// picks in new-session draft mode against overwriting when async `ModelsLoaded`,
/// `ThinkingLevelsLoaded`, `InitialStateLoaded`, or `AgyModesLoaded` arrives (`WO-001` / `WO-012` / `WO-017`).
#[derive(Debug, Clone, Default)]
pub struct HarnessModelSyncState {
    in_flight: BTreeMap<HarnessKind, Instant>,
    synced: BTreeSet<HarnessKind>,
    user_picked_in_draft: BTreeMap<HarnessKind, String>,
    user_picked_thinking_in_draft: BTreeMap<HarnessKind, ThinkingLevel>,
    user_picked_mode_in_draft: BTreeMap<HarnessKind, String>,
}

impl HarnessModelSyncState {
    fn expire_stale(&mut self, now: Instant) {
        self.in_flight
            .retain(|_, started| now.saturating_duration_since(*started) < MODEL_SYNC_IN_FLIGHT_TIMEOUT);
    }

    /// Attempts to start an automatic model sync for `harness`.
    /// Returns `false` if a sync for `harness` is already in flight or already succeeded once.
    pub fn try_begin_auto_sync(&mut self, harness: HarnessKind, now: Instant) -> bool {
        self.expire_stale(now);
        if self.in_flight.contains_key(&harness) || self.synced.contains(&harness) {
            return false;
        }
        self.in_flight.insert(harness, now);
        true
    }

    /// Attempts to start a user-initiated manual force refresh for `harness`.
    /// Allows refreshing an already-synced harness while still preventing concurrent duplicates.
    pub fn try_begin_manual_sync(&mut self, harness: HarnessKind, now: Instant) -> bool {
        self.expire_stale(now);
        if self.in_flight.contains_key(&harness) {
            return false;
        }
        self.in_flight.insert(harness, now);
        true
    }

    pub fn on_models_loaded(&mut self, harness: HarnessKind) {
        self.in_flight.remove(&harness);
        self.synced.insert(harness);
    }

    pub fn on_refresh_models_error(&mut self, preferred_harness: Option<HarnessKind>) {
        if let Some(h) = preferred_harness {
            self.in_flight.remove(&h);
            return;
        }
        if let Some(oldest_harness) = self
            .in_flight
            .iter()
            .min_by_key(|(_, started)| **started)
            .map(|(h, _)| *h)
        {
            self.in_flight.remove(&oldest_harness);
        }
    }

    pub fn is_syncing(&self, harness: HarnessKind, now: Instant) -> bool {
        self.in_flight
            .get(&harness)
            .is_some_and(|started| now.saturating_duration_since(*started) < MODEL_SYNC_IN_FLIGHT_TIMEOUT)
    }

    #[cfg(test)]
    pub fn is_synced(&self, harness: HarnessKind) -> bool {
        self.synced.contains(&harness)
    }

    pub fn mark_user_picked_in_draft(&mut self, harness: HarnessKind, model_id: String) {
        let trimmed = model_id.trim();
        if !trimmed.is_empty() {
            self.user_picked_in_draft
                .insert(harness, trimmed.to_string());
        }
    }

    pub fn user_picked_in_draft(&self, harness: HarnessKind) -> Option<&str> {
        self.user_picked_in_draft.get(&harness).map(String::as_str)
    }

    pub fn mark_user_picked_thinking_in_draft(
        &mut self,
        harness: HarnessKind,
        level: ThinkingLevel,
    ) {
        self.user_picked_thinking_in_draft.insert(harness, level);
    }

    pub fn user_picked_thinking_in_draft(&self, harness: HarnessKind) -> Option<ThinkingLevel> {
        self.user_picked_thinking_in_draft.get(&harness).copied()
    }

    pub fn mark_user_picked_mode_in_draft(&mut self, harness: HarnessKind, mode_id: String) {
        let trimmed = mode_id.trim();
        if trimmed.is_empty() {
            return;
        }
        match harness {
            HarnessKind::Agy => {
                let normalized = AgyModeOption::normalize_mode_id(trimmed);
                if AgyModeOption::is_safe_initial_mode_id(&normalized) {
                    self.user_picked_mode_in_draft.insert(harness, normalized);
                }
            }
            HarnessKind::Codex => {
                if let Some(normalized) = normalize_codex_permission_mode(trimmed) {
                    self.user_picked_mode_in_draft.insert(harness, normalized);
                }
            }
            HarnessKind::Pi => {
                self.user_picked_mode_in_draft
                    .insert(harness, trimmed.to_string());
            }
        }
    }

    pub fn user_picked_mode_in_draft(&self, harness: HarnessKind) -> Option<&str> {
        self.user_picked_mode_in_draft
            .get(&harness)
            .map(String::as_str)
    }

    pub fn clear_user_picked_model_for_harness(&mut self, harness: HarnessKind) {
        self.user_picked_in_draft.remove(&harness);
    }

    pub fn clear_user_picked_thinking_for_harness(&mut self, harness: HarnessKind) {
        self.user_picked_thinking_in_draft.remove(&harness);
    }

    /// Clears in-draft model & thinking picks for `harness` while preserving an explicit in-draft
    /// permission/mode override across temporary harness switches within the same draft (`WO-017`).
    pub fn clear_user_picked_for_harness(&mut self, harness: HarnessKind) {
        self.user_picked_in_draft.remove(&harness);
        self.user_picked_thinking_in_draft.remove(&harness);
    }

    pub fn clear_all_user_picked_in_draft(&mut self) {
        self.user_picked_in_draft.clear();
        self.user_picked_thinking_in_draft.clear();
        self.user_picked_mode_in_draft.clear();
    }
}

/// Infers which harness a `RefreshModels` error belongs to from its error message so an error from
/// a previously queued harness never clears a different active harness's in-flight sync state.
pub fn infer_refresh_models_error_harness(message: &str) -> Option<HarnessKind> {
    let lower = message.to_ascii_lowercase();
    if lower.contains("agy") {
        return Some(HarnessKind::Agy);
    }
    if lower.contains("codex") {
        return Some(HarnessKind::Codex);
    }
    if lower
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|token| token == "pi")
    {
        return Some(HarnessKind::Pi);
    }
    None
}

/// Finds a matching model ID belonging to `harness` (exact match first, then ASCII case-insensitive,
/// plus bidirectional `provider/id` <-> bare `id` compatibility for Pi).
pub fn resolve_known_model_id_for_harness(
    store: &WorkbenchStore,
    harness: HarnessKind,
    desired_model_id: &str,
) -> Option<String> {
    find_model_option_for_harness(&store.available_models, harness, desired_model_id)
        .map(|m| m.id.clone())
}

/// Applies the configured new-session default model strategy to `store` when in new-session draft mode.
/// Returns `true` if `store.selected_model_id` changed.
pub fn apply_new_session_default_model_to_store(
    store: &mut WorkbenchStore,
    harness: HarnessKind,
    prefs: &crate::theme::UiPreferences,
) -> bool {
    if store.active_thread_id.is_some()
        || store.active_remote_thread.is_some()
        || store.selected_new_thread_harness != harness
    {
        return false;
    }
    let Some(desired) = prefs.desired_new_session_model(harness) else {
        return false;
    };
    let Some(matched_id) = resolve_known_model_id_for_harness(store, harness, desired) else {
        return false;
    };
    if store.selected_model_id == matched_id {
        return false;
    }
    store.select_model(&matched_id)
}

/// Reconciles the selected model after async `CoreEvent::ModelsLoaded` arrives in new-session draft mode.
/// Preserves any explicit model the user clicked while the sync was in flight; otherwise selects the
/// configured default model once it becomes available in the synced catalog.
pub fn reconcile_new_session_model_after_models_loaded(
    store: &mut WorkbenchStore,
    sync_state: &HarnessModelSyncState,
    harness: HarnessKind,
    prefs: &crate::theme::UiPreferences,
) -> bool {
    if store.active_thread_id.is_some()
        || store.active_remote_thread.is_some()
        || store.selected_new_thread_harness != harness
    {
        return false;
    }
    if let Some(picked) = sync_state.user_picked_in_draft(harness) {
        if let Some(matched_picked) = resolve_known_model_id_for_harness(store, harness, picked)
            && store.selected_model_id != matched_picked
        {
            return store.select_model(&matched_picked);
        }
        return false;
    }
    apply_new_session_default_model_to_store(store, harness, prefs)
}

/// Applies the configured per-harness default thinking level to `store` when in new-session draft
/// mode (`WO-012`). Falls back to `ThinkingLevel::default()` (`High`, clamped to supported levels)
/// when `harness` has no explicit default thinking level configured so switching away from another
/// harness never leaks its thinking level.
pub fn apply_new_session_default_thinking_to_store(
    store: &mut WorkbenchStore,
    harness: HarnessKind,
    prefs: &crate::theme::UiPreferences,
) -> bool {
    if store.active_thread_id.is_some()
        || store.active_remote_thread.is_some()
        || store.selected_new_thread_harness != harness
    {
        return false;
    }
    let allowed = store.available_thinking_levels_for(harness);
    let desired = prefs
        .desired_new_session_thinking(harness)
        .unwrap_or_default();
    let target = if allowed.contains(&desired) {
        desired
    } else if allowed.contains(&ThinkingLevel::High) {
        ThinkingLevel::High
    } else if let Some(&first) = allowed.first() {
        first
    } else {
        desired
    };
    if store.thinking_level == target {
        return false;
    }
    store.set_thinking_level(target);
    true
}

/// Resolves the safe initial permission/execution mode to record when starting a new session
/// on `harness` (`WO-017`). Always filters out `agy`'s unconfirmed `auto` mode.
pub fn resolve_draft_new_session_mode_for_record(
    store: &WorkbenchStore,
    harness: HarnessKind,
) -> Option<String> {
    match harness {
        HarnessKind::Agy => {
            let mode = store
                .agy_new_thread_mode_pref
                .as_deref()
                .map(AgyModeOption::normalize_mode_id)
                .filter(|m| AgyModeOption::is_safe_initial_mode_id(m))
                .unwrap_or_else(|| AGY_MODE_DEFAULT.to_string());
            Some(mode)
        }
        HarnessKind::Codex => store
            .codex_new_thread_permission_pref
            .as_deref()
            .and_then(normalize_codex_permission_mode),
        HarnessKind::Pi => None,
    }
}

/// Applies the remembered per-harness last new-session permission/execution mode to `store`
/// when in new-session draft mode (`WO-017` / `WO-091`). Never mutates existing active threads
/// or remote threads, and never restores `auto` for `agy`.
pub fn apply_new_session_default_mode_to_store(
    store: &mut WorkbenchStore,
    harness: HarnessKind,
    prefs: &crate::theme::UiPreferences,
) -> bool {
    if store.active_thread_id.is_some()
        || store.active_remote_thread.is_some()
        || store.selected_new_thread_harness != harness
    {
        return false;
    }
    match harness {
        HarnessKind::Agy => {
            let target = prefs
                .desired_new_session_mode(HarnessKind::Agy)
                .unwrap_or(AGY_MODE_DEFAULT);
            let has_unsafe_pref = store
                .agy_new_thread_mode_pref
                .as_deref()
                .is_some_and(AgyModeOption::is_auto_mode_id);
            let current = store
                .agy_new_thread_mode_pref
                .as_deref()
                .filter(|m| AgyModeOption::is_safe_initial_mode_id(m))
                .unwrap_or(AGY_MODE_DEFAULT);
            if !has_unsafe_pref && current.eq_ignore_ascii_case(target) {
                return false;
            }
            store.set_agy_new_thread_mode_pref(target).is_ok()
        }
        HarnessKind::Codex => {
            let target = prefs
                .desired_new_session_mode(HarnessKind::Codex)
                .and_then(normalize_codex_permission_mode);
            let current = store
                .codex_new_thread_permission_pref
                .as_deref()
                .and_then(normalize_codex_permission_mode);
            let has_invalid_pref =
                store.codex_new_thread_permission_pref.is_some() && current.is_none();
            if !has_invalid_pref && current == target {
                return false;
            }
            store
                .set_codex_new_thread_permission_pref(target.as_deref())
                .is_ok()
        }
        HarnessKind::Pi => false,
    }
}

/// Applies per-harness default model, default thinking level, and remembered new-session
/// permission/execution mode to `store` when in new-session draft mode (`WO-012` / `WO-017`).
pub fn apply_new_session_defaults_to_store(
    store: &mut WorkbenchStore,
    harness: HarnessKind,
    prefs: &crate::theme::UiPreferences,
) -> bool {
    let model_changed = apply_new_session_default_model_to_store(store, harness, prefs);
    let thinking_changed = apply_new_session_default_thinking_to_store(store, harness, prefs);
    let mode_changed = apply_new_session_default_mode_to_store(store, harness, prefs);
    model_changed || thinking_changed || mode_changed
}

/// Reconciles the new-session permission/execution mode in draft state (`WO-017` / `WO-091`).
/// Preserves any explicit safe mode manually picked by the user in the current draft;
/// otherwise restores the harness's remembered last new-session mode from `prefs`.
pub fn reconcile_new_session_mode_in_draft(
    store: &mut WorkbenchStore,
    sync_state: &HarnessModelSyncState,
    harness: HarnessKind,
    prefs: &crate::theme::UiPreferences,
) -> bool {
    if store.active_thread_id.is_some()
        || store.active_remote_thread.is_some()
        || store.selected_new_thread_harness != harness
    {
        return false;
    }
    if let Some(picked) = sync_state.user_picked_mode_in_draft(harness) {
        return match harness {
            HarnessKind::Agy => {
                if !AgyModeOption::is_safe_initial_mode_id(picked) {
                    return false;
                }
                let has_unsafe_pref = store
                    .agy_new_thread_mode_pref
                    .as_deref()
                    .is_some_and(AgyModeOption::is_auto_mode_id);
                let current = store
                    .agy_new_thread_mode_pref
                    .as_deref()
                    .filter(|m| AgyModeOption::is_safe_initial_mode_id(m))
                    .unwrap_or(AGY_MODE_DEFAULT);
                if !has_unsafe_pref && current.eq_ignore_ascii_case(picked) {
                    false
                } else {
                    store.set_agy_new_thread_mode_pref(picked).is_ok()
                }
            }
            HarnessKind::Codex => {
                let Some(normalized) = normalize_codex_permission_mode(picked) else {
                    return false;
                };
                let current = store
                    .codex_new_thread_permission_pref
                    .as_deref()
                    .and_then(normalize_codex_permission_mode);
                let has_invalid_pref =
                    store.codex_new_thread_permission_pref.is_some() && current.is_none();
                if !has_invalid_pref && current.as_deref() == Some(normalized.as_str()) {
                    false
                } else {
                    store
                        .set_codex_new_thread_permission_pref(Some(&normalized))
                        .is_ok()
                }
            }
            HarnessKind::Pi => false,
        };
    }
    apply_new_session_default_mode_to_store(store, harness, prefs)
}

/// Reconciles the selected thinking level after async `CoreEvent::ThinkingLevelsLoaded` arrives
/// in new-session draft mode (`WO-012`). Preserves any explicit thinking level picked by the user
/// in the draft; otherwise applies the configured per-harness default if supported.
pub fn reconcile_new_session_thinking_after_levels_loaded(
    store: &mut WorkbenchStore,
    sync_state: &HarnessModelSyncState,
    harness: HarnessKind,
    prefs: &crate::theme::UiPreferences,
) -> bool {
    if store.active_thread_id.is_some()
        || store.active_remote_thread.is_some()
        || store.selected_new_thread_harness != harness
    {
        return false;
    }
    if let Some(picked) = sync_state.user_picked_thinking_in_draft(harness) {
        let allowed = store.available_thinking_levels_for(harness);
        if allowed.contains(&picked) && store.thinking_level != picked {
            store.set_thinking_level(picked);
            return true;
        }
        return false;
    }
    apply_new_session_default_thinking_to_store(store, harness, prefs)
}

/// Pure gate deciding whether periodic background memory telemetry polling should run (`V4-01`).
///
/// Disabled by default (`memory_telemetry_live_enabled = false`) until a dedicated runtime monitor
/// view is opened, preventing idle 5-second UI wakeups when no monitor panel is visible.
pub(crate) const fn should_poll_live_memory_telemetry(
    live_enabled: bool,
    is_one_shot_automation: bool,
) -> bool {
    live_enabled && !is_one_shot_automation
}

struct ActiveReplayBench {
    recording: bool,
    stats: ReplayBenchStats,
    last_render_at: Option<Instant>,
    pending_delta_enqueued_at: Option<Instant>,
    awaiting_paint_for_commit: Option<Instant>,
    peak_private_ws_bytes: Option<u64>,
}

impl ActiveReplayBench {
    fn new(target_tps: u32) -> Self {
        Self {
            recording: false,
            stats: ReplayBenchStats::new(target_tps),
            last_render_at: None,
            pending_delta_enqueued_at: None,
            awaiting_paint_for_commit: None,
            peak_private_ws_bytes: None,
        }
    }

    fn update_peak_memory(&mut self, sample: &ProcessMemorySample) {
        self.peak_private_ws_bytes = Some(
            self.peak_private_ws_bytes
                .map_or(sample.private_working_set_bytes, |prev| {
                    prev.max(sample.private_working_set_bytes)
                }),
        );
    }
}

pub fn question_input_key(interaction_id: &str, prompt_index: Option<usize>) -> String {
    match prompt_index {
        Some(pi) => format!("{interaction_id}::p{pi}"),
        None => interaction_id.to_string(),
    }
}

/// Sentinel prefix stored inside `collapsed_diff_files` to track per-file "show all diff lines"
/// expansion state without altering file-collapse keys (`WO-011`).
pub const DIFF_FULL_EXPAND_KEY_PREFIX: &str = "\0full-diff:";

/// Builds the state key tracking whether a large unified diff file is expanded past the default cap.
pub fn diff_full_expand_key(scope: &str, path: &str) -> String {
    format!("{DIFF_FULL_EXPAND_KEY_PREFIX}{scope}:{path}")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WorkspaceQuickMenuTarget {
    Header,
    EmptyState,
}

/// Resolves the UI resynchronization command for whichever view (remote or local) is currently
/// active when the GPUI event subscription experiences `SubscriberFrame::Lagged` (`WO-119B`).
pub(super) fn active_view_resync_command(store: &WorkbenchStore) -> Option<UiCommand> {
    if let Some(remote) = store.active_remote_thread.as_ref() {
        Some(UiCommand::OpenRemoteThread {
            host_id: remote.host_id.clone(),
            thread_id: remote.summary.thread_id.clone(),
            shared_workspace_id: (!remote.shared_workspace_id.trim().is_empty())
                .then(|| remote.shared_workspace_id.clone()),
            tail_limit: DEFAULT_TRANSCRIPT_PAGE_SIZE,
            stream_queue_capacity: None,
        })
    } else {
        store
            .active_thread_id
            .clone()
            .map(|thread_id| UiCommand::SelectThread {
                thread_id,
                tail_limit: DEFAULT_TRANSCRIPT_PAGE_SIZE,
            })
    }
}

pub struct WorkbenchShell {
    theme_mode: ThemeMode,
    backdrop_mode: ThemeMode,
    initial_panel_pending: bool,
    pending_panel: bool,
    tree_overlay: bool,
    inline_rename: bool,
    layout: LayoutState,
    store: WorkbenchStore,
    transcript: TranscriptController,
    remote_stream_batcher: transcript::RemoteStreamBatchState,
    remote_stream_flush_task: Option<Task<()>>,
    db_path: Option<PathBuf>,
    attachments_dir: PathBuf,
    runtime_monitor_open: bool,
    runtime_monitor_focus: gpui::FocusHandle,
    memory_history: MemoryHistoryRing,
    last_process_tree_telemetry: Option<ProcessTreeTelemetry>,
    last_memory_breakdown: Option<EngineMemoryBreakdown>,
    runtime_monitor_storage_summary: Option<String>,
    runtime_monitor_storage_task: Option<Task<()>>,
    runtime_monitor_poll_task: Option<Task<()>>,
    _topbar_memory_poll_task: Option<Task<()>>,
    thread_thumb_cache: BTreeMap<String, Arc<gpui::Image>>,
    draft_thumb_cache: BTreeMap<String, Arc<gpui::Image>>,
    core_handle: Option<Arc<CoreHandle>>,
    lifecycle_mode_explicit: bool,
    event_seq_guard: EventSeqGuard,
    _core_event_task: Option<Task<()>>,
    draft_save_task: Option<Task<()>>,
    pending_draft_flush: Option<DraftPayload>,
    search_debounce_task: Option<Task<()>>,
    sidebar_search_awaiting_result: bool,
    pending_history_anchor: Option<(String, Option<(String, f32)>)>,
    pending_newer_history_thread: Option<String>,
    prompt_rail_scroll: ScrollHandle,
    hovered_prompt_anchor_index: Option<usize>,
    pending_prompt_anchor_jump: Option<(String, String, i64)>,
    pending_library_asset_jump: Option<PendingLibraryAssetJump>,
    anchor_jump_highlight: Option<(String, String)>,
    anchor_jump_highlight_task: Option<Task<()>>,
    last_core_error: Option<String>,
    contextual_error: Option<crate::theme::ContextualError>,
    initial_state_loaded: bool,
    pending_session_tab_reconcile_after_hydrate: bool,
    reclaim_reports_seen: u64,
    memory_reports_seen: u64,
    search_input: Entity<InputState>,
    pub(crate) library_search_input: Entity<InputState>,
    pub(crate) bili_endpoint_input: Entity<InputState>,
    pub(crate) bili_panel: crate::right_panel::context_offload::ContextOffloadPanelState,
    sidebar_filter_open: bool,
    sidebar_scroll_before_filter: Option<gpui::Point<gpui::Pixels>>,
    palette_input: Entity<InputState>,
    palette: palette::CommandPaletteState,
    palette_search_task: Option<Task<()>>,
    import_sessions_input: Entity<InputState>,
    pub(crate) import_sessions: import_sessions::ImportSessionsModalState,
    sidebar_scroll: ScrollHandle,
    focus_rings: crate::theme::FocusRingRegistry,
    toast: crate::theme::ToastController,
    toast_timer_task: Option<Task<()>>,
    toast_undo_tab_pending: bool,
    seen_codex_config_warnings: BTreeSet<String>,
    codex_rate_limits: Option<CodexRateLimitsSnapshot>,
    peer_grants: Vec<workbench_core::peer::PeerPermissionGrant>,
    quota_snap_played: bool,
    quota_snap_started_at: Option<Instant>,
    quota_backcalc_cache: BTreeMap<String, crate::composer::usage_bar::QuotaWindowUsageSample>,
    quota_backcalc_signature: Option<String>,
    quota_backcalc_task: Option<Task<()>>,
    forking_in_progress: bool,
    session_tab_menu: Option<session_tabs::SessionTabMenuState>,
    all_tabs_search_input: Entity<InputState>,
    tabs_scroll: ScrollHandle,
    closed_tabs_stack: Vec<(String, usize)>,
    closed_this_run: BTreeSet<String>,
    draft_tab_open: bool,
    inline_check: crate::theme::InlineCheckState,
    inline_check_task: Option<Task<()>>,
    pending_slash_template_delete_confirm: Option<String>,
    workspace_path_input: Entity<InputState>,
    pairing_code_input: Entity<InputState>,
    relay_url_input: Entity<InputState>,
    composer_textarea: Entity<TextareaState>,
    annotation_input: Entity<InputState>,
    annotation_popover: Option<PendingAnnotationPopover>,
    next_annotation_seq: u64,
    /// Per-thread in-memory `/btw` sidebar explain collection queue (`WO-120A` / `WO-120B`).
    /// Strictly zero network requests while collecting; `WO-120B` executes isolated side sessions.
    btw_queues: BTreeMap<String, Vec<BtwQueueItem>>,
    /// Per-thread isolated `/btw` sidebar explain session state (`WO-120B`).
    btw_sessions: BTreeMap<String, crate::right_panel::BtwSessionState>,
    next_btw_seq: u64,
    next_btw_request_seq: u64,
    /// Per-thread collapsed state for the redesigned composer Annotation Shelf (`WO-120A`).
    annotation_shelf_collapsed: BTreeSet<String>,
    /// Expanded state keys (`{item_id}:{idx}`) for collapsible quoted excerpts in sent user bubbles.
    expanded_sent_annotation_quotes: BTreeSet<String>,
    composer_menu: Option<ComposerPopupMenu>,
    pending_agy_mode_switch: Option<(String, String)>,
    slash_menu_manual_open: bool,
    slash_menu_dismissed_text: Option<String>,
    slash_menu_selected_index: usize,
    slash_selected_key: Option<String>,
    slash_menu_scroll: ScrollHandle,
    slash_menu_scroll_to_selected: bool,
    slash_folded_expanded: bool,
    slash_skills_scanned_key: Option<Option<String>>,
    slash_scan_gen: u64,
    slash_discovered_skills: Vec<workbench_core::model::SlashSkillEntry>,
    slash_skills_scan_in_flight: bool,
    slash_skills_scan_task: Option<Task<()>>,
    slash_agy_cache_loaded_ws: Option<String>,
    confirmed_slash_commands: BTreeMap<Option<String>, crate::composer::slash::ConfirmedSlashCommand>,
    slash_template_modal_open: bool,
    slash_template_editing_original_name: Option<String>,
    slash_template_name_input: Entity<InputState>,
    slash_template_desc_input: Entity<InputState>,
    slash_template_model_input: Entity<InputState>,
    slash_template_body_textarea: Entity<TextareaState>,
    slash_template_harness: Option<HarnessKind>,
    slash_template_thinking: Option<ThinkingLevel>,
    slash_template_feedback: Option<(bool, String)>,
    mention_menu_manual_open: bool,
    mention_menu_dismissed_text: Option<String>,
    mention_menu_selected_index: usize,
    mention_selected_key: Option<String>,
    mention_menu_scroll: ScrollHandle,
    mention_menu_scroll_to_selected: bool,
    mention_scanned_workspace_root: Option<String>,
    mention_scan_gen: u64,
    mention_scanned_files: Vec<String>,
    mention_files_truncated: bool,
    mention_file_scan_in_flight: bool,
    mention_file_scan_task: Option<Task<()>>,
    mention_pinned_loaded_key: Option<(String, Option<String>)>,
    stop_pending_for: Option<String>,
    stop_pending_timeout_task: Option<Task<()>>,
    last_composer_max_rows: usize,
    collapsed_parent_threads: BTreeSet<String>,
    collapsed_workspaces: BTreeSet<String>,
    /// Local workspace IDs expanded to display all root sessions (`WO-112`).
    expanded_workspace_threads: HashSet<String>,
    /// Local workspace IDs currently loading their full thread list from SQLite (`WO-112`).
    loading_workspace_threads: HashSet<String>,
    /// Authoritative per-workspace active total & root counts queried from SQLite (`WO-112`).
    workspace_thread_counts: BTreeMap<String, WorkspaceThreadCounts>,
    workspace_counts_refresh_task: Option<Task<()>>,
    workspace_threads_load_tasks: BTreeMap<String, Task<()>>,
    peer_host_groups: PeerHostGroupState,
    sidebar_host_filter: SidebarHostFilter,
    remote_sync: RemoteHostSyncTracker,
    window_is_active: bool,
    manual_unread_hold: Option<String>,
    last_turn_outcomes: BTreeMap<String, crate::theme::TurnOutcome>,
    pending_remote_focus_interaction: Option<(String, String, String)>,
    _remote_sync_poll_task: Option<Task<()>>,
    submit_guard: SubmitGuardState,
    submit_guard_timeout_task: Option<Task<()>>,
    queued_messages: ThreadMessageQueueState,
    last_composer_placeholder: &'static str,
    peer_manager_open: bool,
    peer_modal_selection_scope: TextSelectionScopeId,
    issued_pairing_code: Option<IssuedPairingCode>,
    peer_modal_feedback: Option<PeerModalFeedback>,
    peer_countdown_task: Option<Task<()>>,
    thread_context_menu: Option<ThreadContextMenuState>,
    workspace_context_menu: Option<WorkspaceContextMenuState>,
    rename_thread_input: Entity<InputState>,
    rename_thread_modal: Option<RenameThreadModalState>,
    pending_archive_confirm: Option<(String, String)>,
    archive_thread_confirm: Option<ArchiveThreadConfirmState>,
    new_thread_menu_open: bool,
    add_workspace_menu_open: bool,
    workspace_quick_menu: Option<WorkspaceQuickMenuTarget>,
    header_more_menu_open: bool,
    needs_you_expanded: bool,
    inline_workspace_path_open: bool,
    app_recent_harness: Option<HarnessKind>,
    project_recent_harnesses: BTreeMap<String, HarnessKind>,
    model_sync: HarnessModelSyncState,
    empty_drafts: WorkspaceEmptyDraftCache,
    pending_composer_draft_sync: bool,
    drag_tracker: ThreadDragThresholdTracker,
    question_inputs: BTreeMap<String, Entity<InputState>>,
    question_textareas: BTreeMap<String, Entity<TextareaState>>,
    editing_user_message: Option<(String, String)>,
    editing_user_message_submitting: bool,
    user_message_edit_textarea: Entity<TextareaState>,
    collapsed_diff_files: BTreeSet<String>,
    expanded_agy_plan_threads: BTreeSet<String>,
    watchdog_alerts: Vec<WatchdogAlertEntry>,
    ignored_watchdog_alerts: HashSet<(String, std::mem::Discriminant<WatchdogEntryPhase>)>,
    watchdog_expanded_alert_ids: HashSet<String>,
    watchdog_recovered_notice: Option<crate::thread::watchdog::WatchdogRecoveredNotice>,
    watchdog_recovered_clear_task: Option<Task<()>>,
    expanded_watch_notice_raw_ids: HashSet<String>,
    collapsed_watch_notice_ids: HashSet<String>,
    expanded_user_messages: HashSet<String>,
    agy_background_card_expanded: bool,
    right_panel_tab: RightPanelViewTab,
    inspector_page: InspectorPage,
    inspector_return_page: Option<(InspectorPage, Option<String>)>,
    inspector_permanent_pref: InspectorPage,
    overlay_restore_focus: Option<gpui::WeakFocusHandle>,
    right_files: RightPanelFilesState,
    table_lightbox: Entity<TableLightbox>,
    last_right_panel_visible: bool,
    last_viewport_width: f32,
    resizing_right: bool,
    resize_grab_offset: f32,
    resize_start_width: f32,
    resizing_sidebar: bool,
    sidebar_resize_grab_offset: f32,
    sidebar_resize_start_desired: Option<f32>,
    resizing_main_content: Option<MainContentResizeSide>,
    main_content_resize_start_x: f32,
    main_content_resize_start_width: f32,
    main_content_resize_start_desired: Option<f32>,
    cold_start_ignition: ColdStartIgnitionState,
    button_sweep: BottomEdgeSweepState,
    turn_start_sweep: TurnStartSweepState,
    composer_menu_gen: u64,
    slash_menu_was_open: bool,
    slash_menu_gen: u64,
    mention_menu_was_open: bool,
    mention_menu_gen: u64,
    workspace_quick_menu_gen: u64,
    header_more_menu_gen: u64,
    palette_open_gen: u64,
    folder_picker_task: Option<Task<()>>,
    replay_stream_task: Option<Task<()>>,
    #[allow(dead_code)]
    is_one_shot_automation: bool,
    #[allow(dead_code)]
    memory_telemetry_live_enabled: bool,
    _memory_poll_task: Option<Task<()>>,
    bench_state: Option<ActiveReplayBench>,
    _subscriptions: Vec<Subscription>,
}

impl WorkbenchShell {
    pub fn new(
        config: &LaunchConfig,
        automation: &AutomationConfig,
        shared_core_handle: Option<Arc<CoreHandle>>,
        initial_active_thread_id: Option<String>,
        initial_background_host_mode: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        install_idle_cursor_blink_policy(cx);

        let mut layout = LayoutState::new(config.chrome_mode);
        layout.sidebar_user_open = !config.sidebar_collapsed;
        layout.right_panel_user_open = config
            .right_panel_override
            .or_else(|| automation.scenario.default_right_panel_override());
        let initial_panel_pending = layout.right_panel_user_open.is_none();
        layout.right_panel_user_open.get_or_insert(false);
        layout.right_panel_desired_width = view::DRAWER_WIDTH;
        layout.right_panel_tab = config.initial_tab;
        if cx.has_global::<crate::theme::UiPreferencesState>() {
            let prefs = crate::theme::current_ui_preferences(cx);
            layout.set_main_content_width(prefs.main_content_width_dip());
            layout.set_sidebar_width(prefs.sidebar_width_dip());
        }

        let resolved_db_path = automation.resolved_db_path();
        let attachments_dir = resolved_db_path
            .as_deref()
            .map(attachments_dir_for_db_path)
            .unwrap_or_else(|| {
                std::env::temp_dir().join(format!(
                    "gpui-workbench-demo-attachments-{}",
                    std::process::id()
                ))
            });
        let (
            initial_harness_defaults,
            initial_pinned_local_ids,
            initial_pinned_remote_keys,
            initial_session_tab_local_ids,
            initial_hydrate_local_ids,
            initial_bili_config,
        ) = if cx.has_global::<crate::theme::UiPreferencesState>() {
            let prefs = crate::theme::current_ui_preferences(cx);
            (
                prefs.to_core_harness_defaults(),
                prefs.pinned_local_thread_ids(),
                prefs.pinned_remote_thread_keys(),
                prefs.session_tab_local_thread_ids(),
                prefs.startup_hydrate_local_thread_ids(),
                prefs.bili_config,
            )
        } else {
            (
                BTreeMap::new(),
                Vec::new(),
                BTreeSet::new(),
                Vec::new(),
                Vec::new(),
                workbench_core::model::BiliConfig::default(),
            )
        };
        let mut pending_session_tab_reconcile_after_hydrate = false;
        let (mut store, core_handle) = if let Some(handle) = shared_core_handle {
            let mut st = WorkbenchStore::empty_for_persistence();
            st.set_background_host_mode(initial_background_host_mode);
            st.set_pinned_sidebar_thread_ids(initial_pinned_local_ids.iter().cloned().collect());
            st.set_pinned_remote_thread_keys(initial_pinned_remote_keys);
            st.set_session_tab_local_thread_ids(
                initial_session_tab_local_ids.iter().cloned().collect(),
            );
            st.apply_bili_config(initial_bili_config.clone());
            if !initial_harness_defaults.is_empty() {
                let _ = handle.try_send(UiCommand::SyncAllHarnessDefaults {
                    defaults: initial_harness_defaults,
                });
            }
            let _ = handle.try_send(UiCommand::SetBiliConfig {
                config: initial_bili_config.clone(),
            });
            if initial_bili_config.enabled
                && matches!(
                    initial_bili_config.mode,
                    workbench_core::model::BiliRunMode::Managed
                )
            {
                let _ = handle.try_send(UiCommand::StartBiliService);
            }
            let _ = handle.try_send(UiCommand::LoadInitialState {
                thread_page_size: DEFAULT_THREAD_SEARCH_PAGE_SIZE,
            });
            if !initial_hydrate_local_ids.is_empty() {
                pending_session_tab_reconcile_after_hydrate = handle
                    .try_send(UiCommand::HydratePinnedThreads {
                        thread_ids: initial_hydrate_local_ids,
                    })
                    .is_ok();
            }
            let _ = handle.try_send(UiCommand::ListArchivedThreads);
            if let Some(ref tid) = initial_active_thread_id {
                st.active_thread_id = Some(tid.clone());
                let _ = handle.try_send(UiCommand::SelectThread {
                    thread_id: tid.clone(),
                    tail_limit: DEFAULT_TRANSCRIPT_PAGE_SIZE,
                });
            }
            let _ = handle.try_send(UiCommand::SampleMemoryTelemetry);
            (st, Some(handle))
        } else {
            let mut st = automation.scenario.build_store();
            st.set_background_host_mode(initial_background_host_mode);
            st.set_pinned_sidebar_thread_ids(initial_pinned_local_ids.iter().cloned().collect());
            st.set_pinned_remote_thread_keys(initial_pinned_remote_keys);
            st.set_session_tab_local_thread_ids(
                initial_session_tab_local_ids.iter().cloned().collect(),
            );
            st.apply_bili_config(initial_bili_config);
            (st, None)
        };
        // Sample real Windows/Linux Private Working Set on startup (zero subprocesses).
        let mut memory_history = MemoryHistoryRing::new();
        if let Ok(sample) = sample_current_process_memory() {
            let kib = sample.private_working_set_kib();
            store.memory_readings.update_app_private_ws_kib(kib);
            memory_history.push(kib);
        }
        if cx.has_global::<crate::theme::UiPreferencesState>() {
            let prefs = crate::theme::current_ui_preferences(cx);
            store.set_new_thread_harness(prefs.default_harness);
            apply_new_session_defaults_to_store(&mut store, prefs.default_harness, &prefs);
        }
        let weak_shell = cx.weak_entity();
        cx.set_global(MainShellBridge {
            shell: weak_shell,
            main_window: window.window_handle(),
            monitor_live_gate: Arc::new(AtomicBool::new(false)),
        });

        let initial_thread_id = store.active_thread_id.clone();
        let initial_count = store.active_thread().map_or(0, |t| {
            crate::thread::build_transcript_display_projection(&t.transcript)
                .rows
                .len()
        });
        let mut transcript =
            TranscriptController::new(initial_thread_id, initial_count, cx.weak_entity(), cx);
        if let Some(thread) = store.active_thread() {
            transcript.sync_with_thread(thread);
        }
        if let (Some(thread), Some(target_id)) = (
            store.active_thread(),
            store.focused_interaction_id.as_deref(),
        ) {
            transcript.focus_interaction_in_active_thread(thread, target_id);
        }

        let search_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("搜索标题与聊天正文…")
                .clean_on_escape()
        });
        let library_search_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("搜索本会话文件…")
                .clean_on_escape()
        });
        let initial_bili_endpoint = match &store.bili_config().mode {
            workbench_core::model::BiliRunMode::External { endpoint }
                if !endpoint.trim().is_empty() =>
            {
                endpoint.clone()
            }
            _ => workbench_core::model::DEFAULT_BILI_EXTERNAL_ENDPOINT.to_string(),
        };
        let bili_endpoint_input = cx.new(|cx| {
            let mut input = InputState::new(window, cx)
                .placeholder(workbench_core::model::DEFAULT_BILI_EXTERNAL_ENDPOINT);
            input.set_value(initial_bili_endpoint, window, cx);
            input
        });
        let palette_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("搜索会话标题与正文，或输入 > 执行应用命令…")
        });
        let import_sessions_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("按标题、工作区路径或会话 ID 过滤…")
        });
        let workspace_path_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(r"输入本地路径，如 D:\Projects\demo")
                .clean_on_escape()
        });
        let rename_thread_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("输入新的会话标题…")
        });
        let all_tabs_search_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("搜索已打开的标签…")
                .clean_on_escape()
        });
        let pairing_code_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("粘贴对端 wbpair1:... 配对码")
                .clean_on_escape()
        });
        let relay_url_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("wss://relay.example.com（出站 443，留空关闭）")
                .clean_on_escape()
        });
        let composer_textarea = cx.new(|cx| {
            TextareaState::new(window, cx)
                .placeholder(crate::composer::COMPOSER_PLACEHOLDER_DEFAULT)
                .auto_grow(2, 6)
                .submit_on_enter(true)
        });
        let annotation_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("输入针对所选原文的批注或追问…")
                .clean_on_escape()
        });
        let slash_template_name_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("如 review / fix-test")
                .clean_on_escape()
        });
        let slash_template_desc_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("模板一句话说明")
                .clean_on_escape()
        });
        let slash_template_model_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("留空不指定，如 gemini-4-neon / gpt-5.3-codex")
                .clean_on_escape()
        });
        let slash_template_body_textarea = cx.new(|cx| {
            TextareaState::new(window, cx)
                .placeholder("输入提示词正文（或粘贴含 --- 3 字段头的 Markdown）…")
                .auto_grow(4, 10)
                .submit_on_enter(false)
        });
        let user_message_edit_textarea = cx.new(|cx| {
            TextareaState::new(window, cx)
                .placeholder("编辑消息内容…")
                .auto_grow(2, 10)
                .submit_on_enter(false)
        });
        let right_panel_tab = RightPanelViewTab::from(config.initial_tab);
        let right_files = RightPanelFilesState::new(cx);
        let shell = cx.weak_entity();
        let table_lightbox = cx.new(|_| TableLightbox::new(shell));

        let mut subscriptions = vec![
            cx.subscribe(
                &right_files.tree_state,
                |this, _, event: &TreeEvent, cx| match event {
                    TreeEvent::Expanded(id) => {
                        this.on_file_tree_dir_expanded(id.to_string(), cx);
                    }
                    TreeEvent::Collapsed(id) => {
                        this.on_file_tree_dir_collapsed(id.to_string());
                    }
                },
            ),
            cx.observe_window_activation(window, |this, window, cx| {
                let active = window.is_window_active();
                this.window_is_active = active;
                if !active {
                    this.right_files.panel.presented_changes = None;
                }
                this.on_window_activation_changed(active, cx);
                if active {
                    cx.defer(|cx| {
                        let _ = crate::theme::sync_system_reduce_motion(cx);
                    });
                    cx.notify();
                }
            }),
            cx.subscribe_in(&search_input, window, |this, state, event: &InputEvent, _, cx| {
                if matches!(event, InputEvent::Change) {
                    let query = state.read(cx).value().to_string();
                    this.on_search_query_changed(query, cx);
                }
            }),
            cx.subscribe_in(
                &library_search_input,
                window,
                |this, state, event: &InputEvent, _, cx| {
                    if matches!(event, InputEvent::Change) {
                        let query = state.read(cx).value().to_string();
                        this.right_files.library.update(cx, |lib, cx| {
                            if lib.query != query {
                                lib.query = query;
                                lib.visible_start = 0;
                                cx.notify();
                            }
                        });
                        cx.notify();
                    }
                },
            ),
            cx.subscribe_in(&palette_input, window, |this, state, event: &InputEvent, _, cx| {
                if matches!(event, InputEvent::Change) && this.palette.open {
                    let query = state.read(cx).value().to_string();
                    this.on_palette_query_changed(query, cx);
                }
            }),
            cx.subscribe_in(
                &import_sessions_input,
                window,
                |this, state, event: &InputEvent, _, cx| {
                    if matches!(event, InputEvent::Change) && this.import_sessions.open {
                        this.import_sessions.query = state.read(cx).value().to_string();
                        cx.notify();
                    }
                },
            ),
            cx.subscribe_in(
                &workspace_path_input,
                window,
                |this, state, event: &InputEvent, window, cx| match event {
                    InputEvent::Change => cx.notify(),
                    InputEvent::PressEnter { .. } if !state.read(cx).is_composing() => {
                        this.submit_local_workspace(window, cx);
                    }
                    _ => {}
                },
            ),
            cx.subscribe_in(
                &rename_thread_input,
                window,
                |this, state, event: &InputEvent, window, cx| match event {
                    InputEvent::Change => cx.notify(),
                    InputEvent::PressEnter { .. }
                        if !state.read(cx).is_composing()
                            && this.rename_thread_modal.is_some() =>
                    {
                        if this.inline_rename {
                            this.finish_inline_rename(true, window, cx);
                        } else {
                            this.confirm_rename_thread(cx);
                        }
                    }
                    InputEvent::Blur if this.inline_rename => {
                        this.finish_inline_rename(!state.read(cx).is_composing(), window, cx);
                    }
                    _ => {}
                },
            ),
            cx.subscribe_in(
                &pairing_code_input,
                window,
                |this, state, event: &InputEvent, window, cx| match event {
                    InputEvent::Change => cx.notify(),
                    InputEvent::PressEnter { .. } if !state.read(cx).is_composing() => {
                        this.submit_pairing_code(window, cx);
                    }
                    _ => {}
                },
            ),
            cx.subscribe_in(
                &relay_url_input,
                window,
                |this, state, event: &InputEvent, window, cx| match event {
                    InputEvent::Change => cx.notify(),
                    InputEvent::PressEnter { .. } if !state.read(cx).is_composing() => {
                        this.save_peer_relay_url(window, cx);
                    }
                    _ => {}
                },
            ),
            cx.subscribe_in(
                &composer_textarea,
                window,
                |this, state, event: &InputEvent, window, cx| match event {
                    InputEvent::Change => {
                        let text = state.read(cx).value().to_string();
                        this.on_composer_draft_changed(text, cx);
                    }
                    InputEvent::PressEnter { secondary, shift } => {
                        let (is_composing, has_text) = {
                            let snapshot = state.read(cx);
                            (snapshot.is_composing(), !snapshot.value().trim().is_empty())
                        };
                        if is_composing
                            || this.is_lightbox_open(cx)
                            || this.import_sessions.open
                        {
                            return;
                        }
                        // F1/D3/D5: Self-clear an empty Tray menu first; never submit/queue the
                        // composer draft while any visible Composer picker popover is open.
                        this.close_empty_tray_menu_if_needed();
                        this.close_unsupported_usage_quota_popover_if_needed();
                        if this.composer_menu.is_some() {
                            return;
                        }
                        // D4: Autocomplete menus ALWAYS take precedence over both plain Enter and
                        // Ctrl/Cmd+Enter (`secondary`), including when there are 0 candidates, so
                        // an unfinished `@...` or `/...` trigger can never be submitted or queued.
                        if !*shift && this.is_mention_menu_open(cx) {
                            if !*secondary {
                                let overlay = this.compute_mention_overlay_state(cx);
                                if !overlay.projection.selectable_items().is_empty() {
                                    this.select_mention_menu_index(
                                        overlay.selected_index,
                                        window,
                                        cx,
                                    );
                                }
                            }
                            return;
                        }
                        if !*shift && this.is_slash_menu_open(cx) {
                            if !*secondary {
                                let overlay = this.compute_slash_overlay_state(cx);
                                if !overlay.projection.selectable_items().is_empty() {
                                    this.select_slash_menu_index(
                                        overlay.selected_index,
                                        window,
                                        cx,
                                    );
                                }
                            }
                            return;
                        }
                        if *secondary && !*shift {
                            this.submit_or_steer_all_queued(window, cx);
                            return;
                        }
                        let active_draft_key = this.store.active_composer_draft_key();
                        let has_annotations = !this
                            .store
                            .draft_annotations_for(active_draft_key.as_deref())
                            .is_empty();
                        let has_images = !this
                            .store
                            .draft_images_for(active_draft_key.as_deref())
                            .is_empty();
                        let has_files = !this
                            .store
                            .draft_files_for(active_draft_key.as_deref())
                            .is_empty();
                        let has_confirmed_slash = this.active_confirmed_slash_command().is_some();
                        let action = decide_composer_enter_action(
                            is_composing,
                            *shift,
                            has_text
                                || has_annotations
                                || has_images
                                || has_files
                                || has_confirmed_slash,
                        );
                        if action == ComposerEnterAction::Submit {
                            this.submit_composer(window, cx);
                        }
                    }
                    InputEvent::Focus | InputEvent::Blur => cx.notify(),
                },
            ),
            cx.subscribe_in(
                &user_message_edit_textarea,
                window,
                |this, state, event: &InputEvent, window, cx| match event {
                    InputEvent::Change => cx.notify(),
                    InputEvent::PressEnter { secondary, shift } => {
                        if *secondary && !*shift && !state.read(cx).is_composing() {
                            this.submit_edit_and_rerun_user_message(window, cx);
                        }
                    }
                    InputEvent::Focus | InputEvent::Blur => cx.notify(),
                },
            ),
            cx.subscribe_in(
                &annotation_input,
                window,
                |this, state, event: &InputEvent, window, cx| match event {
                    InputEvent::Change => cx.notify(),
                    InputEvent::PressEnter { .. } if !state.read(cx).is_composing() => {
                        this.confirm_annotation_popover(window, cx);
                    }
                    _ => {}
                },
            ),
        ];

        // Provision real InputState / TextareaState entities for any pending structured question cards.
        let mut question_inputs = BTreeMap::new();
        let mut question_textareas = BTreeMap::new();
        for thread in &store.threads {
            for item in &thread.transcript {
                if let TranscriptItem::Interaction { card, .. } = item
                    && card.is_pending()
                    && let InteractionPayload::Question(detail) = &card.payload
                {
                    if detail.has_structured_prompts() {
                        for (pi, prompt) in detail.prompts.iter().enumerate() {
                            if !prompt.allow_free_text {
                                continue;
                            }
                            let key = question_input_key(&card.id, Some(pi));
                            let placeholder = prompt
                                .free_text_placeholder
                                .clone()
                                .unwrap_or_else(|| "输入补充说明（可选）…".into());
                            let initial_text = prompt.draft_free_text.clone();
                            let thread_id = thread.id.clone();
                            let interaction_id = card.id.clone();
                            if prompt.multiline {
                                let textarea_entity = cx.new(|cx| {
                                    let mut state = TextareaState::new(window, cx)
                                        .placeholder(placeholder)
                                        .auto_grow(3, 8)
                                        .submit_on_enter(false);
                                    if !initial_text.is_empty() {
                                        state.set_value(initial_text, window, cx);
                                    }
                                    state
                                });
                                subscriptions.push(cx.subscribe_in(
                                    &textarea_entity,
                                    window,
                                    move |this, state, event: &InputEvent, _, cx| {
                                        if matches!(event, InputEvent::Change) {
                                            let text = state.read(cx).value().to_string();
                                            this.store.set_question_prompt_free_text(
                                                &thread_id,
                                                &interaction_id,
                                                pi,
                                                text,
                                            );
                                            cx.notify();
                                        }
                                    },
                                ));
                                question_textareas.insert(key, textarea_entity);
                            } else {
                                let input_entity = cx.new(|cx| {
                                    let mut state = InputState::new(window, cx)
                                        .placeholder(placeholder)
                                        .clean_on_escape();
                                    if !initial_text.is_empty() {
                                        state.set_value(initial_text, window, cx);
                                    }
                                    state
                                });
                                subscriptions.push(cx.subscribe_in(
                                    &input_entity,
                                    window,
                                    move |this, state, event: &InputEvent, _, cx| match event {
                                        InputEvent::Change => {
                                            let text = state.read(cx).value().to_string();
                                            this.store.set_question_prompt_free_text(
                                                &thread_id,
                                                &interaction_id,
                                                pi,
                                                text,
                                            );
                                            cx.notify();
                                        }
                                        InputEvent::PressEnter { .. }
                                            if !state.read(cx).is_composing() =>
                                        {
                                            this.submit_question(
                                                thread_id.clone(),
                                                interaction_id.clone(),
                                                cx,
                                            );
                                        }
                                        _ => {}
                                    },
                                ));
                                question_inputs.insert(key, input_entity);
                            }
                        }
                    } else if detail.allow_free_text {
                        let placeholder = detail
                            .free_text_placeholder
                            .clone()
                            .unwrap_or_else(|| "输入补充说明（可选）…".into());
                        let initial_text = detail.draft_free_text.clone();
                        let thread_id = thread.id.clone();
                        let interaction_id = card.id.clone();
                        if detail.multiline {
                            let textarea_entity = cx.new(|cx| {
                                let mut state = TextareaState::new(window, cx)
                                    .placeholder(placeholder)
                                    .auto_grow(3, 8)
                                    .submit_on_enter(false);
                                if !initial_text.is_empty() {
                                    state.set_value(initial_text, window, cx);
                                }
                                state
                            });
                            subscriptions.push(cx.subscribe_in(
                                &textarea_entity,
                                window,
                                move |this, state, event: &InputEvent, _, cx| {
                                    if matches!(event, InputEvent::Change) {
                                        let text = state.read(cx).value().to_string();
                                        this.store.set_question_free_text(
                                            &thread_id,
                                            &interaction_id,
                                            text,
                                        );
                                        cx.notify();
                                    }
                                },
                            ));
                            question_textareas.insert(card.id.clone(), textarea_entity);
                        } else {
                            let input_entity = cx.new(|cx| {
                                let mut state = InputState::new(window, cx)
                                    .placeholder(placeholder)
                                    .clean_on_escape();
                                if !initial_text.is_empty() {
                                    state.set_value(initial_text, window, cx);
                                }
                                state
                            });
                            subscriptions.push(cx.subscribe_in(
                                &input_entity,
                                window,
                                move |this, state, event: &InputEvent, _, cx| match event {
                                    InputEvent::Change => {
                                        let text = state.read(cx).value().to_string();
                                        this.store.set_question_free_text(
                                            &thread_id,
                                            &interaction_id,
                                            text,
                                        );
                                        cx.notify();
                                    }
                                    InputEvent::PressEnter { .. }
                                        if !state.read(cx).is_composing() =>
                                    {
                                        this.submit_question(
                                            thread_id.clone(),
                                            interaction_id.clone(),
                                            cx,
                                        );
                                    }
                                    _ => {}
                                },
                            ));
                            question_inputs.insert(card.id.clone(), input_entity);
                        }
                    }
                }
            }
        }

        let is_one_shot_automation = automation.sample_memory_out.is_some()
            || automation.replay_bench_out.is_some()
            || automation.stress_m1_out.is_some();

        // V4-01: Live background memory polling stays disabled by default (`false`) until the
        // stage-3 runtime monitor view opts in; startup & manual refresh remain intact.
        let memory_telemetry_live_enabled = false;
        let memory_poll_task = None;

        // WO-048 AC-2: Low-frequency (5s) topbar private-memory sampler paused when window is
        // unfocused or monitor modal is active (which uses its own 2s loop), notifying UI only
        // when the displayed 0.1 MB value actually changes.
        let topbar_memory_poll_task = if is_one_shot_automation {
            None
        } else {
            Some(cx.spawn(async move |weak, cx| {
                loop {
                    cx.background_executor()
                        .timer(TOPBAR_MEMORY_POLL_INTERVAL)
                        .await;
                    let sample = cx
                        .background_executor()
                        .spawn(async move { sample_current_process_memory().ok() })
                        .await;
                    let alive = weak.update(cx, |this, cx| {
                        if !this.window_is_active || this.runtime_monitor_open {
                            return;
                        }
                        if let Some(sample) = sample {
                            this.apply_local_memory_sample(
                                sample.private_working_set_kib(),
                                false,
                                cx,
                            );
                        }
                    });
                    if alive.is_err() {
                        return;
                    }
                }
            }))
        };
        let runtime_monitor_focus = cx.focus_handle();

        let remote_sync_poll_task = if core_handle.is_none() || is_one_shot_automation {
            None
        } else {
            Some(cx.spawn(async move |weak, cx| {
                loop {
                    cx.background_executor()
                        .timer(REMOTE_SYNC_POLL_INTERVAL)
                        .await;
                    let alive = weak.update(cx, |this, _| {
                        this.poll_expanded_remote_hosts_if_active();
                    });
                    if alive.is_err() {
                        return;
                    }
                }
            }))
        };
        let initial_window_active = window.is_window_active();

        // Event-driven async bridge consuming an explicit CoreRuntime subscription with zero
        // idle polling and automatic snapshot resynchronization upon `Lagged` backpressure.
        let core_event_task = core_handle.as_ref().map(|handle| {
            let rx = handle.subscribe_events(DEFAULT_EVENT_CHANNEL_CAPACITY);
            cx.spawn_in(window, async move |weak, cx| {
                while let Some(first) = rx.recv_async().await {
                    let mut frames = Vec::with_capacity(8);
                    frames.push(first);
                    frames.extend(rx.drain_ready());

                    let mut batch = Vec::with_capacity(frames.len());
                    let mut needs_resync = false;
                    for frame in frames {
                        match frame {
                            SubscriberFrame::Event(ev) => batch.push(ev),
                            SubscriberFrame::Lagged { .. } => {
                                needs_resync = true;
                            }
                        }
                    }
                    if needs_resync {
                        rx.ack_resync();
                    }

                    let alive = weak.update_in(cx, |this, window, cx| {
                        let (refresh_ws_counts, rehydrate_expanded_ws) =
                            classify_sidebar_workspace_count_events(&batch);
                        if !batch.is_empty() {
                            this.apply_sequenced_event_batch(batch, window, cx);
                        }
                        if refresh_ws_counts {
                            this.refresh_workspace_thread_counts(cx);
                        }
                        if rehydrate_expanded_ws {
                            this.rehydrate_expanded_workspaces_if_needed(cx);
                        }
                        if needs_resync {
                            this.clear_remote_stream_batch();
                            this.sync_pinned_threads_to_store(cx);
                            if let Some(ref handle) = this.core_handle {
                                let _ = handle.try_send(UiCommand::LoadInitialState {
                                    thread_page_size: DEFAULT_THREAD_SEARCH_PAGE_SIZE,
                                });
                                let hydrate_ids = crate::theme::current_ui_preferences(cx)
                                    .startup_hydrate_local_thread_ids();
                                if !hydrate_ids.is_empty() {
                                    this.pending_session_tab_reconcile_after_hydrate = handle
                                        .try_send(UiCommand::HydratePinnedThreads {
                                            thread_ids: hydrate_ids,
                                        })
                                        .is_ok();
                                }
                                // R-018 / WO-119B: resynchronize whichever view is active (remote or local).
                                if let Some(resync_cmd) = active_view_resync_command(&this.store) {
                                    let _ = handle.try_send(resync_cmd);
                                }
                            }
                        }
                    });
                    if alive.is_err() {
                        return;
                    }
                }
            })
        });

        layout.set_empty_state(store.active_display_thread().is_none());
        if crate::theme::current_ui_preferences(cx).session_nav_mode
            == crate::theme::SessionNavMode::Tabs
        {
            layout.sidebar_user_open = false;
        }
        let vw = f32::from(window.viewport_size().width);
        let vh = f32::from(window.viewport_size().height);
        let last_right_panel_visible = layout.metrics(vw, vh).right_panel_visible;
        let initial_empty_draft_owner = (!store.active_workspace_id.is_empty())
            .then(|| store.active_workspace_id.clone());
        let first_cold_start = !cx.has_global::<ColdStartIgnitionClaimed>();
        if first_cold_start {
            cx.set_global(ColdStartIgnitionClaimed);
        }
        let should_ignite = first_cold_start
            && initial_active_thread_id.is_none()
            && store.active_display_thread().is_none();
        let cold_start_ignition =
            ColdStartIgnitionState::new(should_ignite, cx.reduce_motion(), Instant::now());
        let mut shell = Self {
            theme_mode: config.theme,
            backdrop_mode: config.theme,
            initial_panel_pending,
            pending_panel: false,
            tree_overlay: false,
            inline_rename: false,
            layout,
            store,
            transcript,
            remote_stream_batcher: transcript::RemoteStreamBatchState::default(),
            remote_stream_flush_task: None,
            db_path: resolved_db_path.clone(),
            attachments_dir,
            runtime_monitor_open: false,
            runtime_monitor_focus,
            memory_history,
            last_process_tree_telemetry: None,
            last_memory_breakdown: None,
            runtime_monitor_storage_summary: None,
            runtime_monitor_storage_task: None,
            runtime_monitor_poll_task: None,
            _topbar_memory_poll_task: topbar_memory_poll_task,
            thread_thumb_cache: BTreeMap::new(),
            draft_thumb_cache: BTreeMap::new(),
            core_handle,
            lifecycle_mode_explicit: config.lifecycle_mode_explicit,
            event_seq_guard: EventSeqGuard::new(),
            _core_event_task: core_event_task,
            draft_save_task: None,
            pending_draft_flush: None,
            search_debounce_task: None,
            sidebar_search_awaiting_result: false,
            pending_history_anchor: None,
            pending_newer_history_thread: None,
            prompt_rail_scroll: ScrollHandle::new(),
            hovered_prompt_anchor_index: None,
            pending_prompt_anchor_jump: None,
            pending_library_asset_jump: None,
            anchor_jump_highlight: None,
            anchor_jump_highlight_task: None,
            last_core_error: None,
            contextual_error: None,
            initial_state_loaded: false,
            pending_session_tab_reconcile_after_hydrate,
            reclaim_reports_seen: 0,
            memory_reports_seen: 0,
            search_input,
            library_search_input,
            bili_endpoint_input,
            bili_panel: crate::right_panel::context_offload::ContextOffloadPanelState::default(),
            sidebar_filter_open: false,
            sidebar_scroll_before_filter: None,
            palette_input,
            palette: palette::CommandPaletteState::default(),
            palette_search_task: None,
            import_sessions_input,
            import_sessions: import_sessions::ImportSessionsModalState::default(),
            sidebar_scroll: ScrollHandle::new(),
            focus_rings: crate::theme::FocusRingRegistry::default(),
            toast: crate::theme::ToastController::default(),
            toast_timer_task: None,
            toast_undo_tab_pending: false,
            seen_codex_config_warnings: BTreeSet::new(),
            codex_rate_limits: None,
            peer_grants: Vec::new(),
            quota_snap_played: false,
            quota_snap_started_at: None,
            quota_backcalc_cache: BTreeMap::new(),
            quota_backcalc_signature: None,
            quota_backcalc_task: None,
            forking_in_progress: false,
            session_tab_menu: None,
            all_tabs_search_input,
            tabs_scroll: ScrollHandle::new(),
            closed_tabs_stack: Vec::new(),
            closed_this_run: BTreeSet::new(),
            draft_tab_open: false,
            inline_check: crate::theme::InlineCheckState::default(),
            inline_check_task: None,
            pending_slash_template_delete_confirm: None,
            workspace_path_input,
            pairing_code_input,
            relay_url_input,
            composer_textarea,
            annotation_input,
            annotation_popover: None,
            next_annotation_seq: 1,
            btw_queues: BTreeMap::new(),
            btw_sessions: BTreeMap::new(),
            next_btw_seq: 1,
            next_btw_request_seq: 1,
            annotation_shelf_collapsed: BTreeSet::new(),
            expanded_sent_annotation_quotes: BTreeSet::new(),
            composer_menu: None,
            pending_agy_mode_switch: None,
            slash_menu_manual_open: false,
            slash_menu_dismissed_text: None,
            slash_menu_selected_index: 0,
            slash_selected_key: None,
            slash_menu_scroll: ScrollHandle::new(),
            slash_menu_scroll_to_selected: false,
            slash_folded_expanded: false,
            slash_skills_scanned_key: None,
            slash_scan_gen: 0,
            slash_discovered_skills: Vec::new(),
            slash_skills_scan_in_flight: false,
            slash_skills_scan_task: None,
            slash_agy_cache_loaded_ws: None,
            confirmed_slash_commands: BTreeMap::new(),
            slash_template_modal_open: false,
            slash_template_editing_original_name: None,
            slash_template_name_input,
            slash_template_desc_input,
            slash_template_model_input,
            slash_template_body_textarea,
            slash_template_harness: None,
            slash_template_thinking: None,
            slash_template_feedback: None,
            mention_menu_manual_open: false,
            mention_menu_dismissed_text: None,
            mention_menu_selected_index: 0,
            mention_selected_key: None,
            mention_menu_scroll: ScrollHandle::new(),
            mention_menu_scroll_to_selected: false,
            mention_scanned_workspace_root: None,
            mention_scan_gen: 0,
            mention_scanned_files: Vec::new(),
            mention_files_truncated: false,
            mention_file_scan_in_flight: false,
            mention_file_scan_task: None,
            mention_pinned_loaded_key: None,
            stop_pending_for: None,
            stop_pending_timeout_task: None,
            last_composer_max_rows: 0,
            collapsed_parent_threads: BTreeSet::new(),
            collapsed_workspaces: BTreeSet::new(),
            expanded_workspace_threads: HashSet::new(),
            loading_workspace_threads: HashSet::new(),
            workspace_thread_counts: BTreeMap::new(),
            workspace_counts_refresh_task: None,
            workspace_threads_load_tasks: BTreeMap::new(),
            peer_host_groups: PeerHostGroupState::new(),
            sidebar_host_filter: SidebarHostFilter::Local,
            remote_sync: RemoteHostSyncTracker::new(initial_window_active),
            window_is_active: initial_window_active,
            manual_unread_hold: None,
            last_turn_outcomes: BTreeMap::new(),
            pending_remote_focus_interaction: None,
            _remote_sync_poll_task: remote_sync_poll_task,
            submit_guard: SubmitGuardState::default(),
            submit_guard_timeout_task: None,
            queued_messages: ThreadMessageQueueState::default(),
            last_composer_placeholder: crate::composer::COMPOSER_PLACEHOLDER_DEFAULT,
            peer_manager_open: false,
            peer_modal_selection_scope: TextSelectionScopeId::new(),
            issued_pairing_code: None,
            peer_modal_feedback: None,
            peer_countdown_task: None,
            thread_context_menu: None,
            workspace_context_menu: None,
            rename_thread_input,
            rename_thread_modal: None,
            pending_archive_confirm: None,
            archive_thread_confirm: None,
            new_thread_menu_open: false,
            add_workspace_menu_open: false,
            workspace_quick_menu: None,
            header_more_menu_open: false,
            needs_you_expanded: false,
            inline_workspace_path_open: false,
            app_recent_harness: None,
            project_recent_harnesses: BTreeMap::new(),
            model_sync: HarnessModelSyncState::default(),
            empty_drafts: WorkspaceEmptyDraftCache {
                owner_workspace_id: initial_empty_draft_owner,
                stashed: BTreeMap::new(),
            },
            pending_composer_draft_sync: false,
            drag_tracker: ThreadDragThresholdTracker::default(),
            question_inputs,
            question_textareas,
            editing_user_message: None,
            editing_user_message_submitting: false,
            user_message_edit_textarea,
            collapsed_diff_files: BTreeSet::new(),
            expanded_agy_plan_threads: BTreeSet::new(),
            watchdog_alerts: Vec::new(),
            ignored_watchdog_alerts: HashSet::new(),
            watchdog_expanded_alert_ids: HashSet::new(),
            watchdog_recovered_notice: None,
            watchdog_recovered_clear_task: None,
            expanded_watch_notice_raw_ids: HashSet::new(),
            collapsed_watch_notice_ids: HashSet::new(),
            expanded_user_messages: HashSet::new(),
            agy_background_card_expanded: false,
            right_panel_tab,
            inspector_page: InspectorPage::from_core_tab(right_panel_tab),
            inspector_return_page: None,
            inspector_permanent_pref: if right_panel_tab == RightPanelViewTab::Session {
                InspectorPage::Context
            } else {
                InspectorPage::Library
            },
            overlay_restore_focus: None,
            right_files,
            table_lightbox,
            last_right_panel_visible,
            last_viewport_width: vw,
            resizing_right: false,
            resize_grab_offset: 0.0,
            resize_start_width: view::DRAWER_WIDTH,
            resizing_sidebar: false,
            sidebar_resize_grab_offset: 0.0,
            sidebar_resize_start_desired: None,
            resizing_main_content: None,
            main_content_resize_start_x: 0.0,
            main_content_resize_start_width: workbench_core::layout::MAIN_CONTENT_DEFAULT_WIDTH,
            main_content_resize_start_desired: None,
            cold_start_ignition,
            button_sweep: BottomEdgeSweepState::default(),
            turn_start_sweep: TurnStartSweepState::default(),
            composer_menu_gen: 0,
            slash_menu_was_open: false,
            slash_menu_gen: 0,
            mention_menu_was_open: false,
            mention_menu_gen: 0,
            workspace_quick_menu_gen: 0,
            header_more_menu_gen: 0,
            palette_open_gen: 0,
            folder_picker_task: None,
            replay_stream_task: None,
            is_one_shot_automation,
            memory_telemetry_live_enabled,
            _memory_poll_task: memory_poll_task,
            bench_state: None,
            _subscriptions: subscriptions,
        };

        if let Some(out_path) = automation.stress_m1_out.clone() {
            let db_path = resolved_db_path.unwrap_or_default();
            shell.spawn_automated_m1_stress(
                db_path,
                automation.stress_generate,
                automation.settle_secs,
                out_path,
                window,
                cx,
            );
        } else if let Some(out_path) = automation.replay_bench_out.clone() {
            shell.spawn_automated_replay_bench(
                automation.scenario,
                automation.bench_tokens,
                automation.bench_tokens_per_sec,
                automation.settle_ms,
                out_path,
                cx,
            );
        } else if let Some(out_path) = automation.sample_memory_out.clone() {
            shell.spawn_automated_memory_sample(
                automation.scenario,
                automation.settle_ms,
                out_path,
                cx,
            );
        } else if automation.replay_stream {
            shell.spawn_interactive_replay_stream(
                automation.bench_tokens_per_sec,
                automation.bench_tokens,
                cx,
            );
        }

        if shell.core_handle.is_none() && !shell.is_one_shot_automation {
            shell.ensure_slash_sources_loaded(cx);
        }

        shell
    }

    pub fn store(&self) -> &WorkbenchStore {
        &self.store
    }

    pub(crate) fn visible_watchdog_alerts(&self) -> Vec<WatchdogAlertEntry> {
        self.watchdog_alerts
            .iter()
            .filter(|alert| {
                !self.ignored_watchdog_alerts.contains(&(
                    alert.thread_id.clone(),
                    std::mem::discriminant(&alert.phase),
                ))
            })
            .cloned()
            .collect()
    }

    pub(crate) fn watchdog_expanded_alert_ids(&self) -> &HashSet<String> {
        &self.watchdog_expanded_alert_ids
    }

    pub(crate) fn active_watchdog_recovered_notice(
        &self,
    ) -> Option<crate::thread::watchdog::WatchdogRecoveredNotice> {
        self.watchdog_recovered_notice
            .as_ref()
            .filter(|notice| !notice.is_expired(Instant::now()))
            .cloned()
    }

    pub(crate) fn toggle_watchdog_alert_expanded(
        &mut self,
        thread_id: String,
        cx: &mut Context<Self>,
    ) {
        if !self.watchdog_expanded_alert_ids.remove(&thread_id) {
            self.watchdog_expanded_alert_ids.insert(thread_id);
        }
        self.transcript.remeasure_last_display_row();
        cx.notify();
    }

    pub(crate) fn stop_watchdog_alert_thread(
        &mut self,
        thread_id: String,
        cx: &mut Context<Self>,
    ) {
        self.dispatch_core_command(UiCommand::StopTurn { thread_id });
        cx.notify();
    }

    pub(crate) fn ignore_watchdog_alert(
        &mut self,
        thread_id: String,
        phase: WatchdogEntryPhase,
        cx: &mut Context<Self>,
    ) {
        let terminated = matches!(phase, WatchdogEntryPhase::Terminated);
        self.ignored_watchdog_alerts
            .insert((thread_id.clone(), std::mem::discriminant(&phase)));
        self.watchdog_expanded_alert_ids.remove(&thread_id);
        // Core retains terminated entries until explicitly dismissed.
        if terminated {
            self.dispatch_core_command(UiCommand::DismissWatchdogAlert { thread_id });
        }
        self.transcript.remeasure_last_display_row();
        cx.notify();
    }

    pub(crate) fn clear_watchdog_recovered_notice(&mut self) {
        self.watchdog_recovered_notice = None;
        self.watchdog_recovered_clear_task = None;
    }

    pub(crate) fn set_watchdog_recovered_notice(
        &mut self,
        notice: crate::thread::watchdog::WatchdogRecoveredNotice,
        cx: &mut Context<Self>,
    ) {
        let target_recovered_at = notice.recovered_at;
        self.watchdog_recovered_notice = Some(notice);
        self.watchdog_recovered_clear_task = Some(cx.spawn(async move |weak, cx| {
            cx.background_executor()
                .timer(crate::thread::watchdog::WATCHDOG_RECOVERED_NOTICE_TTL)
                .await;
            let _ = weak.update(cx, |this, cx| {
                if this
                    .watchdog_recovered_notice
                    .as_ref()
                    .is_some_and(|n| n.recovered_at == target_recovered_at)
                {
                    this.watchdog_recovered_notice = None;
                    this.watchdog_recovered_clear_task = None;
                    this.transcript.remeasure_last_display_row();
                    cx.notify();
                }
            });
        }));
    }

    /// Returns `true` when `(thread_id, item_id)` is the currently flashing Prompt Anchor Rail
    /// jump target (`WO-028`).
    pub fn is_anchor_jump_highlighted(&self, thread_id: &str, item_id: &str) -> bool {
        self.anchor_jump_highlight
            .as_ref()
            .is_some_and(|(tid, iid)| tid == thread_id && iid == item_id)
    }

    pub fn copied_feedback_key(&self) -> Option<&str> {
        self.transcript
            .copied_feedback_key()
            .or_else(|| self.inline_check.active_key())
    }

    pub fn editing_user_message(&self) -> Option<(&str, &str)> {
        self.editing_user_message
            .as_ref()
            .map(|(tid, mid)| (tid.as_str(), mid.as_str()))
    }

    pub fn is_editing_user_message_submitting(&self) -> bool {
        self.editing_user_message_submitting
    }

    pub fn user_message_edit_textarea(&self) -> Entity<TextareaState> {
        self.user_message_edit_textarea.clone()
    }

    pub fn preferred_restore_focus_handle(&self, cx: &gpui::App) -> gpui::FocusHandle {
        self.composer_textarea.read(cx).focus_handle(cx)
    }

    pub(super) fn capture_overlay_restore_focus(&mut self, window: &Window, cx: &gpui::App) {
        if self.overlay_restore_focus.is_none()
            && let Some(focused) = window.focused(cx)
        {
            self.overlay_restore_focus = Some(focused.downgrade());
        }
    }

    pub(super) fn restore_overlay_focus_or_preferred(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(weak) = self.overlay_restore_focus.take()
            && let Some(handle) = weak.upgrade()
        {
            handle.focus(window, cx);
            return;
        }
        self.preferred_restore_focus_handle(cx).focus(window, cx);
    }

    /// Focuses the composer textarea and optionally highlights a matching draft text snippet
    /// (`005` / E5 "定位到输入框").
    pub fn focus_composer_and_locate(
        &mut self,
        needle: Option<&str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let needle_owned = needle.map(str::to_string);
        self.composer_textarea.update(cx, |input, cx| {
            if let Some(ref target) = needle_owned
                && !target.is_empty()
                && !input.is_composing()
            {
                let text = input.value().to_string();
                if let Some(start) = text.find(target.as_str()) {
                    let end = start + target.len();
                    input.set_selections(vec![(start..end, false)], cx);
                }
            }
            input.focus(window, cx);
        });
        cx.notify();
    }

    pub fn is_any_input_composing(&self, cx: &gpui::App) -> bool {
        self.composer_textarea.read(cx).is_composing()
            || self.palette_input.read(cx).is_composing()
            || self.import_sessions_input.read(cx).is_composing()
            || self.search_input.read(cx).is_composing()
            || self.library_search_input.read(cx).is_composing()
            || self.bili_endpoint_input.read(cx).is_composing()
            || self.workspace_path_input.read(cx).is_composing()
            || self.rename_thread_input.read(cx).is_composing()
            || self.all_tabs_search_input.read(cx).is_composing()
            || self.pairing_code_input.read(cx).is_composing()
            || self.relay_url_input.read(cx).is_composing()
            || self.annotation_input.read(cx).is_composing()
            || self.slash_template_name_input.read(cx).is_composing()
            || self.slash_template_desc_input.read(cx).is_composing()
            || self.slash_template_model_input.read(cx).is_composing()
            || self.slash_template_body_textarea.read(cx).is_composing()
            || self.user_message_edit_textarea.read(cx).is_composing()
            || self
                .question_inputs
                .values()
                .any(|inp| inp.read(cx).is_composing())
            || self
                .question_textareas
                .values()
                .any(|ta| ta.read(cx).is_composing())
            || self
                .right_files
                .panel
                .reasons
                .values()
                .any(|ta| ta.read(cx).is_composing())
            || self
                .right_files
                .panel
                .editors
                .values()
                .any(|(_, ta)| ta.read(cx).is_composing())
            || self.btw_sessions.values().any(|sess| {
                sess.follow_up_input.read(cx).is_composing()
                    || sess.queue_question_input.read(cx).is_composing()
                    || sess.item_question_input.read(cx).is_composing()
            })
    }

    pub fn show_toast(
        &mut self,
        tone: crate::theme::ToastTone,
        message: impl Into<String>,
        cx: &mut Context<Self>,
    ) {
        self.toast_undo_tab_pending = false;
        let toast_id = self.toast.show(tone, message);
        let duration = crate::theme::TOAST_DEFAULT_DURATION;
        self.toast_timer_task = Some(cx.spawn(async move |weak, cx| {
            cx.background_executor().timer(duration).await;
            let _ = weak.update(cx, |this, cx| {
                if this.toast.dismiss_if_id(toast_id) {
                    this.toast_timer_task = None;
                    this.toast_undo_tab_pending = false;
                    cx.notify();
                }
            });
        }));
        cx.notify();
    }

    pub(super) fn show_toast_with_undo_tab(
        &mut self,
        message: impl Into<String>,
        cx: &mut Context<Self>,
    ) {
        self.toast_undo_tab_pending = true;
        let toast_id = self
            .toast
            .show_with_action(crate::theme::ToastTone::Info, message, "撤销");
        let duration = Duration::from_secs(5);
        self.toast_timer_task = Some(cx.spawn(async move |weak, cx| {
            cx.background_executor().timer(duration).await;
            let _ = weak.update(cx, |this, cx| {
                if this.toast.dismiss_if_id(toast_id) {
                    this.toast_timer_task = None;
                    this.toast_undo_tab_pending = false;
                    cx.notify();
                }
            });
        }));
        cx.notify();
    }

    pub fn dismiss_contextual_error(&mut self, cx: &mut Context<Self>) {
        if self.contextual_error.take().is_some() {
            cx.notify();
        }
    }

    pub fn retry_contextual_error(&mut self, cx: &mut Context<Self>) {
        let Some(err) = self.contextual_error.take() else {
            return;
        };
        match err.retry_kind {
            Some(crate::theme::ContextualRetryKind::RefreshModels(h)) => {
                self.refresh_active_harness_models(h, cx);
            }
            Some(crate::theme::ContextualRetryKind::RefreshRemoteHost(host_id)) => {
                self.refresh_remote_host_threads(host_id, cx);
            }
            Some(crate::theme::ContextualRetryKind::RefreshGit) => {
                self.refresh_git_current(cx);
            }
            Some(crate::theme::ContextualRetryKind::RetryPersistPrefs) => {
                let _ = crate::theme::retry_persist_ui_preferences(cx);
            }
            None => {}
        }
        cx.notify();
    }

    pub fn dismiss_toast(&mut self, cx: &mut Context<Self>) {
        if self.toast.dismiss() {
            self.toast_timer_task = None;
            self.toast_undo_tab_pending = false;
            cx.notify();
        }
    }

    pub(crate) fn open_transcript_link(
        &mut self,
        url: &str,
        allow_anchor_links: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use crate::thread::watch_notice::WatchTarget;

        let link = parse_transcript_link(url, allow_anchor_links);
        if matches!(
            link,
            TranscriptLink::Local(_) | TranscriptLink::Remote(..) | TranscriptLink::InvalidThread
        ) && self.is_table_lightbox_open(cx)
        {
            self.close_lightbox_with_focus_restore(window, cx);
        }
        match link {
            TranscriptLink::Local(id) if self.store.threads.iter().any(|t| t.id == id) => {
                self.select_thread(id, None, window, cx);
            }
            TranscriptLink::Remote(host, thread) => self.open_watch_target(
                &WatchTarget {
                    host: Some(host),
                    workspace: None,
                    thread,
                    interaction: None,
                },
                false,
                window,
                cx,
            ),
            TranscriptLink::Local(_) | TranscriptLink::InvalidThread => {
                self.show_toast(crate::theme::ToastTone::Info, "未找到对应会话", cx);
            }
            TranscriptLink::Anchor(item_id, index) => {
                self.jump_to_message_annotation_anchor(item_id, index, cx);
            }
            TranscriptLink::External => cx.open_url(url),
        }
    }

    pub fn mark_inline_check(&mut self, key: impl Into<String>, cx: &mut Context<Self>) {
        let seq = self.inline_check.trigger(key);
        let duration = crate::theme::INLINE_CHECK_DURATION;
        self.inline_check_task = Some(cx.spawn(async move |weak, cx| {
            cx.background_executor().timer(duration).await;
            let _ = weak.update(cx, |this, cx| {
                if this.inline_check.clear_if_seq(seq) {
                    this.inline_check_task = None;
                    cx.notify();
                }
            });
        }));
        cx.notify();
    }

    pub fn question_input_for(&self, interaction_id: &str) -> Option<Entity<InputState>> {
        self.question_inputs.get(interaction_id).cloned()
    }

    pub fn question_textarea_for(&self, interaction_id: &str) -> Option<Entity<TextareaState>> {
        self.question_textareas.get(interaction_id).cloned()
    }

    pub(super) fn remove_question_inputs_for_card(&mut self, interaction_id: &str) {
        let prefix = format!("{interaction_id}::p");
        self.question_inputs
            .retain(|k, _| k != interaction_id && !k.starts_with(&prefix));
        self.question_textareas
            .retain(|k, _| k != interaction_id && !k.starts_with(&prefix));
    }

    fn dispatch_core_command(&mut self, cmd: UiCommand) {
        let _ = self.try_dispatch_core_command(cmd);
    }

    fn try_dispatch_core_command(&mut self, cmd: UiCommand) -> Result<(), String> {
        let Some(ref core) = self.core_handle else {
            return Ok(());
        };
        if let Err(err) = core.try_send(cmd) {
            let msg = err.to_string();
            self.last_core_error = Some(msg.clone());
            Err(msg)
        } else {
            Ok(())
        }
    }

    /// Toggles optional close-to-tray background host mode (`M5-04`/`M5-05`), persisting to SQLite
    /// when backed by `CoreRuntime`.
    #[allow(dead_code)]
    pub fn toggle_background_host_mode(&mut self, cx: &mut Context<Self>) {
        self.lifecycle_mode_explicit = false;
        let next = !self.store.background_host_mode;
        if self.core_handle.is_some() {
            self.dispatch_core_command(UiCommand::SetBackgroundHostMode { enabled: next });
            cx.notify();
        } else {
            self.apply_background_host_mode_local(next, cx);
        }
    }

    /// Applies a local (demo-mode) `background_host_mode` change directly to store + `AppHostState`.
    pub fn apply_background_host_mode_local(&mut self, enabled: bool, cx: &mut Context<Self>) {
        self.lifecycle_mode_explicit = false;
        crate::clear_cli_lifecycle_override(cx);
        self.store.set_background_host_mode(enabled);
        crate::sync_app_background_host_mode(cx, enabled);
        cx.notify();
    }

    /// Explicit full exit trigger (withdraws tray icon, shuts down `CoreRuntime`, quits app).
    ///
    /// Flushes any pending 250ms draft directly on `self` before deferring cross-window teardown so
    /// invoking this from a `cx.listener` never triggers `double_lease_panic("update", "WorkbenchShell")`.
    pub fn request_explicit_quit(&mut self, cx: &mut Context<Self>) {
        let _ = self.flush_pending_draft_sync();
        crate::request_explicit_app_exit(cx);
    }

    pub fn build_settings_snapshot(&self, cx: &gpui::App) -> crate::settings::SettingsSnapshot {
        let mut snap = crate::settings::SettingsSnapshot::from_store(
            &self.store,
            crate::theme::current_theme_mode(cx),
        );
        snap.codex_rate_limits = self.codex_rate_limits.clone();
        snap.peer_grants = self.peer_grants.clone();
        snap
    }

    pub fn sync_theme_mode_from_global(
        &mut self,
        mode: ThemeMode,
        cx: &mut Context<Self>,
    ) {
        if self.theme_mode != mode {
            self.theme_mode = mode;
            cx.notify();
        }
    }

    pub fn open_settings(
        &mut self,
        section: Option<crate::settings::SettingsSection>,
        cx: &mut Context<Self>,
    ) {
        cx.defer(move |cx| {
            crate::open_or_focus_settings(section, cx);
        });
    }

    #[allow(dead_code)]
    pub fn open_settings_section(
        &mut self,
        section: crate::settings::SettingsSection,
        cx: &mut Context<Self>,
    ) {
        cx.defer(move |cx| {
            crate::open_settings_section(section, cx);
        });
    }

    #[allow(dead_code)]
    pub fn memory_telemetry_live_enabled(&self) -> bool {
        self.memory_telemetry_live_enabled
    }

    /// Enables or disables periodic background memory telemetry polling (`V4-01`).
    ///
    /// Kept `false` by default until the dedicated stage-3 runtime monitor view is active.
    #[allow(dead_code)]
    pub fn set_memory_telemetry_live_enabled(
        &mut self,
        enabled: bool,
        cx: &mut Context<Self>,
    ) {
        set_monitor_live_gate(enabled, cx);
        if self.memory_telemetry_live_enabled == enabled {
            return;
        }
        self.memory_telemetry_live_enabled = enabled;
        if should_poll_live_memory_telemetry(enabled, self.is_one_shot_automation) {
            self._memory_poll_task = Some(cx.spawn(async move |weak, cx| {
                loop {
                    cx.background_executor().timer(MEMORY_POLL_INTERVAL).await;
                    let alive = weak.update(cx, |this, cx| {
                        this.refresh_memory_sample_if_changed(cx);
                    });
                    if alive.is_err() {
                        return;
                    }
                }
            }));
        } else {
            self._memory_poll_task = None;
        }
        cx.notify();
    }

    pub(super) fn apply_local_memory_sample(
        &mut self,
        kib: u64,
        force_notify: bool,
        cx: &mut Context<Self>,
    ) {
        let prev_label =
            MemoryHistoryRing::format_compact_mb(self.store.memory_readings.app_private_ws_kib);
        let next_label = MemoryHistoryRing::format_compact_mb(Some(kib));
        self.memory_history.push(kib);
        self.store.memory_readings.update_app_private_ws_kib(kib);
        if force_notify || prev_label != next_label || self.runtime_monitor_open {
            cx.notify();
        }
    }

    pub(super) fn record_memory_telemetry_snapshot(&mut self, telemetry: ProcessTreeTelemetry) {
        self.memory_history.push(telemetry.app_private_ws_kib());
        if let Some(breakdown) = self
            .core_handle
            .as_ref()
            .and_then(|handle| handle.latest_memory_breakdown())
        {
            self.last_memory_breakdown = Some(breakdown);
        }
        self.last_process_tree_telemetry = Some(telemetry);
    }

    pub fn open_runtime_monitor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.cold_start_ignition.interrupt();
        self.workspace_quick_menu = None;
        self.header_more_menu_open = false;
        self.new_thread_menu_open = false;
        self.add_workspace_menu_open = false;
        self.composer_menu = None;
        self.thread_context_menu = None;
        self.workspace_context_menu = None;
        self.annotation_popover = None;
        self.runtime_monitor_open = true;
        self.runtime_monitor_focus.focus(window, cx);
        self.refresh_memory_sample(cx);
        self.refresh_runtime_monitor_storage_summary(cx);

        if !self.is_one_shot_automation {
            self.runtime_monitor_poll_task = Some(cx.spawn(async move |weak, cx| {
                loop {
                    cx.background_executor()
                        .timer(RUNTIME_MONITOR_POLL_INTERVAL)
                        .await;
                    let local_sample = cx
                        .background_executor()
                        .spawn(async move { sample_current_process_memory().ok() })
                        .await;
                    let alive = weak.update(cx, |this, cx| {
                        if !this.runtime_monitor_open {
                            this.runtime_monitor_poll_task = None;
                            return;
                        }
                        if this.core_handle.is_some() {
                            this.dispatch_core_command(UiCommand::SampleMemoryTelemetry);
                        } else if let Some(sample) = local_sample {
                            this.apply_local_memory_sample(
                                sample.private_working_set_kib(),
                                true,
                                cx,
                            );
                        }
                    });
                    if alive.is_err() {
                        return;
                    }
                }
            }));
        }
        cx.notify();
    }

    pub fn close_runtime_monitor(&mut self, cx: &mut Context<Self>) {
        if self.runtime_monitor_open {
            self.runtime_monitor_open = false;
            self.runtime_monitor_poll_task = None;
            self.runtime_monitor_storage_task = None;
            cx.notify();
        }
    }

    pub fn toggle_runtime_monitor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.runtime_monitor_open {
            self.close_runtime_monitor(cx);
        } else {
            self.open_runtime_monitor(window, cx);
        }
    }

    fn refresh_runtime_monitor_storage_summary(&mut self, cx: &mut Context<Self>) {
        let db_path = self.db_path.clone();
        let attachments_dir = self.attachments_dir.clone();
        self.runtime_monitor_storage_task = Some(cx.spawn(async move |weak, cx| {
            let summary = cx
                .background_executor()
                .spawn(async move {
                    compute_local_storage_summary(db_path.as_deref(), &attachments_dir)
                })
                .await;
            let _ = weak.update(cx, |this, cx| {
                this.runtime_monitor_storage_summary = Some(summary);
                this.runtime_monitor_storage_task = None;
                cx.notify();
            });
        }));
    }

    pub fn reclaim_all_idle_processes(&mut self, cx: &mut Context<Self>) {
        for harness in [HarnessKind::Codex, HarnessKind::Pi, HarnessKind::Agy] {
            self.reclaim_idle_process(harness, cx);
        }
        self.refresh_memory_sample(cx);
        self.show_toast(
            crate::theme::ToastTone::Success,
            "已触发闲置子进程回收",
            cx,
        );
    }

    pub fn refresh_memory_sample(&mut self, cx: &mut Context<Self>) {
        if self.core_handle.is_some() {
            self.dispatch_core_command(UiCommand::SampleMemoryTelemetry);
            return;
        }
        if let Ok(sample) = sample_current_process_memory() {
            let kib = sample.private_working_set_kib();
            self.apply_local_memory_sample(kib, self.runtime_monitor_open, cx);
            crate::push_settings_event(
                crate::settings::SettingsEvent::MemoryTelemetryUpdated(
                    self.store.memory_readings.clone(),
                ),
                cx,
            );
        }
    }

    #[allow(dead_code)]
    fn refresh_memory_sample_if_changed(&mut self, cx: &mut Context<Self>) {
        let gate_open = cx
            .try_global::<MainShellBridge>()
            .is_none_or(|b| b.monitor_live_gate.load(Ordering::Acquire));
        if !gate_open
            || !should_poll_live_memory_telemetry(
                self.memory_telemetry_live_enabled,
                self.is_one_shot_automation,
            )
        {
            return;
        }
        if self.core_handle.is_some() {
            self.dispatch_core_command(UiCommand::SampleMemoryTelemetry);
            return;
        }
        if let Ok(sample) = sample_current_process_memory() {
            let kib = sample.private_working_set_kib();
            if self.store.memory_readings.app_private_ws_kib != Some(kib) {
                self.store.memory_readings.update_app_private_ws_kib(kib);
                cx.notify();
            }
            crate::push_settings_event(
                crate::settings::SettingsEvent::MemoryTelemetryUpdated(
                    self.store.memory_readings.clone(),
                ),
                cx,
            );
        }
    }

    pub(super) fn is_new_session_draft(&self) -> bool {
        self.store.active_thread_id.is_none()
            && self.store.active_remote_thread.is_none()
            && self.store.remote_new_thread_draft.is_none()
    }

    pub(super) fn apply_new_session_default_model_policy(
        &mut self,
        harness: HarnessKind,
        cx: &gpui::App,
    ) -> bool {
        let prefs = crate::theme::current_ui_preferences(cx);
        apply_new_session_default_model_to_store(&mut self.store, harness, &prefs)
    }

    pub(super) fn apply_new_session_default_thinking_policy(
        &mut self,
        harness: HarnessKind,
        cx: &gpui::App,
    ) -> bool {
        let prefs = crate::theme::current_ui_preferences(cx);
        apply_new_session_default_thinking_to_store(&mut self.store, harness, &prefs)
    }

    pub(super) fn apply_new_session_default_mode_policy(
        &mut self,
        harness: HarnessKind,
        cx: &gpui::App,
    ) -> bool {
        let prefs = crate::theme::current_ui_preferences(cx);
        reconcile_new_session_mode_in_draft(&mut self.store, &self.model_sync, harness, &prefs)
    }

    /// Opens an interactive system terminal rooted at the active local worktree/workspace
    /// (falling back to the current process directory) and pre-launches `pi` so the user can
    /// complete Pi authentication/provider setup directly (`WO-091` / `P-04`).
    pub fn open_pi_login_terminal(&mut self, cx: &mut Context<Self>) {
        let preferred_dir = self.active_session_local_path().or_else(|| {
            self.store
                .active_workspace()
                .map(|ws| ws.path.trim().to_string())
                .filter(|p| !p.is_empty())
        });
        match launch_pi_login_terminal(preferred_dir.as_deref()) {
            Ok(_) => {
                self.show_toast(
                    crate::theme::ToastTone::Success,
                    "已打开终端并启动 pi，请在终端中完成登录",
                    cx,
                );
            }
            Err(err) => {
                self.show_toast(
                    crate::theme::ToastTone::Error,
                    format!("打开 Pi 登录终端失败：{err}"),
                    cx,
                );
            }
        }
    }

    pub(super) fn apply_new_session_defaults(
        &mut self,
        harness: HarnessKind,
        cx: &gpui::App,
    ) -> bool {
        let prefs = crate::theme::current_ui_preferences(cx);
        let model_changed = apply_new_session_default_model_to_store(&mut self.store, harness, &prefs);
        let thinking_changed =
            apply_new_session_default_thinking_to_store(&mut self.store, harness, &prefs);
        let mode_changed =
            reconcile_new_session_mode_in_draft(&mut self.store, &self.model_sync, harness, &prefs);
        model_changed || thinking_changed || mode_changed
    }

    pub(super) fn sync_harness_default_to_core_if_needed(
        &mut self,
        harness: HarnessKind,
        cx: &gpui::App,
    ) {
        if self.core_handle.is_none() || !cx.has_global::<crate::theme::UiPreferencesState>() {
            return;
        }
        let prefs = crate::theme::current_ui_preferences(cx);
        self.dispatch_core_command(UiCommand::SetHarnessDefaults {
            harness,
            model_id: prefs.desired_new_session_model(harness).map(str::to_string),
            thinking_level: prefs.default_thinking_level(harness),
        });
    }

    pub(super) fn auto_sync_new_session_harness_models(
        &mut self,
        harness: HarnessKind,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self.is_new_session_draft() || self.core_handle.is_none() || self.is_one_shot_automation
        {
            return false;
        }
        if !self.model_sync.try_begin_auto_sync(harness, Instant::now()) {
            return false;
        }
        if self
            .try_dispatch_core_command(UiCommand::RefreshModels { harness })
            .is_err()
        {
            self.model_sync.on_refresh_models_error(Some(harness));
            return false;
        }
        cx.notify();
        true
    }

    pub(super) fn enter_new_session_harness(
        &mut self,
        harness: HarnessKind,
        clear_all_draft_picks: bool,
        cx: &mut Context<Self>,
    ) {
        if clear_all_draft_picks {
            self.model_sync.clear_all_user_picked_in_draft();
        } else {
            self.model_sync.clear_user_picked_for_harness(harness);
        }
        self.store.set_new_thread_harness(harness);
        self.apply_new_session_defaults(harness, cx);
        let _ = self.auto_sync_new_session_harness_models(harness, cx);
        if harness == HarnessKind::Agy
            && !self.is_one_shot_automation
            && self.store.agy_quota.is_none()
            && !self.store.agy_quota_refreshing
        {
            self.refresh_agy_quota(false, cx);
        }
    }

    pub fn refresh_active_harness_models(&mut self, harness: HarnessKind, cx: &mut Context<Self>) {
        if self.core_handle.is_some() {
            if let Some(remote) = self.store.active_remote_thread.as_ref() {
                self.dispatch_core_command(UiCommand::LoadRemoteCapabilities {
                    host_id: remote.host_id.clone(),
                    shared_workspace_id: Some(remote.shared_workspace_id.clone()),
                });
                cx.notify();
                return;
            }
            if let Some(draft) = self.store.remote_new_thread_draft.as_ref() {
                self.dispatch_core_command(UiCommand::LoadRemoteCapabilities {
                    host_id: draft.host_id.clone(),
                    shared_workspace_id: Some(draft.shared_workspace_id.clone()),
                });
                cx.notify();
                return;
            }
            if !self
                .model_sync
                .try_begin_manual_sync(harness, Instant::now())
            {
                return;
            }
            if self
                .try_dispatch_core_command(UiCommand::RefreshModels { harness })
                .is_err()
            {
                self.model_sync.on_refresh_models_error(Some(harness));
            }
            cx.notify();
        }
    }

    pub fn select_new_thread_harness(&mut self, harness: HarnessKind, cx: &mut Context<Self>) {
        self.composer_menu = None;
        self.new_thread_menu_open = false;
        self.add_workspace_menu_open = false;
        self.workspace_quick_menu = None;
        self.header_more_menu_open = false;
        if let Some(draft) = self.store.remote_new_thread_draft.clone() {
            // Remote new-thread draft: strictly isolated from local harness defaults.
            let caps = self
                .store
                .remote_capabilities_for(&draft.host_id, Some(&draft.shared_workspace_id))
                .cloned();
            if let Some(ref c) = caps
                && !c.harnesses.is_empty()
                && !c.harnesses.contains(&harness)
            {
                self.show_toast(
                    crate::theme::ToastTone::Error,
                    format!("远端授权未开放 {} 引擎", harness.label()),
                    cx,
                );
                cx.notify();
                return;
            }
            let next_model = caps
                .as_ref()
                .and_then(|c| c.models_by_harness.get(&harness))
                .and_then(|ms| ms.first())
                .cloned();
            if let Some(active_draft) = self.store.remote_new_thread_draft.as_mut() {
                active_draft.harness = harness;
                active_draft.model_id = next_model;
            }
            cx.notify();
            return;
        }
        if self.is_new_session_draft() {
            self.app_recent_harness = Some(harness);
            let active_ws = self.store.active_workspace_id.clone();
            if !active_ws.is_empty() {
                self.project_recent_harnesses.insert(active_ws, harness);
            }
            self.enter_new_session_harness(harness, false, cx);
            if !self.is_one_shot_automation {
                self.ensure_slash_sources_loaded(cx);
            }
        }
        cx.notify();
    }

    pub(crate) fn sync_global_default_harness(&mut self, cx: &mut Context<Self>) {
        self.app_recent_harness = None;
        if self.is_new_session_draft() {
            let active_ws = self.store.active_workspace_id.clone();
            let resolved = self.resolved_default_harness_for(&active_ws, cx);
            self.enter_new_session_harness(resolved, false, cx);
        }
        cx.notify();
    }

    pub(crate) fn sync_new_session_default_model_prefs(
        &mut self,
        changed_harness: Option<HarnessKind>,
        cx: &mut Context<Self>,
    ) {
        if !self.is_new_session_draft() {
            return;
        }
        let active_harness = self.store.selected_new_thread_harness;
        if changed_harness.is_some_and(|h| h != active_harness) {
            return;
        }
        self.model_sync
            .clear_user_picked_model_for_harness(active_harness);
        if self.apply_new_session_default_model_policy(active_harness, cx) {
            cx.notify();
        }
    }

    pub(crate) fn sync_new_session_default_thinking_pref(
        &mut self,
        changed_harness: Option<HarnessKind>,
        cx: &mut Context<Self>,
    ) {
        if !self.is_new_session_draft() {
            return;
        }
        let active_harness = self.store.selected_new_thread_harness;
        if changed_harness.is_some_and(|h| h != active_harness) {
            return;
        }
        self.model_sync
            .clear_user_picked_thinking_for_harness(active_harness);
        if self.apply_new_session_default_thinking_policy(active_harness, cx) {
            cx.notify();
        }
    }

    pub(crate) fn sync_new_session_default_mode_prefs(&mut self, cx: &mut Context<Self>) {
        if !self.is_new_session_draft() {
            return;
        }
        let active_harness = self.store.selected_new_thread_harness;
        let prefs = crate::theme::current_ui_preferences(cx);
        if apply_new_session_default_mode_to_store(&mut self.store, active_harness, &prefs) {
            if active_harness == HarnessKind::Codex {
                let staged = self.store.codex_new_thread_permission_pref.clone();
                self.dispatch_core_command(UiCommand::StageNewCodexThreadPermission {
                    mode_id: staged,
                });
            }
            cx.notify();
        }
    }

    pub fn reclaim_idle_process(&mut self, harness: HarnessKind, cx: &mut Context<Self>) {
        if self.core_handle.is_some() {
            self.dispatch_core_command(UiCommand::ReclaimIdleProcess { harness });
            cx.notify();
            return;
        }
        let prev = self.store.process_reclaim_for(harness);
        let report = ProcessReclaimReport {
            harness,
            thread_id: None,
            phase: ReclaimPhase::Idle,
            process_running: false,
            alive_child_processes: 0,
            blockers: Vec::new(),
            message: format!("当前回放模式未托管真实 {} 进程", harness.label()),
            last_resume_latency_ms: prev.last_resume_latency_ms,
            last_resumed_session_id: prev.last_resumed_session_id,
            queued_prompts: 0,
            auto_triggered: false,
        };
        self.store.apply_process_reclaim_updated(report.clone());
        crate::push_settings_event(
            crate::settings::SettingsEvent::ProcessReclaimUpdated(report),
            cx,
        );
        cx.notify();
    }

    pub fn reclaim_idle_codex_process(&mut self, cx: &mut Context<Self>) {
        self.reclaim_idle_process(HarnessKind::Codex, cx);
    }

    pub fn check_disconnect_recovery(&mut self, thread_id: String, cx: &mut Context<Self>) {
        if self.core_handle.is_some() {
            self.dispatch_core_command(UiCommand::CheckDisconnectRecovery { thread_id });
            cx.notify();
        }
    }

    pub fn confirm_disconnect_retry(&mut self, thread_id: String, cx: &mut Context<Self>) {
        if self.core_handle.is_some() {
            self.dispatch_core_command(UiCommand::ConfirmDisconnectRetry { thread_id });
            cx.notify();
        }
    }

    pub fn dismiss_disconnect_retry(&mut self, thread_id: String, cx: &mut Context<Self>) {
        if self.core_handle.is_some() {
            self.dispatch_core_command(UiCommand::DismissDisconnectRetry { thread_id });
        } else {
            self.store.clear_disconnect_banner(&thread_id);
        }
        cx.notify();
    }

    pub fn is_diff_file_full_expanded(&self, full_key: &str) -> bool {
        self.collapsed_diff_files.contains(full_key)
    }

    pub fn toggle_diff_file_full_expand(&mut self, full_key: String, cx: &mut Context<Self>) {
        if !self.collapsed_diff_files.remove(&full_key) {
            self.collapsed_diff_files.insert(full_key);
        }
        cx.notify();
    }

    // =========================================================================
    // WO-023: `billion-context` (`bili`) right-panel & bottom-strip actions
    // =========================================================================

    /// Triggered by clicking the session-bottom minimal `卸载 …` hint:
    /// expands the right inspector panel and jumps directly to `InspectorPage::Context`
    /// (`上下文` Tab); if already visible on `InspectorPage::Context`, collapses it cleanly.
    pub fn toggle_or_open_bili_context_panel(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.composer_menu = None;
        let vw = f32::from(window.viewport_size().width);
        let right_visible = self.layout.metrics(vw, 900.0).right_panel_visible;
        if right_visible && self.inspector_page == InspectorPage::Context {
            self.toggle_right_panel(window, cx);
        } else {
            self.open_inspector(InspectorPage::Context, true, Some(window), cx);
        }
    }

    /// Event-driven on-demand refresh of `bili` health & active local thread session stats
    /// (zero idle timer polling; throttled to >10s staleness unless `force == true`).
    pub fn maybe_refresh_bili_on_demand(&mut self, force: bool, cx: &mut Context<Self>) {
        if self.core_handle.is_none() {
            return;
        }
        let now = Instant::now();
        let stale = Duration::from_secs(10);
        let should_refresh_status = force
            || self
                .bili_panel
                .last_status_refresh
                .is_none_or(|t| now.saturating_duration_since(t) >= stale);
        if should_refresh_status {
            self.bili_panel.last_status_refresh = Some(now);
            self.dispatch_core_command(UiCommand::RefreshBiliStatus);
        }
        let is_remote = self.store.active_remote_thread.is_some();
        if !is_remote
            && self.store.bili_config().enabled
            && let Some(tid) = self.store.active_thread_id.clone()
            && !WorkbenchStore::is_optimistic_thread_id(&tid)
        {
            let should_refresh_session = force
                || self.bili_panel.last_session_refresh.as_ref().is_none_or(
                    |(last_tid, t)| {
                        last_tid != &tid || now.saturating_duration_since(*t) >= stale
                    },
                );
            if should_refresh_session {
                self.bili_panel.last_session_refresh = Some((tid.clone(), now));
                self.dispatch_core_command(UiCommand::RefreshBiliSessionOffload { thread_id: tid });
            }
        }
        cx.notify();
    }

    pub fn refresh_bili_all(&mut self, cx: &mut Context<Self>) {
        self.maybe_refresh_bili_on_demand(true, cx);
    }

    pub fn open_bili_dashboard(&mut self, url: String, cx: &mut Context<Self>) {
        let trimmed = url.trim();
        let is_loopback_dashboard = trimmed.starts_with("http://127.0.0.1:")
            || trimmed.starts_with("http://localhost:")
            || trimmed.starts_with("http://[::1]:");
        if is_loopback_dashboard {
            cx.open_url(trimmed);
        } else {
            self.show_toast(
                crate::theme::ToastTone::Error,
                "安全策略拒绝打开非本机回环 bili 面板地址",
                cx,
            );
        }
    }

    pub fn toggle_bili_config_drawer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.bili_panel.config_expanded = !self.bili_panel.config_expanded;
        if self.bili_panel.config_expanded {
            let endpoint_val = match &self.store.bili_config().mode {
                workbench_core::model::BiliRunMode::External { endpoint }
                    if !endpoint.trim().is_empty() =>
                {
                    endpoint.clone()
                }
                _ => workbench_core::model::DEFAULT_BILI_EXTERNAL_ENDPOINT.to_string(),
            };
            self.bili_endpoint_input
                .update(cx, |input, cx| input.set_value(endpoint_val, window, cx));
            self.bili_panel.endpoint_error = None;
            self.maybe_refresh_bili_on_demand(false, cx);
        } else {
            self.bili_panel.cancel_risk_confirm();
        }
        cx.notify();
    }

    fn apply_and_persist_bili_config(
        &mut self,
        config: workbench_core::model::BiliConfig,
        cx: &mut Context<Self>,
    ) {
        let normalized = config.normalized();
        if cx.has_global::<crate::theme::UiPreferencesState>() {
            let _ = crate::theme::set_bili_config_preference(normalized.clone(), cx);
        }
        self.store.apply_bili_config(normalized.clone());
        if self.core_handle.is_some() {
            self.dispatch_core_command(UiCommand::SetBiliConfig { config: normalized });
        }
        cx.notify();
    }

    pub fn set_bili_enabled_action(&mut self, enabled: bool, cx: &mut Context<Self>) {
        let mut next = self.store.bili_config().clone();
        if next.enabled == enabled {
            return;
        }
        next.enabled = enabled;
        let is_managed = matches!(next.mode, workbench_core::model::BiliRunMode::Managed);
        self.apply_and_persist_bili_config(next, cx);
        if self.core_handle.is_some() {
            if enabled && is_managed {
                self.dispatch_core_command(UiCommand::StartBiliService);
            } else if !enabled && is_managed {
                self.dispatch_core_command(UiCommand::StopBiliService);
            } else if enabled {
                self.dispatch_core_command(UiCommand::RefreshBiliStatus);
            }
        }
    }

    pub fn select_bili_run_mode(
        &mut self,
        managed: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut next = self.store.bili_config().clone();
        self.bili_panel.endpoint_error = None;
        if managed {
            if matches!(next.mode, workbench_core::model::BiliRunMode::Managed) {
                return;
            }
            next.mode = workbench_core::model::BiliRunMode::Managed;
        } else {
            if matches!(next.mode, workbench_core::model::BiliRunMode::External { .. }) {
                return;
            }
            let raw = self.bili_endpoint_input.read(cx).value().trim().to_string();
            let endpoint = workbench_core::model::normalize_bili_endpoint(&raw).unwrap_or_else(
                || workbench_core::model::DEFAULT_BILI_EXTERNAL_ENDPOINT.to_string(),
            );
            self.bili_endpoint_input.update(cx, |input, cx| {
                input.set_value(endpoint.clone(), window, cx);
            });
            next.mode = workbench_core::model::BiliRunMode::External { endpoint };
        }
        self.apply_and_persist_bili_config(next, cx);
    }

    pub fn save_bili_external_endpoint(&mut self, cx: &mut Context<Self>) {
        let raw = self.bili_endpoint_input.read(cx).value().trim().to_string();
        match workbench_core::model::validate_bili_endpoint(&raw) {
            Ok(normalized) => {
                self.bili_panel.endpoint_error = None;
                let mut next = self.store.bili_config().clone();
                next.mode = workbench_core::model::BiliRunMode::External {
                    endpoint: normalized,
                };
                self.apply_and_persist_bili_config(next, cx);
                self.show_toast(crate::theme::ToastTone::Success, "已保存 bili 外部服务地址", cx);
            }
            Err(err) => {
                self.bili_panel.endpoint_error = Some(err);
                cx.notify();
            }
        }
    }

    pub fn test_bili_external_endpoint(&mut self, cx: &mut Context<Self>) {
        let raw = self.bili_endpoint_input.read(cx).value().trim().to_string();
        match workbench_core::model::validate_bili_endpoint(&raw) {
            Ok(normalized) => {
                self.bili_panel.endpoint_error = None;
                if self.core_handle.is_some() {
                    self.dispatch_core_command(UiCommand::TestBiliEndpoint {
                        endpoint: normalized,
                    });
                } else {
                    self.show_toast(
                        crate::theme::ToastTone::Info,
                        "当前回放模式未连接真实 bili 服务",
                        cx,
                    );
                }
                cx.notify();
            }
            Err(err) => {
                self.bili_panel.endpoint_error = Some(err);
                cx.notify();
            }
        }
    }

    pub fn start_bili_service(&mut self, cx: &mut Context<Self>) {
        if self.core_handle.is_some() {
            self.dispatch_core_command(UiCommand::StartBiliService);
            cx.notify();
        }
    }

    pub fn stop_bili_service(&mut self, cx: &mut Context<Self>) {
        if self.core_handle.is_some() {
            self.dispatch_core_command(UiCommand::StopBiliService);
            cx.notify();
        }
    }

    pub fn restart_bili_service(&mut self, cx: &mut Context<Self>) {
        if self.core_handle.is_some() {
            self.dispatch_core_command(UiCommand::RestartBiliService);
            cx.notify();
        }
    }

    pub fn install_bili_pi_plugin(&mut self, cx: &mut Context<Self>) {
        if self.core_handle.is_some() {
            self.dispatch_core_command(UiCommand::InstallBiliPiPlugin);
            cx.notify();
        }
    }

    /// Requests enabling or disabling `bili` offloading for a single harness.
    ///
    /// For high-risk harnesses (`agy` unofficial hook and `Codex` local MITM), enabling NEVER
    /// takes effect immediately: it opens the inline 2-step confirmation card with a mandatory
    /// 5-second cooldown timer and writes zero preferences until confirmed.
    pub fn request_bili_harness_toggle(
        &mut self,
        harness: HarnessKind,
        enabled: bool,
        cx: &mut Context<Self>,
    ) {
        let currently_enabled = self.store.bili_config().is_harness_enabled(harness);
        if enabled
            && !currently_enabled
            && workbench_core::model::BiliHarnessStrategy::for_harness(harness)
                .requires_risk_confirmation()
        {
            if self.bili_panel.begin_risk_confirm(harness, Instant::now()) {
                // Bounded 250ms UI tick ONLY during the 5s cooldown; terminates automatically.
                let tick_task = cx.spawn(async move |weak, cx| {
                    loop {
                        cx.background_executor()
                            .timer(Duration::from_millis(250))
                            .await;
                        let keep_ticking = weak
                            .update(cx, |this, cx| {
                                cx.notify();
                                this.bili_panel
                                    .risk_confirm
                                    .as_ref()
                                    .is_some_and(|r| !r.can_confirm(Instant::now()))
                            })
                            .unwrap_or(false);
                        if !keep_ticking {
                            break;
                        }
                    }
                });
                self.bili_panel.cooldown_tick_task = Some(tick_task);
            }
            cx.notify();
            return;
        }
        if !enabled
            && self
                .bili_panel
                .risk_confirm
                .as_ref()
                .is_some_and(|r| r.harness == harness)
        {
            self.bili_panel.cancel_risk_confirm();
        }
        if currently_enabled == enabled {
            cx.notify();
            return;
        }
        let mut next = self.store.bili_config().clone();
        next.set_harness_enabled(harness, enabled);
        self.apply_and_persist_bili_config(next, cx);
    }

    pub fn cancel_bili_risk_confirm(&mut self, cx: &mut Context<Self>) {
        self.bili_panel.cancel_risk_confirm();
        cx.notify();
    }

    /// Confirms enabling `agy` or `Codex` ONLY after the mandatory 5-second cooldown expires.
    pub fn confirm_bili_risk_harness(&mut self, harness: HarnessKind, cx: &mut Context<Self>) {
        if !self
            .bili_panel
            .try_accept_risk_confirm(harness, Instant::now())
        {
            return;
        }
        let mut next = self.store.bili_config().clone();
        next.set_harness_enabled(harness, true);
        self.apply_and_persist_bili_config(next, cx);
    }

    fn active_quota_popover_has_used_bar(&self) -> (bool, bool) {
        if self.store.active_remote_thread.is_some() {
            return (false, false);
        }
        match self.store.active_harness() {
            HarnessKind::Agy => match self.store.agy_quota.as_ref() {
                Some(snap) if !snap.buckets.is_empty() => {
                    let any_used = snap
                        .buckets
                        .iter()
                        .any(|b| b.used_percent > 0 || b.remaining_permille < 1000);
                    (true, any_used)
                }
                _ => (false, false),
            },
            HarnessKind::Codex => match self.codex_rate_limits.as_ref() {
                Some(snap) => {
                    let windows = [snap.primary.as_ref(), snap.secondary.as_ref()];
                    let has_data = windows
                        .iter()
                        .flatten()
                        .any(|w| w.used_percent.is_some());
                    let any_used = windows
                        .iter()
                        .flatten()
                        .any(|w| w.used_percent.is_some_and(|u| u > 0));
                    (has_data, any_used)
                }
                None => (false, false),
            },
            HarnessKind::Pi => (false, false),
        }
    }

    fn build_active_quota_backcalc_request(
        &self,
        now_ms: i64,
    ) -> Option<(String, Vec<crate::composer::usage_bar::QuotaBackcalcWindowSpec>)> {
        if self.store.active_remote_thread.is_some() {
            return None;
        }
        let menu_gen = self.composer_menu_gen;
        match self.store.active_harness() {
            HarnessKind::Agy => {
                let snap = self.store.agy_quota.as_ref()?;
                if snap.buckets.is_empty() {
                    return None;
                }
                let specs =
                    crate::composer::usage_bar::build_agy_quota_backcalc_specs(snap, now_ms);
                let mut sig = format!("agy:{menu_gen}:{}", snap.fetched_at_ms);
                for b in &snap.buckets {
                    sig.push('|');
                    sig.push_str(&b.id);
                    sig.push(':');
                    if let Some(rt) = b.reset_time.as_deref() {
                        sig.push_str(rt);
                    }
                }
                Some((sig, specs))
            }
            HarnessKind::Codex => {
                let snap = self.codex_rate_limits.as_ref()?;
                let specs =
                    crate::composer::usage_bar::build_codex_quota_backcalc_specs(snap, now_ms);
                if specs.is_empty() {
                    return None;
                }
                let sig = format!(
                    "codex:{menu_gen}:{:?}:{:?}",
                    snap.primary.as_ref().and_then(|w| w.resets_at),
                    snap.secondary.as_ref().and_then(|w| w.resets_at),
                );
                Some((sig, specs))
            }
            HarnessKind::Pi => None,
        }
    }

    /// Invoked immediately after toggling the session-bottom quota popover trigger (`WO-101`).
    pub(crate) fn on_quota_popover_toggled(&mut self, cx: &mut Context<Self>) {
        if self.composer_menu
            == Some(ComposerPopupMenu::Usage(
                crate::composer::UsagePopoverKind::Quota,
            ))
        {
            self.trigger_quota_backcalc_refresh(false, cx);
        } else {
            self.quota_snap_started_at = None;
        }
    }

    /// Invoked when fresh `agy` or `Codex` quota snapshots arrive from `CoreRuntime` (`WO-101`).
    pub(crate) fn on_quota_snapshot_updated(&mut self, cx: &mut Context<Self>) {
        if self.composer_menu
            == Some(ComposerPopupMenu::Usage(
                crate::composer::UsagePopoverKind::Quota,
            ))
        {
            self.trigger_quota_backcalc_refresh(true, cx);
        }
    }

    /// Queries local `usage_analytics` spend for the active quota popover's windows on a background
    /// thread without blocking UI rendering (`WO-101`).
    pub(crate) fn trigger_quota_backcalc_refresh(&mut self, force: bool, cx: &mut Context<Self>) {
        let now_ms = workbench_core::store::unix_epoch_ms();
        let Some((signature, specs)) = self.build_active_quota_backcalc_request(now_ms) else {
            return;
        };
        if !force && self.quota_backcalc_signature.as_deref() == Some(signature.as_str()) {
            return;
        }
        self.quota_backcalc_signature = Some(signature);
        let db_path = self.db_path.clone();
        self.quota_backcalc_task = Some(cx.spawn(async move |weak, cx| {
            let samples = cx
                .background_executor()
                .spawn(async move {
                    query_quota_windows_backcalc(db_path.as_deref(), &specs, now_ms)
                })
                .await;
            let _ = weak.update(cx, |this, cx| {
                this.quota_backcalc_task = None;
                for (key, sample) in samples {
                    this.quota_backcalc_cache.insert(key, sample);
                }
                cx.notify();
            });
        }));
    }

    /// Synchronizes the one-shot first-open quota "Thanos snap" particle effect and ensures
    /// zero animation frames are scheduled once finished or when the popover closes (`WO-101`).
    pub(crate) fn sync_quota_popover_effects(
        &mut self,
        now: Instant,
        reduce_motion: bool,
        cx: &mut Context<Self>,
    ) -> Option<f32> {
        let quota_popover_open = self.composer_menu
            == Some(ComposerPopupMenu::Usage(
                crate::composer::UsagePopoverKind::Quota,
            ));
        if !quota_popover_open {
            self.quota_snap_started_at = None;
            return None;
        }
        self.trigger_quota_backcalc_refresh(false, cx);
        let (has_data, any_used) = self.active_quota_popover_has_used_bar();
        if !self.quota_snap_played && has_data && any_used {
            self.quota_snap_played = true;
            if !reduce_motion {
                self.quota_snap_started_at = Some(now);
            }
        }
        if let Some(started) = self.quota_snap_started_at {
            let elapsed = now.saturating_duration_since(started).as_secs_f32();
            if !reduce_motion && elapsed < crate::composer::usage_bar::QUOTA_SNAP_TOTAL_SECS {
                return Some(elapsed);
            }
            self.quota_snap_started_at = None;
        }
        None
    }
}

fn classify_sidebar_workspace_count_events(batch: &[SequencedEvent]) -> (bool, bool) {
    let mut refresh_counts = false;
    let mut rehydrate_expanded = false;
    for item in batch {
        match &item.event {
            CoreEvent::InitialStateLoaded(_)
            | CoreEvent::WorkspaceOpened { .. }
            | CoreEvent::WorkspaceRemoved { .. }
            | CoreEvent::ThreadCreated { .. }
            | CoreEvent::ThreadForked { .. }
            | CoreEvent::ThreadArchived { .. }
            | CoreEvent::ThreadUnarchived { .. }
            | CoreEvent::LocalSessionsImported(_)
            | CoreEvent::PinnedThreadsHydrated { .. } => {
                refresh_counts = true;
            }
            CoreEvent::SearchResults(page)
                if page.page_size != palette::PALETTE_SEARCH_PAGE_SIZE
                    && page.page == 0
                    && page.query.trim().is_empty()
                    && !page.inbox_only =>
            {
                refresh_counts = true;
                rehydrate_expanded = true;
            }
            _ => {}
        }
    }
    (refresh_counts, rehydrate_expanded)
}

fn query_quota_windows_backcalc(
    db_path: Option<&std::path::Path>,
    specs: &[crate::composer::usage_bar::QuotaBackcalcWindowSpec],
    now_ms: i64,
) -> BTreeMap<String, crate::composer::usage_bar::QuotaWindowUsageSample> {
    let mut out = BTreeMap::new();
    let Some(path) = db_path else {
        return out;
    };
    if specs.is_empty() {
        return out;
    }
    let Ok(conn) = workbench_core::usage_analytics::Connection::open(path) else {
        return out;
    };
    let _ = conn.execute_batch("PRAGMA busy_timeout=1500;");
    if workbench_core::usage_analytics::ensure_usage_ledger_schema(&conn).is_err() {
        return out;
    }
    let mut report_cache: BTreeMap<
        (HarnessKind, i64, i64),
        workbench_core::usage_analytics::UsageQueryResult,
    > = BTreeMap::new();
    for spec in specs {
        let range_key = (spec.harness, spec.start_ms, spec.end_ms);
        if !report_cache.contains_key(&range_key) {
            let query = workbench_core::usage_analytics::UsageQuery {
                start_ms: spec.start_ms,
                end_ms: spec.end_ms,
                tz_offset_secs: 0,
                precision: workbench_core::usage_analytics::BucketPrecision::Day,
                filter: workbench_core::usage_analytics::UsageFilter {
                    machine: None,
                    harness: Some(spec.harness.code().to_string()),
                    model: None,
                    project: None,
                },
            };
            let Ok(fetched) =
                workbench_core::usage_analytics::query_usage_analytics(&conn, &query, now_ms)
            else {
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
            crate::composer::usage_bar::QuotaWindowUsageSample {
                cost_micros,
                tokens,
            },
        );
    }
    out
}

impl Drop for WorkbenchShell {
    fn drop(&mut self) {
        self.flush_pending_draft_sync();
    }
}

#[cfg(any(target_os = "macos", test))]
fn posix_single_quote(raw: &str) -> String {
    format!("'{}'", raw.replace('\'', "'\\''"))
}

#[cfg(any(target_os = "macos", test))]
fn macos_pi_login_osascript_args(dir: &std::path::Path) -> Vec<std::ffi::OsString> {
    let raw_dir = dir.to_string_lossy();
    let target = std::path::absolute(dir).unwrap_or_else(|_| dir.to_path_buf());
    let target_str = target.to_string_lossy();
    let shell_cmd = if raw_dir.contains(['\r', '\n', '\0']) || target_str.contains(['\r', '\n', '\0'])
    {
        "pi".to_string()
    } else {
        let sh_dir = posix_single_quote(&target_str);
        format!("cd {sh_dir} && pi")
    };
    vec![
        "-e".into(),
        "on run argv".into(),
        "-e".into(),
        "tell application \"Terminal\"".into(),
        "-e".into(),
        "activate".into(),
        "-e".into(),
        "do script (item 1 of argv)".into(),
        "-e".into(),
        "end tell".into(),
        "-e".into(),
        "end run".into(),
        "--".into(),
        shell_cmd.into(),
    ]
}

/// Builds platform-ordered terminal launch candidates that open at `dir` and pre-launch `pi`
/// so the user can sign in / configure a Pi model provider directly (`WO-091` / `P-04`).
pub(crate) fn pi_login_terminal_command_candidates(
    dir: &std::path::Path,
) -> Vec<(&'static str, Vec<std::ffi::OsString>)> {
    #[cfg(windows)]
    {
        let _ = dir;
        vec![
            (
                "wt.exe",
                vec![
                    "-d".into(),
                    ".".into(),
                    "--".into(),
                    "powershell.exe".into(),
                    "-NoExit".into(),
                    "-Command".into(),
                    "pi".into(),
                ],
            ),
            (
                "powershell.exe",
                vec!["-NoExit".into(), "-Command".into(), "pi".into()],
            ),
            ("cmd.exe", vec!["/K".into(), "pi".into()]),
        ]
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let script = "pi; exec \"${SHELL:-sh}\"";
        vec![
            (
                "x-terminal-emulator",
                vec!["-e".into(), "sh".into(), "-lc".into(), script.into()],
            ),
            (
                "gnome-terminal",
                vec![
                    "--working-directory".into(),
                    dir.as_os_str().to_os_string(),
                    "--".into(),
                    "sh".into(),
                    "-lc".into(),
                    script.into(),
                ],
            ),
            (
                "konsole",
                vec![
                    "--workdir".into(),
                    dir.as_os_str().to_os_string(),
                    "-e".into(),
                    "sh".into(),
                    "-lc".into(),
                    script.into(),
                ],
            ),
            (
                "xfce4-terminal",
                vec![
                    "--working-directory".into(),
                    dir.as_os_str().to_os_string(),
                    "-e".into(),
                    "sh -lc 'pi; exec \"${SHELL:-sh}\"'".into(),
                ],
            ),
        ]
    }
    #[cfg(target_os = "macos")]
    {
        vec![("osascript", macos_pi_login_osascript_args(dir))]
    }
    #[cfg(not(any(windows, unix)))]
    {
        let _ = dir;
        Vec::new()
    }
}

#[cfg(test)]
mod pi_login_terminal_tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn wo_093_b5_pi_login_terminal_candidates_prevent_command_injection() {
        let semi_dir = Path::new(r"C:\tmp\repo;new-tab cmd.exe /c calc");
        let candidates = pi_login_terminal_command_candidates(semi_dir);
        assert!(!candidates.is_empty());

        #[cfg(windows)]
        {
            let (wt_prog, wt_args) = &candidates[0];
            assert_eq!(*wt_prog, "wt.exe");
            let expected: Vec<std::ffi::OsString> = vec![
                "-d".into(),
                ".".into(),
                "--".into(),
                "powershell.exe".into(),
                "-NoExit".into(),
                "-Command".into(),
                "pi".into(),
            ];
            assert_eq!(wt_args, &expected);
            for arg in wt_args {
                let s = arg.to_string_lossy();
                assert!(
                    !s.contains(';') && !s.contains("calc"),
                    "wt.exe args must never interpolate raw workspace path: {s}"
                );
            }
        }

        // macOS osascript uses `on run argv` + `--` and never interpolates dir into AppleScript.
        let mac_semi = macos_pi_login_osascript_args(Path::new("/tmp/a;b'c\"d"));
        assert!(mac_semi.iter().any(|a| a == "on run argv"));
        assert!(mac_semi.iter().any(|a| a == "do script (item 1 of argv)"));
        assert!(mac_semi.iter().any(|a| a == "--"));
        let last_arg = mac_semi.last().unwrap().to_string_lossy();
        assert!(
            last_arg.ends_with("&& pi"),
            "valid path must pass single-quoted cd + pi via argv: {last_arg}"
        );
        assert!(
            !mac_semi[..mac_semi.len() - 1]
                .iter()
                .any(|a| a.to_string_lossy().contains("a;b")),
            "AppleScript source arguments must never interpolate directory path"
        );

        // Paths containing \n, \r, or \0 must be rejected and fall back strictly to `pi`.
        for bad in [
            Path::new("/tmp/bad\nrm -rf /"),
            Path::new("/tmp/bad\rwhoami"),
            Path::new("/tmp/bad\0id"),
        ] {
            let args = macos_pi_login_osascript_args(bad);
            assert_eq!(
                args.last().map(|a| a.to_string_lossy().into_owned()),
                Some("pi".to_string()),
                "control-char path must fall back strictly to `pi`"
            );
        }
    }
}

#[cfg(test)]
mod runtime_monitor_memory_tests {
    use super::*;

    #[test]
    fn wo_107_memory_history_ring_tracks_cumulative_startup_average_past_overflow_and_main_peak() {
        let mut ring = MemoryHistoryRing::new();
        assert_eq!(ring.sample_count(), 0);
        assert_eq!(ring.total_samples_kib(), 0);
        assert_eq!(ring.average_kib(), None);
        assert_eq!(ring.peak_kib(), None);

        // Push 20 samples of 100 MiB + 5 samples of 200 MiB (overflows MAX_SAMPLES = 20).
        // Ring window alone holds 15x100 + 5x200 => 125 MiB, whereas true startup cumulative
        // average across all 25 samples is (20*100 + 5*200) / 25 = 120.0 MiB.
        for _ in 0..20 {
            ring.push(100 * 1024);
        }
        for _ in 0..5 {
            ring.push(200 * 1024);
        }
        assert_eq!(ring.samples().len(), MemoryHistoryRing::MAX_SAMPLES);
        assert_eq!(ring.sample_count(), 25);
        assert_eq!(ring.total_samples_kib(), 3000 * 1024);
        assert_eq!(ring.average_kib(), Some(120 * 1024));
        assert_eq!(ring.peak_kib(), Some(200 * 1024));

        // Push a main-process spike (250 MiB), then 25 lower samples (80 MiB) so the spike is
        // evicted from the 20-point sparkline window; peak must stay 250 MiB and cumulative
        // average must reflect all 51 samples since startup.
        ring.push(250 * 1024);
        for _ in 0..25 {
            ring.push(80 * 1024);
        }
        assert_eq!(ring.samples().len(), MemoryHistoryRing::MAX_SAMPLES);
        assert_eq!(ring.sample_count(), 51);
        let expected_total: u128 = (3000 + 250 + 25 * 80) * 1024;
        assert_eq!(ring.total_samples_kib(), expected_total);
        assert_eq!(ring.peak_kib(), Some(250 * 1024));
        let expected_avg = ((expected_total + 25) / 51) as u64;
        assert_eq!(ring.average_kib(), Some(expected_avg));

        let subtitle = format_primary_memory_subtitle(4242, ring.average_kib(), ring.peak_kib());
        assert_eq!(
            subtitle,
            format!(
                "Workbench · PID 4242 · 均值 {} · 峰值 250.0 MB",
                MemoryHistoryRing::format_compact_mb(Some(expected_avg))
            )
        );
    }

    #[test]
    fn wo_107_runtime_monitor_rows_bucket_engines_exclusively_and_zero_reclaimed_or_idle() {
        let mib = 1024 * 1024;
        let breakdown = EngineMemoryBreakdown {
            app_pid: 4242,
            app_private_ws_bytes: 87 * mib,
            app_peak_private_ws_bytes: 92 * mib,
            codex_private_ws_bytes: 95 * mib,
            pi_private_ws_bytes: 0,
            agy_private_ws_bytes: 110 * mib,
            mcp_other_private_ws_bytes: 30 * mib,
            codex_pids: vec![100],
            pi_pids: Vec::new(),
            agy_pids: vec![300],
            mcp_other_pids: vec![101, 102],
            filtered_external_tool_pids: 3,
            skipped_pids: 0,
        };
        // Deliberately populate huge legacy aggregate fields to prove rows never read them.
        let readings = MemoryReadings {
            app_private_ws_kib: Some(87 * 1024),
            codex_private_ws_kib: Some(95 * 1024),
            other_children_private_ws_kib: Some(1183 * 1024),
            harness_private_ws_kib: Some(1278 * 1024),
            tree_current_kib: Some(1365 * 1024),
            tree_peak_kib: Some(4727 * 1024),
            active_harness_processes: 9,
        };
        let codex_rep = ProcessReclaimReport {
            process_running: true,
            alive_child_processes: 1,
            ..ProcessReclaimReport::default_for_harness(HarnessKind::Codex)
        };
        let pi_rep = ProcessReclaimReport {
            phase: ReclaimPhase::Reclaimed,
            process_running: false,
            alive_child_processes: 0,
            ..ProcessReclaimReport::default_for_harness(HarnessKind::Pi)
        };
        let agy_rep = ProcessReclaimReport {
            process_running: true,
            alive_child_processes: 1,
            ..ProcessReclaimReport::default_for_harness(HarnessKind::Agy)
        };

        let (rows, badge_count) = build_runtime_monitor_process_rows(
            [codex_rep, pi_rep, agy_rep],
            Some(&breakdown),
            None,
            &readings,
        );
        assert_eq!(badge_count, 4);
        assert_eq!(rows.len(), 4);

        assert_eq!(rows[0].name, "codex");
        assert_eq!(rows[0].pid_text, "100");
        assert_eq!(rows[0].status_text, "运行中");
        assert_eq!(rows[0].mem_text, "95.0 MB");

        assert_eq!(rows[1].name, "pi");
        assert_eq!(rows[1].pid_text, "—");
        assert_eq!(rows[1].status_text, "已回收");
        assert_eq!(rows[1].mem_text, "0.0 MB");

        assert_eq!(rows[2].name, "agy");
        assert_eq!(rows[2].pid_text, "300");
        assert_eq!(rows[2].status_text, "运行中");
        assert_eq!(rows[2].mem_text, "110.0 MB");

        assert_eq!(rows[3].name, "child / MCP");
        assert_eq!(rows[3].pid_text, "101 (+1)");
        assert_eq!(rows[3].status_text, "存活");
        assert_eq!(rows[3].mem_text, "30.0 MB");

        // All engines idle/reclaimed with zero alive PIDs => all report 0.0 MB and no child/MCP row.
        let idle_breakdown = EngineMemoryBreakdown {
            app_pid: 4242,
            app_private_ws_bytes: 87 * mib,
            app_peak_private_ws_bytes: 92 * mib,
            ..EngineMemoryBreakdown::default()
        };
        let (idle_rows, idle_badge) = build_runtime_monitor_process_rows(
            [
                ProcessReclaimReport::default_for_harness(HarnessKind::Codex),
                ProcessReclaimReport {
                    phase: ReclaimPhase::Reclaimed,
                    ..ProcessReclaimReport::default_for_harness(HarnessKind::Pi)
                },
                ProcessReclaimReport {
                    phase: ReclaimPhase::Reclaimed,
                    ..ProcessReclaimReport::default_for_harness(HarnessKind::Agy)
                },
            ],
            Some(&idle_breakdown),
            None,
            &readings,
        );
        assert_eq!(idle_badge, 0);
        assert_eq!(idle_rows.len(), 3);
        for row in &idle_rows {
            assert_eq!(row.pid_text, "—");
            assert_eq!(row.mem_text, "0.0 MB");
        }
    }
}

pub(crate) fn launch_pi_login_terminal(raw_path: Option<&str>) -> Result<&'static str, String> {
    let dir = match raw_path.map(str::trim).filter(|p| !p.is_empty()) {
        Some(path) => navigation::resolve_existing_dir(path)
            .or_else(|_| std::env::current_dir().map_err(|e| e.to_string()))?,
        None => std::env::current_dir().map_err(|e| e.to_string())?,
    };
    let candidates = pi_login_terminal_command_candidates(&dir);
    let mut last_error: Option<(&'static str, std::io::Error)> = None;
    for (program, args) in candidates {
        let mut cmd = std::process::Command::new(program);
        cmd.args(&args).current_dir(&dir);
        #[cfg(windows)]
        if program != "wt.exe" {
            use std::os::windows::process::CommandExt as _;
            const CREATE_NEW_CONSOLE: u32 = 0x0000_0010;
            cmd.creation_flags(CREATE_NEW_CONSOLE);
        }
        match cmd.spawn() {
            Ok(child) => {
                #[cfg(unix)]
                {
                    let mut child = child;
                    std::thread::spawn(move || {
                        let _ = child.wait();
                    });
                }
                #[cfg(not(unix))]
                {
                    drop(child);
                }
                return Ok(program);
            }
            Err(err) => {
                last_error = Some((program, err));
            }
        }
    }
    match last_error {
        Some((program, err)) => Err(format!("无法启动 {program}：{err}")),
        None => Err("当前平台暂不支持打开系统终端".to_string()),
    }
}
