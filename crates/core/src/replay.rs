//! Deterministic zero-process M0 replay fixtures, 60 token/s streaming generator,
//! and frame-time / delta-to-paint latency statistics (M0-12).

use std::path::Path;
use std::time::Instant;

use serde::{Deserialize, Serialize};

use crate::model::{
    DiffHunk, HarnessKind, PayloadBlobKind, ThinkingLevel, ThreadRunState, ThreadSummary,
    ToolCallRecord, ToolPayload, ToolStatus, TranscriptItem, TurnMetrics, UnifiedDiffFile,
    WorkbenchStore, WorkspaceProject,
};
use crate::process::ProcessMemorySample;
use crate::store::{StoreError, WorkbenchDb, unix_epoch_ms};
use crate::theme::ToolCategory;

/// Target token streaming rate for M0 red-team validation (`prototype-plan.md §4`).
pub const DEFAULT_REPLAY_TOKENS_PER_SEC: u32 = 60;
/// Default token count for automated 60 token/s streaming benchmarks (~3.0 seconds).
pub const DEFAULT_BENCH_TOKEN_COUNT: usize = 180;
/// Default thread count for M1-10 long-history memory stress benchmark (`prototype-plan.md §4`).
pub const DEFAULT_STRESS_THREAD_COUNT: usize = 50;
/// Default transcript items per thread for M1-10 stress benchmark (50 × 2,000 = 100,000 items).
pub const DEFAULT_STRESS_ITEMS_PER_THREAD: usize = 2000;
/// Minimum byte length required for each offloaded large unified Diff blob in `payload_blobs`.
pub const STRESS_LARGE_DIFF_MIN_BYTES: usize = 16 * 1024;

/// Deterministic zero-Harness replay scenarios covering every M0 visual & functional state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ReplayScenario {
    /// Full M0 workbench with multi-workspace threads, running turn, pending approvals, and diffs.
    #[default]
    DefaultWorkbench,
    /// Clean blank centered empty state (zero threads opened, for blank-state memory sampling).
    EmptyState,
    /// Active thread focused on pending command/file-change approval cards.
    PendingApproval,
    /// Active thread in `Running` state with live tool output, Markdown, code fences, and Diff.
    Running,
    /// Active thread in `Completed` state.
    Completed,
    /// Active thread highlighting Markdown prose, fenced code blocks, and expanded unified Diff.
    MarkdownCodeDiff,
    /// Default workbench with right panel explicitly collapsed.
    RightPanelCollapsed,
}

impl ReplayScenario {
    pub const ALL: &'static [Self] = &[
        Self::DefaultWorkbench,
        Self::EmptyState,
        Self::PendingApproval,
        Self::Running,
        Self::Completed,
        Self::MarkdownCodeDiff,
        Self::RightPanelCollapsed,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::DefaultWorkbench => "default",
            Self::EmptyState => "empty",
            Self::PendingApproval => "pending-approval",
            Self::Running => "running",
            Self::Completed => "completed",
            Self::MarkdownCodeDiff => "markdown-diff",
            Self::RightPanelCollapsed => "right-collapsed",
        }
    }

    pub fn from_cli_str(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "default" | "workbench" => Some(Self::DefaultWorkbench),
            "empty" | "blank" => Some(Self::EmptyState),
            "pending-approval" | "approval" | "pending" => Some(Self::PendingApproval),
            "running" | "stream" => Some(Self::Running),
            "completed" | "done" => Some(Self::Completed),
            "markdown-diff" | "markdown" | "diff" => Some(Self::MarkdownCodeDiff),
            "right-collapsed" | "collapsed" => Some(Self::RightPanelCollapsed),
            _ => None,
        }
    }

    /// Optional initial right-panel visibility override prescribed by this scenario.
    pub const fn default_right_panel_override(self) -> Option<bool> {
        match self {
            Self::RightPanelCollapsed => Some(false),
            _ => None,
        }
    }

    /// Constructs a deterministic zero-Harness [`WorkbenchStore`] for this scenario.
    pub fn build_store(self) -> WorkbenchStore {
        match self {
            Self::EmptyState => WorkbenchStore::empty_state(),
            Self::DefaultWorkbench | Self::Running | Self::RightPanelCollapsed => {
                WorkbenchStore::with_demo_data()
            }
            Self::PendingApproval => {
                let mut store = WorkbenchStore::with_demo_data();
                store.select_thread("thr-approval-exec", Some("req-approve-cargo-test"));
                store
            }
            Self::Completed => {
                let mut store = WorkbenchStore::with_demo_data();
                store.select_thread("thr-completed-tokens", None);
                store
            }
            Self::MarkdownCodeDiff => {
                let mut store = WorkbenchStore::with_demo_data();
                store.select_thread("thr-m0-layout", None);
                if let Some(thread) = store.active_thread_mut() {
                    for item in &mut thread.transcript {
                        if let TranscriptItem::ToolCall(rec) = item
                            && rec.id == "tool-2"
                        {
                            rec.expanded = true;
                        }
                    }
                }
                store
            }
        }
    }
}

/// One scheduled streaming token chunk emitted by [`StreamReplayGenerator`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplayTokenChunk {
    pub seq: usize,
    /// Target offset from stream start (milliseconds) achieving `tokens_per_sec`.
    pub due_ms: u64,
    pub delta: String,
}

