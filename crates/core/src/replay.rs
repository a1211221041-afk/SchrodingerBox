//! Deterministic zero-process M0 replay fixtures, 60 token/s streaming generator,
//! and frame-time / delta-to-paint latency statistics (M0-12).

use crate::model::{ThreadRunState, TranscriptItem, WorkbenchStore};
use crate::process::ProcessMemorySample;

/// Target token streaming rate for M0 red-team validation (`prototype-plan.md §4`).
pub const DEFAULT_REPLAY_TOKENS_PER_SEC: u32 = 60;
/// Default token count for automated 60 token/s streaming benchmarks (~3.0 seconds).
pub const DEFAULT_BENCH_TOKEN_COUNT: usize = 180;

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
}
