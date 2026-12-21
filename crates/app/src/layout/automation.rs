use std::path::PathBuf;
use std::time::{Duration, Instant};

use gpui::{Context, Window};
use workbench_core::model::{PayloadBlobKind, TranscriptItem};
use workbench_core::process::{ProcessMemorySample, sample_current_process_memory};
use workbench_core::replay::{
    M1StressBenchReport, ReplayScenario, STRESS_LARGE_DIFF_MIN_BYTES, StreamReplayGenerator,
};

use super::{ActiveReplayBench, WorkbenchShell};

impl WorkbenchShell {
    pub(super) fn spawn_automated_m1_stress(
        &mut self,
        db_path: PathBuf,
        stress_generated_inline: bool,
        settle_secs: u64,
        out_path: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.replay_stream_task = Some(cx.spawn_in(window, async move |weak, cx| {
            // 1. Wait for CoreRuntime cold-start InitialStateLoaded snapshot (zero transcripts loaded).
            let load_deadline = Instant::now() + Duration::from_secs(20);
            loop {
                let loaded = weak
                    .update(cx, |this, _| this.initial_state_loaded)
                    .unwrap_or(false);
                if loaded || Instant::now() >= load_deadline {
                    break;
                }
                cx.background_executor()
                    .timer(Duration::from_millis(25))
                    .await;
            }

            // Allow initial GPUI Direct3D swapchain + DirectWrite layout to settle.
            cx.background_executor()
                .timer(Duration::from_millis(500))
                .await;

            let Some(cold_start_memory) = sample_memory_or_log("cold start") else {
                let _ = weak.update(cx, |_, cx| cx.quit());
                return;
            };
            let mut peak_memory = cold_start_memory.clone();

            let Ok((
                thread_count,
                total_transcript_items,
                initial_resident_transcript_threads,
                target_thread_ids,
            )) = weak.update(cx, |this, _| {
                let count = this.store.threads.len();
                let total_items: usize = this
                    .store
                    .threads
                    .iter()
                    .map(|t| t.total_transcript_items)
                    .sum();
                let resident = this
                    .store
                    .threads
                    .iter()
                    .filter(|t| t.transcript_loaded)
                    .count();
                let targets: Vec<String> = this
                    .store
                    .threads
                    .iter()
                    .take(10)
                    .map(|t| t.id.clone())
                    .collect();
                (count, total_items, resident, targets)
            }) else {
                return;
            };

            let mut threads_switched = 0usize;
            let mut diffs_expanded = 0usize;
            let mut diff_blob_bytes_loaded: Vec<usize> = Vec::new();
            let mut max_resident_transcript_threads = initial_resident_transcript_threads;

            // 2. Sequentially switch across 10 different threads (verifying old cache eviction on
            //    every switch) and expand 5 >16 KiB unified Diffs loaded on-demand from payload_blobs.
            for tid in target_thread_ids {
                if weak
                    .update_in(cx, |this, window, cx| {
                        this.select_thread(tid.clone(), None, window, cx);
                    })
                    .is_err()
                {
                    return;
                }

                let select_deadline = Instant::now() + Duration::from_secs(10);
                loop {
                    let ready = weak
                        .update(cx, |this, _| {
                            this.store.active_thread().is_some_and(|t| {
                                t.id == tid && t.transcript_loaded && !t.transcript.is_empty()
                            })
                        })
                        .unwrap_or(false);
                    if ready || Instant::now() >= select_deadline {
                        break;
                    }
                    cx.background_executor()
                        .timer(Duration::from_millis(20))
                        .await;
                }

                // Allow GPUI to lay out & paint the switched thread's virtualized tail page.
                cx.background_executor()
                    .timer(Duration::from_millis(120))
                    .await;

                threads_switched += 1;
                if let Ok(resident_now) = weak.update(cx, |this, _| {
                    this.store
                        .threads
                        .iter()
                        .filter(|t| t.transcript_loaded)
                        .count()
                }) {
                    max_resident_transcript_threads =
                        max_resident_transcript_threads.max(resident_now);
                }
                if let Ok(sample) = sample_current_process_memory()
                    && sample.private_working_set_bytes > peak_memory.private_working_set_bytes
                {
                    peak_memory = sample;
                }

                if diffs_expanded < 5 {
                    let candidate_tool_id = weak
                        .update(cx, |this, _| {
                            let thread = this.store.active_thread()?;
                            thread.transcript.iter().find_map(|item| {
                                if let TranscriptItem::ToolCall(rec) = item
                                    && !rec.expanded
                                    && let Some(meta) = this.store.payload_blob_meta(&rec.id)
                                    && meta.kind == PayloadBlobKind::UnifiedDiff
                                    && meta.byte_len >= STRESS_LARGE_DIFF_MIN_BYTES
                                {
                                    Some(rec.id.clone())
                                } else {
                                    None
                                }
                            })
                        })
                        .ok()
                        .flatten();

                    if let Some(tool_id) = candidate_tool_id {
                        let _ = weak.update(cx, |this, cx| {
                            this.toggle_tool_call(tid.clone(), tool_id.clone(), cx);
                        });

                        let blob_deadline = Instant::now() + Duration::from_secs(10);
                        let loaded_bytes = loop {
                            let bytes = weak
                                .update(cx, |this, _| {
                                    this.store
                                        .payload_slices
                                        .get(&tool_id)
                                        .map(|s| s.total_bytes)
                                })
                                .ok()
                                .flatten();
                            if bytes.is_some() || Instant::now() >= blob_deadline {
                                break bytes;
                            }
                            cx.background_executor()
                                .timer(Duration::from_millis(20))
                                .await;
                        };

                        // Allow GPUI to render the expanded >16 KiB colored Diff hunks.
                        cx.background_executor()
                            .timer(Duration::from_millis(160))
                            .await;

                        if let Some(bytes) = loaded_bytes {
                            diffs_expanded += 1;
                            diff_blob_bytes_loaded.push(bytes);
                        }
                        if let Ok(sample) = sample_current_process_memory()
                            && sample.private_working_set_bytes
                                > peak_memory.private_working_set_bytes
                        {
                            peak_memory = sample;
                        }
                    }
                }
            }

            // 3. Execute idle reclaim check & sample Job Object child process count (= 0).
            let Ok((before_reclaim, before_mem)) = weak.update(cx, |this, cx| {
                let r = this.reclaim_reports_seen;
                let m = this.memory_reports_seen;
                this.reclaim_idle_codex_process(cx);
                this.refresh_memory_sample(cx);
                (r, m)
            }) else {
                return;
            };
            let reclaim_deadline = Instant::now() + Duration::from_secs(5);
            loop {
                let done = weak
                    .update(cx, |this, _| {
                        this.reclaim_reports_seen > before_reclaim
                            && this.memory_reports_seen > before_mem
                    })
                    .unwrap_or(false);
                if done || Instant::now() >= reclaim_deadline {
                    break;
                }
                cx.background_executor()
                    .timer(Duration::from_millis(25))
                    .await;
            }

            // 4. Post-reclaim idle settle window (`--settle-secs`, 120s full / 15s fast CI).
            cx.background_executor()
                .timer(Duration::from_secs(settle_secs))
                .await;

            // Final Job Object & memory telemetry confirmation after settle window.
            let before_final_mem = weak
                .update(cx, |this, cx| {
                    let m = this.memory_reports_seen;
                    this.refresh_memory_sample(cx);
                    m
                })
                .unwrap_or(0);
            let final_mem_deadline = Instant::now() + Duration::from_secs(2);
            loop {
                let done = weak
                    .update(cx, |this, _| this.memory_reports_seen > before_final_mem)
                    .unwrap_or(false);
                if done || Instant::now() >= final_mem_deadline {
                    break;
                }
                cx.background_executor()
                    .timer(Duration::from_millis(25))
                    .await;
            }

            let Some(settled_memory) = sample_memory_or_log("settled") else {
                let _ = weak.update(cx, |_, cx| cx.quit());
                return;
            };
            if settled_memory.private_working_set_bytes > peak_memory.private_working_set_bytes {
                peak_memory = settled_memory.clone();
            }

            let _ = weak.update(cx, |this, cx| {
                let final_resident = this
                    .store
                    .threads
                    .iter()
                    .filter(|t| t.transcript_loaded)
                    .count();
                let final_slices = this.store.payload_slices.len();
                let job_alive_child_processes = this
                    .store
                    .memory_readings
                    .active_harness_processes
                    .max(this.store.process_reclaim.alive_child_processes);
                let cold_mib = cold_start_memory.private_working_set_mib();
                let peak_mib = peak_memory.private_working_set_mib();
                let settled_mib = settled_memory.private_working_set_mib();
                let target_mib = 100.0;

                let report = M1StressBenchReport {
                    db_path: db_path.to_string_lossy().replace('\\', "/"),
                    stress_generated_inline,
                    thread_count,
                    total_transcript_items,
                    initial_resident_transcript_threads,
                    threads_switched,
                    diffs_expanded,
                    diff_blob_bytes_loaded,
                    max_resident_transcript_threads,
                    final_resident_transcript_threads: final_resident,
                    final_cached_payload_slices: final_slices,
                    reclaim_phase: this.store.process_reclaim.phase.label().to_string(),
                    reclaim_message: this.store.process_reclaim.message.clone(),
                    job_alive_child_processes,
                    settle_secs,
                    target_idle_private_ws_mib: target_mib,
                    cold_start_memory,
                    peak_memory,
                    settled_memory,
                    cold_start_private_ws_mib: (cold_mib * 100.0).round() / 100.0,
                    peak_private_ws_mib: (peak_mib * 100.0).round() / 100.0,
                    settled_private_ws_mib: (settled_mib * 100.0).round() / 100.0,
                    within_100_mib_target: settled_mib <= target_mib,
                    job_zero_children_verified: job_alive_child_processes == 0,
                };
                write_json_report(&out_path, &report.to_json_pretty());
                cx.quit();
            });
        }));
    }