const STREAM_VOCAB_SEGMENTS: &[&str] = &[
    "## 60 token/s 虚拟化流式压测报告\n\n",
    "本回合在**零 Harness 子进程**模式下，",
    "以稳定 `60 token/s` 速率持续推送 Markdown、",
    "中英混排正文、代码块与统一 Diff 增量，",
    "并通过 `StreamDeltaBatcher` 在 `32ms` 窗口内批量合并提交。\n\n",
    "> 关键不变量：用户向上滚离底部时，阅读锚点切换为 `Detached` 并锁死视口；",
    "自动贴底仅在 `AtBottom` 状态触发，且已有文本选区绝不丢失。\n\n",
    "- 测量 `delta_to_paint_ms`：记录首个未落盘增量入队到 GPUI 帧绘制完成延迟\n",
    "- 测量 `frame_time_ms`：记录流式刷新期间连续渲染帧间隔（p50 / p95 / max）\n",
    "- 同步采集 Windows 原生 `PrivateWorkingSetSize` 对照 `<= 100 MiB` 目标\n\n",
    "```rust\n",
    "pub fn verify_stream_budget(p95_frame_ms: f64, private_ws_mib: f64) -> bool {\n",
    "    // 保持 60Hz 流畅帧时与可控私有工作集驻留\n",
    "    let frame_ok = p95_frame_ms <= 33.3;\n",
    "    let mem_ok = private_ws_mib <= 100.0;\n",
    "    frame_ok && mem_ok\n",
    "}\n",
    "```\n\n",
    "```diff\n",
    "@@ -92,6 +92,9 @@ impl UnifiedDiffFile {\n",
    "-    if line.starts_with(\"--- \") || line.starts_with(\"+++ \") {\n",
    "+    if current_hunk.is_none()\n",
    "+        && (line.starts_with(\"--- \") || line.starts_with(\"+++ \"))\n",
    "+    {\n",
    "         continue;\n",
    "     }\n",
    "```\n\n",
    "1. 右栏在「信息」「改动」之间切换时固定宽度零抖动。\n",
    "2. 微软拼音组合输入期间按 `Enter` 仅完成上屏，绝不提前发送。\n",
    "3. 回放结束后所有流式块闭合，代码块支持整块复制与段内精确划选。\n\n",
];

/// Deterministic generator emitting rich Markdown/code/Diff chunks at a target `tokens_per_sec`.
#[derive(Debug, Clone)]
pub struct StreamReplayGenerator {
    pub tokens_per_sec: u32,
    pub total_tokens: usize,
}

impl StreamReplayGenerator {
    pub fn new(tokens_per_sec: u32, total_tokens: usize) -> Self {
        Self {
            tokens_per_sec: tokens_per_sec.max(1),
            total_tokens,
        }
    }

    pub fn default_60tps() -> Self {
        Self::new(DEFAULT_REPLAY_TOKENS_PER_SEC, DEFAULT_BENCH_TOKEN_COUNT)
    }

    /// Produces the full deterministic schedule of token deltas to emit.
    pub fn generate(&self) -> Vec<ReplayTokenChunk> {
        let mut chunks = Vec::with_capacity(self.total_tokens);
        for seq in 0..self.total_tokens {
            let due_ms = ((seq as u64) * 1000) / (self.tokens_per_sec as u64);
            let segment = STREAM_VOCAB_SEGMENTS[seq % STREAM_VOCAB_SEGMENTS.len()];
            let delta = if seq > 0 && seq.is_multiple_of(STREAM_VOCAB_SEGMENTS.len()) {
                format!("\n### 压测段 #{}\n\n{segment}", seq / STREAM_VOCAB_SEGMENTS.len() + 1)
            } else {
                segment.to_string()
            };
            chunks.push(ReplayTokenChunk { seq, due_ms, delta });
        }
        chunks
    }
}

/// Percentile summary (in milliseconds) computed from measured durations.
#[derive(Debug, Clone, PartialEq)]
pub struct LatencySummary {
    pub count: usize,
    pub min_ms: f64,
    pub avg_ms: f64,
    pub p50_ms: f64,
    pub p95_ms: f64,
    pub p99_ms: f64,
    pub max_ms: f64,
}

impl LatencySummary {
    pub fn from_samples(samples: &[f64]) -> Self {
        let mut sorted: Vec<f64> = samples
            .iter()
            .copied()
            .filter(|v| v.is_finite() && *v >= 0.0)
            .collect();
        if sorted.is_empty() {
            return Self {
                count: 0,
                min_ms: 0.0,
                avg_ms: 0.0,
                p50_ms: 0.0,
                p95_ms: 0.0,
                p99_ms: 0.0,
                max_ms: 0.0,
            };
        }
        sorted.sort_by(|a, b| a.total_cmp(b));
        let count = sorted.len();
        let sum: f64 = sorted.iter().sum();
        Self {
            count,
            min_ms: sorted[0],
            avg_ms: sum / (count as f64),
            p50_ms: nearest_rank_percentile(&sorted, 0.50),
            p95_ms: nearest_rank_percentile(&sorted, 0.95),
            p99_ms: nearest_rank_percentile(&sorted, 0.99),
            max_ms: sorted[count - 1],
        }
    }

    pub fn to_json_object(&self) -> String {
        format!(
            concat!(
                "{{\n",
                "  \"count\": {},\n",
                "  \"min_ms\": {:.3},\n",
                "  \"avg_ms\": {:.3},\n",
                "  \"p50_ms\": {:.3},\n",
                "  \"p95_ms\": {:.3},\n",
                "  \"p99_ms\": {:.3},\n",
                "  \"max_ms\": {:.3}\n",
                "}}"
            ),
            self.count,
            self.min_ms,
            self.avg_ms,
            self.p50_ms,
            self.p95_ms,
            self.p99_ms,
            self.max_ms,
        )
    }
}

fn nearest_rank_percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let rank = ((sorted.len() as f64) * p).ceil() as usize;
    let idx = rank.saturating_sub(1).min(sorted.len() - 1);
    sorted[idx]
}

/// Real-time statistics collector for the M0 60 token/s streaming replay benchmark.
#[derive(Debug, Clone, Default)]
pub struct ReplayBenchStats {
    pub target_tokens_per_sec: u32,
    pub total_tokens: usize,
    pub total_batches_committed: usize,
    pub total_bytes_streamed: usize,
    pub duration_ms: f64,
    pub frame_times_ms: Vec<f64>,
    pub delta_to_paint_ms: Vec<f64>,
}

impl ReplayBenchStats {
    pub fn new(target_tokens_per_sec: u32) -> Self {
        Self {
            target_tokens_per_sec: target_tokens_per_sec.max(1),
            ..Self::default()
        }
    }

    pub fn record_token(&mut self, bytes: usize) {
        self.total_tokens += 1;
        self.total_bytes_streamed += bytes;
    }

    pub fn record_batch_commit(&mut self) {
        self.total_batches_committed += 1;
    }

    pub fn record_frame_ms(&mut self, ms: f64) {
        if ms.is_finite() && ms >= 0.0 {
            self.frame_times_ms.push(ms);
        }
    }

    pub fn record_delta_to_paint_ms(&mut self, ms: f64) {
        if ms.is_finite() && ms >= 0.0 {
            self.delta_to_paint_ms.push(ms);
        }
    }

    pub fn finish(&mut self, duration_ms: f64) {
        self.duration_ms = if duration_ms.is_finite() && duration_ms >= 0.0 {
            duration_ms
        } else {
            0.0
        };
    }

    pub fn effective_tokens_per_sec(&self) -> f64 {
        if self.duration_ms <= 0.0 {
            0.0
        } else {
            (self.total_tokens as f64) / (self.duration_ms / 1000.0)
        }
    }

    pub fn frame_summary(&self) -> LatencySummary {
        LatencySummary::from_samples(&self.frame_times_ms)
    }

    pub fn delta_to_paint_summary(&self) -> LatencySummary {
        LatencySummary::from_samples(&self.delta_to_paint_ms)
    }

    /// Formats the complete real benchmark report as pretty JSON.
    pub fn to_json_report(
        &self,
        scenario: ReplayScenario,
        memory_before: Option<&ProcessMemorySample>,
        memory_peak_private_ws_bytes: Option<u64>,
        memory_after: Option<&ProcessMemorySample>,
    ) -> String {
        let frame_json = indent_json(&self.frame_summary().to_json_object(), 2);
        let d2p_json = indent_json(&self.delta_to_paint_summary().to_json_object(), 2);
        let before_json = memory_before
            .map(|m| indent_json(&m.to_json_object(), 2))
            .unwrap_or_else(|| "null".to_string());
        let after_json = memory_after
            .map(|m| indent_json(&m.to_json_object(), 2))
            .unwrap_or_else(|| "null".to_string());
        let peak_mib_json = memory_peak_private_ws_bytes
            .map(|b| format!("{:.2}", (b as f64) / (1024.0 * 1024.0)))
            .unwrap_or_else(|| "null".to_string());

        format!(
            concat!(
                "{{\n",
                "  \"scenario\": \"{}\",\n",
                "  \"target_tokens_per_sec\": {},\n",
                "  \"total_tokens\": {},\n",
                "  \"total_batches_committed\": {},\n",
                "  \"total_bytes_streamed\": {},\n",
                "  \"duration_ms\": {:.2},\n",
                "  \"effective_tokens_per_sec\": {:.2},\n",
                "  \"frame_time_ms\": {},\n",
                "  \"delta_to_paint_ms\": {},\n",
                "  \"memory_before\": {},\n",
                "  \"memory_peak_private_ws_mib\": {},\n",
                "  \"memory_after\": {}\n",
                "}}\n"
            ),
            scenario.as_str(),
            self.target_tokens_per_sec,
            self.total_tokens,
            self.total_batches_committed,
            self.total_bytes_streamed,
            self.duration_ms,
            self.effective_tokens_per_sec(),
            frame_json,
            d2p_json,
            before_json,
            peak_mib_json,
            after_json,
        )
    }
}