    pub(super) fn spawn_automated_memory_sample(
        &mut self,
        scenario: ReplayScenario,
        settle_ms: u64,
        out_path: PathBuf,
        cx: &mut Context<Self>,
    ) {
        self.replay_stream_task = Some(cx.spawn(async move |weak, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(settle_ms))
                .await;
            let _ = weak.update(cx, |this, cx| {
                let Some(sample) = sample_memory_or_log("--sample-memory-out") else {
                    cx.quit();
                    return;
                };
                this.store
                    .memory_readings
                    .update_app_private_ws_kib(sample.private_working_set_kib());
                let json = format!(
                    concat!(
                        "{{\n",
                        "  \"scenario\": \"{}\",\n",
                        "  \"settle_ms\": {},\n",
                        "  \"active_harness_processes\": {},\n",
                        "  \"thread_count\": {},\n",
                        "  \"is_empty_state\": {},\n",
                        "  \"memory\": {}\n",
                        "}}\n"
                    ),
                    scenario.as_str(),
                    settle_ms,
                    this.store.memory_readings.active_harness_processes,
                    this.store.threads.len(),
                    this.store.is_empty_state(),
                    indent_json_block(&sample.to_json_object(), 2),
                );
                write_json_report(&out_path, &json);
                cx.quit();
            });
        }));
    }

    pub(super) fn spawn_automated_replay_bench(
        &mut self,
        scenario: ReplayScenario,
        total_tokens: usize,
        tokens_per_sec: u32,
        settle_ms: u64,
        out_path: PathBuf,
        cx: &mut Context<Self>,
    ) {
        let Some(thread_id) = self.store.active_thread_id.clone() else {
            return;
        };
        let chunks = StreamReplayGenerator::new(tokens_per_sec, total_tokens).generate();
        let item_id = format!("{thread_id}-bench-60tps");
        self.bench_state = Some(ActiveReplayBench::new(tokens_per_sec));

        self.replay_stream_task = Some(cx.spawn(async move |weak, cx| {
            // Allow initial GPUI swapchain + DirectWrite layout to warm up.
            cx.background_executor()
                .timer(Duration::from_millis(400))
                .await;

            let memory_before = sample_current_process_memory().ok();
            let started_at = Instant::now();
            let started_ok = weak.update(cx, |this, cx| {
                if let Some(bench) = this.bench_state.as_mut() {
                    bench.recording = true;
                    bench.last_render_at = Some(Instant::now());
                    if let Some(ref sample) = memory_before {
                        bench.update_peak_memory(sample);
                    }
                }
                cx.notify();
            });
            if started_ok.is_err() {
                return;
            }

            for chunk in chunks {
                let target_elapsed = Duration::from_millis(chunk.due_ms);
                let elapsed = started_at.elapsed();
                if target_elapsed > elapsed {
                    cx.background_executor()
                        .timer(target_elapsed - elapsed)
                        .await;
                }
                let seq = chunk.seq;
                let updated = weak.update(cx, |this, cx| {
                    if let Some(bench) = this.bench_state.as_mut() {
                        bench.stats.record_token(chunk.delta.len());
                        if bench.pending_delta_enqueued_at.is_none() {
                            bench.pending_delta_enqueued_at = Some(Instant::now());
                        }
                        if seq.is_multiple_of(30)
                            && let Ok(sample) = sample_current_process_memory()
                        {
                            bench.update_peak_memory(&sample);
                            this.store
                                .memory_readings
                                .update_app_private_ws_kib(sample.private_working_set_kib());
                        }
                    }
                    this.enqueue_stream_delta(&thread_id, &item_id, &chunk.delta, cx);
                });
                if updated.is_err() {
                    return;
                }
            }

            let stream_duration_ms = started_at.elapsed().as_secs_f64() * 1000.0;
            let _ = weak.update(cx, |this, cx| {
                this.finish_stream_item(&thread_id, &item_id, cx);
                if let Some(bench) = this.bench_state.as_mut() {
                    bench.stats.finish(stream_duration_ms);
                    if let Ok(sample) = sample_current_process_memory() {
                        bench.update_peak_memory(&sample);
                    }
                }
            });

            // Wait for final painted frame + post-stream settle before sampling after-memory.
            cx.background_executor()
                .timer(Duration::from_millis(settle_ms.max(250)))
                .await;

            let _ = weak.update(cx, |this, cx| {
                let memory_after = sample_current_process_memory().ok();
                if let Some(ref sample) = memory_after {
                    this.store
                        .memory_readings
                        .update_app_private_ws_kib(sample.private_working_set_kib());
                }
                if let Some(mut bench) = this.bench_state.take() {
                    bench.recording = false;
                    if let Some(ref sample) = memory_after {
                        bench.update_peak_memory(sample);
                    }
                    let json = bench.stats.to_json_report(
                        scenario,
                        memory_before.as_ref(),
                        bench.peak_private_ws_bytes,
                        memory_after.as_ref(),
                    );
                    write_json_report(&out_path, &json);
                }
                cx.quit();
            });
        }));
    }

    pub(super) fn spawn_interactive_replay_stream(
        &mut self,
        tokens_per_sec: u32,
        total_tokens: usize,
        cx: &mut Context<Self>,
    ) {
        let Some(thread_id) = self.store.active_thread_id.clone() else {
            return;
        };
        let chunks = StreamReplayGenerator::new(tokens_per_sec, total_tokens).generate();
        let item_id = format!("{thread_id}-replay-stream");
        let started_at = Instant::now();
        self.replay_stream_task = Some(cx.spawn(async move |weak, cx| {
            let mut last_tick_sec = 0u64;
            for chunk in chunks {
                let target_elapsed = Duration::from_millis(chunk.due_ms);
                let elapsed = started_at.elapsed();
                if target_elapsed > elapsed {
                    cx.background_executor()
                        .timer(target_elapsed - elapsed)
                        .await;
                }
                let now_sec = started_at.elapsed().as_secs();
                let delta_sec = now_sec.saturating_sub(last_tick_sec);
                last_tick_sec = now_sec;
                let updated = weak.update(cx, |this, cx| {
                    if delta_sec > 0 {
                        this.store.tick_active_turn_elapsed(delta_sec);
                    }
                    this.enqueue_stream_delta(&thread_id, &item_id, &chunk.delta, cx);
                });
                if updated.is_err() {
                    return;
                }
            }
            let _ = weak.update(cx, |this, cx| {
                this.finish_stream_item(&thread_id, &item_id, cx);
                this.replay_stream_task = None;
            });
        }));
    }
}

fn sample_memory_or_log(stage: &str) -> Option<ProcessMemorySample> {
    sample_current_process_memory()
        .inspect_err(|err| eprintln!("Failed to sample process memory ({stage}): {err}"))
        .ok()
}

fn indent_json_block(json: &str, spaces: usize) -> String {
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

fn write_json_report(path: &PathBuf, json: &str) {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Err(err) = std::fs::write(path, json) {
        eprintln!("Failed to write telemetry report {}: {err}", path.display());
    }
}