/// Helper to check whether a store scenario satisfies M0's zero-Harness invariant.
pub fn verify_zero_process_store(store: &WorkbenchStore) -> bool {
    store.memory_readings.active_harness_processes == 0
        && store.memory_readings.harness_private_ws_kib.is_none()
}

/// Helper indicating whether a scenario's active thread is in `Running` state.
pub fn scenario_has_running_active_thread(scenario: ReplayScenario) -> bool {
    matches!(
        scenario.build_store().active_thread().map(|t| &t.state),
        Some(ThreadRunState::Running { .. })
    )
}

/// Summary emitted after generating an M1-10 SQLite stress dataset (default 50 × 2,000 = 100,000 items).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StressDbReport {
    pub db_path: String,
    pub workspace_count: usize,
    pub thread_count: usize,
    pub items_per_thread: usize,
    pub total_transcript_items: usize,
    pub large_diff_blob_count: usize,
    pub min_large_diff_blob_bytes: usize,
    pub generation_ms: u64,
    pub db_file_size_bytes: u64,
}

impl StressDbReport {
    pub fn to_json_pretty(&self) -> String {
        serde_json::to_string_pretty(self).unwrap_or_else(|_| "{}".to_string())
    }
}

/// Complete real-process telemetry report emitted by `workbench.exe --stress-m1-out` (`M1-10`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct M1StressBenchReport {
    pub db_path: String,
    pub stress_generated_inline: bool,
    pub thread_count: usize,
    pub total_transcript_items: usize,
    pub initial_resident_transcript_threads: usize,
    pub threads_switched: usize,
    pub diffs_expanded: usize,
    pub diff_blob_bytes_loaded: Vec<usize>,
    pub max_resident_transcript_threads: usize,
    pub final_resident_transcript_threads: usize,
    pub final_cached_payload_slices: usize,
    pub reclaim_phase: String,
    pub reclaim_message: String,
    pub job_alive_child_processes: usize,
    pub settle_secs: u64,
    pub target_idle_private_ws_mib: f64,
    pub cold_start_memory: ProcessMemorySample,
    pub peak_memory: ProcessMemorySample,
    pub settled_memory: ProcessMemorySample,
    pub cold_start_private_ws_mib: f64,
    pub peak_private_ws_mib: f64,
    pub settled_private_ws_mib: f64,
    pub within_100_mib_target: bool,
    pub job_zero_children_verified: bool,
}

impl M1StressBenchReport {
    pub fn to_json_pretty(&self) -> String {
        serde_json::to_string_pretty(self).unwrap_or_else(|_| "{}".to_string())
    }
}

/// Generates a deterministic SQLite stress database at `db_path` with `thread_count` sessions
/// × `items_per_thread` transcript items (default 50 × 2,000 = 100,000 rows) in a single
/// transaction, including multiple >16 KiB multi-file unified Diffs offloaded to `payload_blobs`.
pub fn generate_stress_sqlite_db(
    db_path: &Path,
    thread_count: usize,
    items_per_thread: usize,
) -> Result<StressDbReport, StoreError> {
    if thread_count == 0 || items_per_thread == 0 {
        return Err(StoreError::InvalidInput(
            "thread_count and items_per_thread must both be >= 1".into(),
        ));
    }

    let started_at = Instant::now();
    // Ensure fresh deterministic DB without stale WAL/SHM remnants.
    for suffix in ["", "-wal", "-shm"] {
        let candidate = if suffix.is_empty() {
            db_path.to_path_buf()
        } else {
            let mut os = db_path.as_os_str().to_os_string();
            os.push(suffix);
            std::path::PathBuf::from(os)
        };
        if candidate.exists() {
            let _ = std::fs::remove_file(&candidate);
        }
    }

    let mut db = WorkbenchDb::open(db_path)?;
    let now_ms = unix_epoch_ms();
    let workspace_specs = [
        ("ws-stress-01", r"D:\WorkSpace\Stress\gpui-workbench-core"),
        ("ws-stress-02", r"D:\WorkSpace\Stress\codex-protocol-engine"),
        ("ws-stress-03", r"D:\WorkSpace\Stress\sqlite-blob-paginator"),
        ("ws-stress-04", r"D:\WorkSpace\Stress\windows-job-supervisor"),
        ("ws-stress-05", r"D:\WorkSpace\Stress\diff-renderer-lab"),
    ];
    let projects: Vec<(WorkspaceProject, i64)> = workspace_specs
        .iter()
        .enumerate()
        .map(|(idx, (id, path))| {
            (
                WorkspaceProject::from_local_path(*id, path),
                now_ms - (idx as i64) * 60_000,
            )
        })
        .collect();

    let mut threads = Vec::with_capacity(thread_count);
    for t_idx in 0..thread_count {
        let ws = &projects[t_idx % projects.len()].0;
        let updated_at_ms = now_ms - (t_idx as i64) * 30_000;
        threads.push(ThreadSummary {
            id: format!("thr-stress-{:03}", t_idx + 1),
            workspace_id: ws.id.clone(),
            title: format!("压测会话 #{:02} · 长历史分页与大 Diff 内存回收验证", t_idx + 1),
            harness: HarnessKind::Codex,
            native_session_id: Some(format!("codex-stress-session-{:03}", t_idx + 1)),
            model_id: Some("gpt-6-luna".to_string()),
            thinking_level: Some(ThinkingLevel::High),
            state: ThreadRunState::Completed,
            updated_label: "刚刚".to_string(),
            updated_at_ms,
            turn_metrics: TurnMetrics {
                elapsed_secs: Some(18 + (t_idx as u64 % 25)),
                context_used_tokens: Some(42_000 + (t_idx as u64) * 512),
                context_window_tokens: Some(200_000),
            },
            pending_interactions: Vec::new(),
            transcript: Vec::new(),
            archived_history_pages: Vec::new(),
            total_transcript_items: items_per_thread,
            earliest_loaded_seq: None,
            latest_loaded_seq: None,
            has_older_history: true,
            has_newer_history: false,
            transcript_loaded: false,
            turn_changes: Vec::new(),
            has_unread_changes: false,
            parent_thread_id: None,
            delegation_request_id: None,
            delegation_phase: None,
            permission_mode: None,
        });
    }

    let mut large_diff_blob_count = 0usize;
    let mut min_large_diff_blob_bytes = usize::MAX;
    let tail_diff_seq = items_per_thread.saturating_sub(2).max(1);
    let mid_diff_seq = (items_per_thread >= 200).then_some(items_per_thread / 2);

    db.bulk_seed_stress_dataset(&projects, &threads, |writer, t_idx, thread| {
        let base_ts = thread.updated_at_ms - (items_per_thread as i64) * 100;
        let tail_diff_raw = build_large_stress_unified_diff(t_idx, "tail");
        let tail_diff_files = UnifiedDiffFile::parse_multi_file_unified_diff(&tail_diff_raw, true);
        let tail_preview_files = build_compact_diff_preview(&tail_diff_files);

        for seq in 1..=items_per_thread {
            let item_ts = base_ts + (seq as i64) * 100;
            if seq == tail_diff_seq {
                let item_id = format!("stress-diff-tail-{:03}", t_idx + 1);
                let tool = TranscriptItem::tool_call(ToolCallRecord {
                    id: item_id.clone(),
                    category: ToolCategory::Edit,
                    tool_name: "edit".to_string(),
                    summary: format!(
                        "重构压测模块 #{:02}（多文件大 Diff · {:.1} KiB，展开按需加载）",
                        t_idx + 1,
                        (tail_diff_raw.len() as f64) / 1024.0
                    ),
                    status: ToolStatus::Succeeded,
                    line_count: None,
                    duration_ms: Some(340),
                    payload: ToolPayload::Diff {
                        files: tail_preview_files.clone(),
                    },
                    expanded: false,
                });
                writer.insert_item(&thread.id, seq as i64, &tool, item_ts)?;
                writer.insert_blob(
                    &item_id,
                    &thread.id,
                    PayloadBlobKind::UnifiedDiff,
                    &tail_diff_raw,
                    item_ts,
                )?;
                large_diff_blob_count += 1;
                min_large_diff_blob_bytes = min_large_diff_blob_bytes.min(tail_diff_raw.len());
                continue;
            }

            if mid_diff_seq == Some(seq) {
                let mid_diff_raw = build_large_stress_unified_diff(t_idx, "mid");
                let mid_diff_files =
                    UnifiedDiffFile::parse_multi_file_unified_diff(&mid_diff_raw, true);
                let mid_preview_files = build_compact_diff_preview(&mid_diff_files);
                let item_id = format!("stress-diff-mid-{:03}", t_idx + 1);
                let tool = TranscriptItem::tool_call(ToolCallRecord {
                    id: item_id.clone(),
                    category: ToolCategory::Edit,
                    tool_name: "edit".to_string(),
                    summary: format!(
                        "历史大补丁 #{:02}（{:.1} KiB，已外置 payload_blobs）",
                        t_idx + 1,
                        (mid_diff_raw.len() as f64) / 1024.0
                    ),
                    status: ToolStatus::Succeeded,
                    line_count: None,
                    duration_ms: Some(410),
                    payload: ToolPayload::Diff {
                        files: mid_preview_files,
                    },
                    expanded: false,
                });
                writer.insert_item(&thread.id, seq as i64, &tool, item_ts)?;
                writer.insert_blob(
                    &item_id,
                    &thread.id,
                    PayloadBlobKind::UnifiedDiff,
                    &mid_diff_raw,
                    item_ts,
                )?;
                large_diff_blob_count += 1;
                min_large_diff_blob_bytes = min_large_diff_blob_bytes.min(mid_diff_raw.len());
                continue;
            }

            let item = match seq % 4 {
                1 => TranscriptItem::user(
                    format!("s-{:03}-u-{seq}", t_idx + 1),
                    format!(
                        "请核对会话 #{:02} 第 {seq} 轮的虚拟化滚动锚点、SQLite 分页与缓存回收指标。",
                        t_idx + 1
                    ),
                    "14:00",
                ),
                2 => TranscriptItem::tool_call(ToolCallRecord {
                    id: format!("s-{:03}-t-{seq}", t_idx + 1),
                    category: if seq % 8 == 2 {
                        ToolCategory::Read
                    } else {
                        ToolCategory::Exec
                    },
                    tool_name: if seq % 8 == 2 {
                        "read".to_string()
                    } else {
                        "bash".to_string()
                    },
                    summary: format!("检查模块 #{:02} · 步骤 #{seq}", t_idx + 1),
                    status: ToolStatus::Succeeded,
                    line_count: Some(48),
                    duration_ms: Some(85),
                    payload: if seq % 8 == 2 {
                        ToolPayload::ReadResult {
                            path: format!("crates/core/src/module_{:02}.rs", t_idx + 1),
                            line_range: Some("L1-L48".to_string()),
                            preview: format!(
                                "pub fn check_step_{seq}() -> bool {{ true }} // thread {:02}",
                                t_idx + 1
                            ),
                        }
                    } else {
                        ToolPayload::Command {
                            command: format!("cargo test -p workbench-core step_{seq}"),
                            output: format!("test step_{seq} ... ok (0.01s)"),
                            exit_code: Some(0),
                            cwd: Some(r"D:\WorkSpace\Stress\gpui-workbench-core".to_string()),
                        }
                    },
                    expanded: false,
                }),
                3 => TranscriptItem::assistant(
                    format!("s-{:03}-a-{seq}", t_idx + 1),
                    format!(
                        "已完成第 **{seq}** 轮核验（会话 #{:02}）：`evict_inactive_thread_caches` 仅保留当前活跃线程尾页，其余历史与大 Diff 保持按需读取。",
                        t_idx + 1
                    ),
                    "14:01",
                    false,
                ),
                _ => TranscriptItem::assistant(
                    format!("s-{:03}-c-{seq}", t_idx + 1),
                    format!(
                        "```rust\npub const STRESS_THREAD_{}_STEP_{seq}: usize = {seq};\n```",
                        t_idx + 1
                    ),
                    "14:02",
                    false,
                ),
            };
            writer.insert_item(&thread.id, seq as i64, &item, item_ts)?;
        }
        Ok(())
    })?;

    drop(db);
    let db_file_size_bytes = std::fs::metadata(db_path).map(|m| m.len()).unwrap_or(0);
    if min_large_diff_blob_bytes == usize::MAX {
        min_large_diff_blob_bytes = 0;
    }

    Ok(StressDbReport {
        db_path: db_path.to_string_lossy().replace('\\', "/"),
        workspace_count: projects.len(),
        thread_count,
        items_per_thread,
        total_transcript_items: thread_count.saturating_mul(items_per_thread),
        large_diff_blob_count,
        min_large_diff_blob_bytes,
        generation_ms: started_at.elapsed().as_millis() as u64,
        db_file_size_bytes,
    })
}

fn build_large_stress_unified_diff(thread_idx: usize, tag: &str) -> String {
    let mut out = String::with_capacity(24 * 1024);
    for file_idx in 0..2 {
        let rel_path = format!(
            "crates/core/src/stress_{tag}_t{:03}_f{}.rs",
            thread_idx + 1,
            file_idx + 1
        );
        out.push_str(&format!("diff --git a/{rel_path} b/{rel_path}\n"));
        out.push_str(&format!("--- a/{rel_path}\n"));
        out.push_str(&format!("+++ b/{rel_path}\n"));
        let line_pairs = 68usize;
        let old_lines = line_pairs * 2 + 1;
        let new_lines = line_pairs * 2 + 1;
        out.push_str(&format!(
            "@@ -1,{old_lines} +1,{new_lines} @@ impl StressCacheEvictionT{:03}F{} {{\n",
            thread_idx + 1,
            file_idx + 1
        ));
        out.push_str(" pub fn verify_eviction_and_blob_slice_budget(limit: usize) -> usize {\n");
        for i in 0..line_pairs {
            out.push_str(&format!(
                "-    let legacy_slot_{i:03} = cached_resident_bytes(thread_{:03}, file_{}, {i}); // before eviction\n",
                thread_idx + 1,
                file_idx + 1
            ));
            out.push_str(&format!(
                "+    let paged_slot_{i:03} = read_payload_slice_on_demand(thread_{:03}, file_{}, {i}, limit);\n",
                thread_idx + 1,
                file_idx + 1
            ));
        }
        out.push_str(" }\n");
    }
    debug_assert!(
        out.len() > STRESS_LARGE_DIFF_MIN_BYTES,
        "generated stress diff must exceed 16 KiB, got {} bytes",
        out.len()
    );
    out
}

fn build_compact_diff_preview(files: &[UnifiedDiffFile]) -> Vec<UnifiedDiffFile> {
    files
        .iter()
        .map(|f| UnifiedDiffFile {
            path: f.path.clone(),
            hunks: f
                .hunks
                .iter()
                .take(1)
                .map(|h| DiffHunk {
                    header: h.header.clone(),
                    lines: h.lines.iter().take(8).cloned().collect(),
                })
                .collect(),
            additions: f.additions,
            deletions: f.deletions,
            confirmed: f.confirmed,
        })
        .collect()
}

fn indent_json(json: &str, spaces: usize) -> String {
    let prefix = " ".repeat(spaces);
    let mut lines = json.lines();
    let Some(first) = lines.next() else {
        return String::new();
    };
    let mut out = String::from(first);
    for line in lines {
        out.push('\n');
        out.push_str(&prefix);
        out.push_str(line);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::StreamDeltaBatcher;

    #[test]
    fn replay_scenarios_cover_all_m0_states_with_zero_harness_processes() {
        for &scenario in ReplayScenario::ALL {
            assert_eq!(ReplayScenario::from_cli_str(scenario.as_str()), Some(scenario));
            let store = scenario.build_store();
            assert!(
                verify_zero_process_store(&store),
                "scenario {:?} must run with zero Harness processes",
                scenario
            );
        }

        let empty = ReplayScenario::EmptyState.build_store();
        assert!(empty.is_empty_state());
        assert!(empty.threads.is_empty());

        let approval = ReplayScenario::PendingApproval.build_store();
        assert_eq!(approval.active_thread_id.as_deref(), Some("thr-approval-exec"));
        assert_eq!(
            approval.focused_interaction_id.as_deref(),
            Some("req-approve-cargo-test")
        );
        assert!(approval.active_thread().unwrap().has_pending_interactions());

        assert!(scenario_has_running_active_thread(ReplayScenario::Running));

        let completed = ReplayScenario::Completed.build_store();
        assert_eq!(
            completed.active_thread().unwrap().state,
            ThreadRunState::Completed
        );

        assert_eq!(
            ReplayScenario::RightPanelCollapsed.default_right_panel_override(),
            Some(false)
        );
    }

    #[test]
    fn stream_replay_generator_60tps_feeds_batcher_losslessly() {
        let generator = StreamReplayGenerator::new(60, 120);
        let chunks = generator.generate();
        assert_eq!(chunks.len(), 120);
        assert_eq!(chunks[0].due_ms, 0);
        // 119 tokens at 60 token/s => 119 * 1000 / 60 = 1983 ms
        assert_eq!(chunks[119].due_ms, 1983);

        let mut store = ReplayScenario::Running.build_store();
        let mut batcher = StreamDeltaBatcher::default();
        let mut stats = ReplayBenchStats::new(60);
        let mut expected_text = String::new();

        for chunk in &chunks {
            expected_text.push_str(&chunk.delta);
            stats.record_token(chunk.delta.len());
            for batch in batcher.push_delta("thr-m0-layout", "bench-item-1", &chunk.delta, chunk.due_ms)
            {
                assert!(store.apply_stream_batch(&batch).is_some());
                stats.record_batch_commit();
            }
        }
        if let Some(tail) = batcher.flush_now() {
            assert!(store.apply_stream_batch(&tail).is_some());
            stats.record_batch_commit();
        }
        stats.finish(chunks.last().unwrap().due_ms as f64);

        let thread = store.active_thread().unwrap();
        let streamed = thread.transcript.last().unwrap();
        assert_eq!(streamed.id(), "bench-item-1");
        assert_eq!(streamed.copyable_message_text(), Some(expected_text.as_str()));
        assert!(expected_text.contains("```rust"));
        assert!(expected_text.contains("```diff"));
        assert_eq!(stats.total_tokens, 120);
        assert!(stats.total_batches_committed > 0);
        assert!(stats.total_batches_committed < stats.total_tokens);
        assert!((stats.effective_tokens_per_sec() - 60.5).abs() < 1.5);
    }

    #[test]
    fn replay_bench_stats_computes_exact_percentiles_and_valid_json() {
        let mut stats = ReplayBenchStats::new(60);
        for v in [4.0, 8.0, 12.0, 16.0, 20.0, 24.0, 28.0, 32.0, 36.0, 40.0] {
            stats.record_frame_ms(v);
        }
        for v in [10.0, 15.0, 20.0, 35.0] {
            stats.record_delta_to_paint_ms(v);
        }
        stats.record_token(32);
        stats.record_batch_commit();
        stats.finish(1000.0);

        let frames = stats.frame_summary();
        assert_eq!(frames.count, 10);
        assert_eq!(frames.min_ms, 4.0);
        assert_eq!(frames.avg_ms, 22.0);
        assert_eq!(frames.p50_ms, 20.0);
        assert_eq!(frames.p95_ms, 40.0);
        assert_eq!(frames.max_ms, 40.0);

        let d2p = stats.delta_to_paint_summary();
        assert_eq!(d2p.count, 4);
        assert_eq!(d2p.p50_ms, 15.0);
        assert_eq!(d2p.p95_ms, 35.0);

        let json = stats.to_json_report(ReplayScenario::Running, None, Some(52 * 1024 * 1024), None);
        assert!(json.contains("\"scenario\": \"running\""));
        assert!(json.contains("\"p50_ms\": 20.000"));
        assert!(json.contains("\"memory_peak_private_ws_mib\": 52.00"));
    }

    #[test]
    fn generate_stress_sqlite_db_creates_50x2000_dataset_with_large_diffs_and_evicts_caches_on_switch()
    {
        use crate::model::{
            DEFAULT_THREAD_SEARCH_PAGE_SIZE, DEFAULT_TRANSCRIPT_PAGE_SIZE, PayloadSliceRange,
        };

        let dir = std::env::temp_dir().join(format!(
            "gpui-workbench-m110-stress-test-{}-{}",
            std::process::id(),
            unix_epoch_ms()
        ));
        let db_path = dir.join("stress-50x2000.db");

        let report = generate_stress_sqlite_db(
            &db_path,
            DEFAULT_STRESS_THREAD_COUNT,
            DEFAULT_STRESS_ITEMS_PER_THREAD,
        )
        .expect("50x2000 stress DB generation succeeds");
        assert_eq!(report.thread_count, 50);
        assert_eq!(report.items_per_thread, 2000);
        assert_eq!(report.total_transcript_items, 100_000);
        assert!(
            report.large_diff_blob_count >= 50,
            "expected >= 50 large diff blobs, got {}",
            report.large_diff_blob_count
        );
        assert!(
            report.min_large_diff_blob_bytes > STRESS_LARGE_DIFF_MIN_BYTES,
            "expected every large diff blob > 16 KiB, got {} bytes",
            report.min_large_diff_blob_bytes
        );
        assert!(report.db_file_size_bytes > 0);

        // Cold open via WorkbenchDb + WorkbenchStore -> zero transcripts resident initially.
        let db = WorkbenchDb::open(&db_path).expect("reopen stress DB");
        let snapshot = db
            .load_initial_snapshot(DEFAULT_THREAD_SEARCH_PAGE_SIZE, unix_epoch_ms())
            .expect("load initial snapshot");
        let mut store = WorkbenchStore::empty_for_persistence();
        store.apply_initial_snapshot(snapshot);
        assert_eq!(store.threads.len(), 50);
        assert_eq!(
            store.threads.iter().filter(|t| t.transcript_loaded).count(),
            0
        );
        assert_eq!(
            store
                .threads
                .iter()
                .map(|t| t.total_transcript_items)
                .sum::<usize>(),
            100_000
        );

        // Switch 10 threads & expand 5 large Diffs (>16 KiB from payload_blobs), verifying cache eviction.
        let targets: Vec<String> = store.threads.iter().take(10).map(|t| t.id.clone()).collect();
        let mut diffs_expanded = 0usize;
        for (idx, tid) in targets.iter().enumerate() {
            assert!(store.select_thread(tid, None));
            if idx > 0 {
                let prev_tid = &targets[idx - 1];
                let prev = store
                    .threads
                    .iter()
                    .find(|t| t.id == *prev_tid)
                    .expect("previous thread summary kept");
                assert!(
                    !prev.transcript_loaded && prev.transcript.is_empty(),
                    "select_thread must immediately evict previous thread's transcript cache"
                );
                assert!(
                    store.payload_slices.is_empty(),
                    "select_thread must evict previous thread's loaded Diff payload slices"
                );
            }
            let meta = db
                .get_thread_metadata(tid, unix_epoch_ms())
                .unwrap()
                .unwrap();
            let tail = db
                .load_transcript_tail(tid, DEFAULT_TRANSCRIPT_PAGE_SIZE)
                .unwrap();
            assert_eq!(tail.items.len(), DEFAULT_TRANSCRIPT_PAGE_SIZE);
            assert!(tail.has_more);
            assert!(
                tail.payload_blobs
                    .iter()
                    .any(|b| b.kind == PayloadBlobKind::UnifiedDiff
                        && b.byte_len > STRESS_LARGE_DIFF_MIN_BYTES),
                "thread {tid} tail page must expose a >16 KiB UnifiedDiff blob meta"
            );

            let _ = store.apply_thread_tail_page(meta, tail, None);
            assert_eq!(
                store.threads.iter().filter(|t| t.transcript_loaded).count(),
                1,
                "at most 1 thread transcript may stay resident after thread switch"
            );

            if diffs_expanded < 5 {
                let blob_item_id = store
                    .payload_blob_metas
                    .values()
                    .find(|m| {
                        m.thread_id == *tid
                            && m.kind == PayloadBlobKind::UnifiedDiff
                            && m.byte_len > STRESS_LARGE_DIFF_MIN_BYTES
                    })
                    .expect("large diff blob meta present")
                    .item_id
                    .clone();
                let slice = db
                    .read_payload_slice(
                        tid,
                        &blob_item_id,
                        PayloadSliceRange::Bytes {
                            offset: 0,
                            limit: 32 * 1024,
                        },
                    )
                    .unwrap()
                    .expect("read large diff blob slice");
                assert!(slice.total_bytes > STRESS_LARGE_DIFF_MIN_BYTES);
                assert!(store.apply_payload_slice(slice).is_some());

                let active = store.active_thread().unwrap();
                let expanded_tool = active
                    .transcript
                    .iter()
                    .find_map(|it| match it {
                        TranscriptItem::ToolCall(rec) if rec.id == blob_item_id => Some(rec),
                        _ => None,
                    })
                    .expect("diff tool record present");
                let (additions, deletions) = expanded_tool
                    .diff_stats()
                    .expect("parsed multi-file unified diff stats");
                assert!(
                    additions > 100 && deletions > 100,
                    "expected >100 additions & deletions from >16 KiB diff, got +{additions} -{deletions}"
                );
                diffs_expanded += 1;
            }
        }
        assert_eq!(diffs_expanded, 5);
        // After switching through threads 5..10 (which did not load payload slices), earlier slices were evicted.
        assert!(store.payload_slices.is_empty());

        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
