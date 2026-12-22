use super::super::*;
use super::wait_event;
use crate::delegation::{
    DelegationPhase, RegisterDelegationRequest, mark_accepted, mark_dispatching,
    register_delegation,
};
use crate::harness::agy_background::{
    DEFAULT_AGY_WAKE_EXPECT_TIMEOUT, DEFAULT_AGY_WAKE_POLL_INTERVAL,
};
use crate::model::{
    WORKBENCH_CHILD_STALL_CHECK_PREFIX, WORKBENCH_WATCH_WAKE_PREFIX,
    build_prompt_anchors_from_items, is_child_stall_check_user_message,
    is_system_watch_wake_message, is_user_or_parent_prompt_item, is_watch_wake_prompt_text,
    is_watch_wake_user_message,
};
use crate::watch::{RegisterWatchRequest, WatchState};
use std::io::{BufRead, BufReader, Write};

fn send_json_line(writer: &Arc<Mutex<Option<std::io::PipeWriter>>>, val: serde_json::Value) {
    let mut guard = writer.lock().unwrap();
    if let Some(ref mut w) = *guard {
        let s = serde_json::to_string(&val).unwrap();
        let _ = w.write_all(s.as_bytes());
        let _ = w.write_all(b"\n");
        let _ = w.flush();
    }
}

/// Interactive mock Codex server over `std::io::pipe()` supporting controlled hung turns,
/// mid-turn activity injection, approval requests, and parent non-preemptive turn completion.
struct ControlledCodexMock {
    factory: CodexClientFactory,
    writer: Arc<Mutex<Option<std::io::PipeWriter>>>,
    received_prompts: Arc<Mutex<Vec<(String, String)>>>,
    next_native_id: Arc<AtomicU64>,
    probes: Arc<AtomicU64>,
}

impl ControlledCodexMock {
    fn new(auto_complete_markers: Vec<String>) -> Self {
        let writer: Arc<Mutex<Option<std::io::PipeWriter>>> = Arc::new(Mutex::new(None));
        let received_prompts: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
        let next_native_id = Arc::new(AtomicU64::new(1));

        let writer_f = Arc::clone(&writer);
        let prompts_f = Arc::clone(&received_prompts);
        let next_id_f = Arc::clone(&next_native_id);
        let markers = Arc::new(auto_complete_markers);
        let probes = Arc::new(AtomicU64::new(0));
        let probes_f = Arc::clone(&probes);

        let factory: CodexClientFactory = Arc::new(move || {
            let (c2s_read, c2s_write) = std::io::pipe().unwrap();
            let (s2c_read, s2c_write) = std::io::pipe().unwrap();

            let w_slot = Arc::clone(&writer_f);
            *w_slot.lock().unwrap() = Some(s2c_write);

            let prompts_srv = Arc::clone(&prompts_f);
            let next_id_srv = Arc::clone(&next_id_f);
            let markers_srv = Arc::clone(&markers);
            let probes_srv = Arc::clone(&probes_f);
            let turn_seq = AtomicU64::new(1);

            thread::spawn(move || {
                let mut br = BufReader::new(c2s_read);
                let mut line = String::new();
                loop {
                    line.clear();
                    if br.read_line(&mut line).unwrap_or(0) == 0 {
                        break;
                    }
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    let Ok(msg) = serde_json::from_str::<serde_json::Value>(trimmed) else {
                        continue;
                    };
                    let Some(method) = msg.get("method").and_then(serde_json::Value::as_str) else {
                        // Server-request reply from client (e.g. approval resolved).
                        continue;
                    };
                    let id = msg.get("id").cloned();
                    match method {
                        "initialize" => send_json_line(
                            &w_slot,
                            serde_json::json!({
                                "id": id.unwrap(),
                                "result": {
                                    "userAgent": "mock-codex/stall-test",
                                    "codexHome": "/tmp/codex",
                                    "platformFamily": "unix",
                                    "platformOs": "linux"
                                }
                            }),
                        ),
                        "initialized" => {}
                        "model/list" => send_json_line(
                            &w_slot,
                            serde_json::json!({
                                "id": id.unwrap(),
                                "result": { "data": [], "nextCursor": null }
                            }),
                        ),
                        "thread/start" => {
                            let n = next_id_srv.fetch_add(1, Ordering::SeqCst);
                            let native_tid = format!("codex-stall-thr-{n}");
                            send_json_line(
                                &w_slot,
                                serde_json::json!({
                                    "id": id.unwrap(),
                                    "result": {
                                        "thread": { "id": native_tid },
                                        "model": "gpt-5.3-codex",
                                        "cwd": msg["params"]["cwd"]
                                    }
                                }),
                            );
                        }
                        "thread/resume" => {
                            let native_tid = msg["params"]["threadId"]
                                .as_str()
                                .unwrap_or("codex-resumed")
                                .to_string();
                            send_json_line(
                                &w_slot,
                                serde_json::json!({
                                    "id": id.unwrap(),
                                    "result": {
                                        "thread": { "id": native_tid },
                                        "model": "gpt-5.3-codex",
                                        "cwd": msg["params"]["cwd"]
                                    }
                                }),
                            );
                        }
                        "turn/start" => {
                            let native_tid = msg["params"]["threadId"]
                                .as_str()
                                .unwrap_or("")
                                .to_string();
                            let prompt = msg["params"]["input"][0]["text"]
                                .as_str()
                                .unwrap_or("")
                                .to_string();
                            let tnum = turn_seq.fetch_add(1, Ordering::SeqCst);
                            let turn_id = format!("turn-{native_tid}-{tnum}");
                            prompts_srv
                                .lock()
                                .unwrap()
                                .push((native_tid.clone(), prompt.clone()));

                            send_json_line(
                                &w_slot,
                                serde_json::json!({
                                    "id": id.unwrap(),
                                    "result": {
                                        "turn": { "id": turn_id, "status": "inProgress" }
                                    }
                                }),
                            );
                            send_json_line(
                                &w_slot,
                                serde_json::json!({
                                    "method": "turn/started",
                                    "params": {
                                        "threadId": native_tid,
                                        "turn": { "id": turn_id, "status": "inProgress" }
                                    }
                                }),
                            );

                            let should_auto_complete = prompt
                                .trim_start()
                                .starts_with(WORKBENCH_CHILD_STALL_CHECK_PREFIX)
                                || prompt
                                    .trim_start()
                                    .starts_with(WORKBENCH_WATCH_WAKE_PREFIX)
                                || markers_srv.iter().any(|m| prompt.contains(m.as_str()));

                            if should_auto_complete {
                                send_json_line(
                                    &w_slot,
                                    serde_json::json!({
                                        "method": "item/completed",
                                        "params": {
                                            "threadId": native_tid,
                                            "turnId": turn_id,
                                            "item": {
                                                "type": "agentMessage",
                                                "id": format!("msg-{turn_id}"),
                                                "text": format!("ack:{turn_id}")
                                            }
                                        }
                                    }),
                                );
                                send_json_line(
                                    &w_slot,
                                    serde_json::json!({
                                        "method": "turn/completed",
                                        "params": {
                                            "threadId": native_tid,
                                            "turn": {
                                                "id": turn_id,
                                                "status": "completed",
                                                "durationMs": 5
                                            }
                                        }
                                    }),
                                );
                            }
                        }
                        "thread/read" => {
                            probes_srv.fetch_add(1, Ordering::SeqCst);
                            send_json_line(
                                &w_slot,
                                serde_json::json!({ "id": id.unwrap(), "result": {} }),
                            );
                        }
                        "turn/interrupt" => {
                            send_json_line(&w_slot, serde_json::json!({
                                "method": "turn/completed",
                                "params": {
                                    "threadId": msg["params"]["threadId"],
                                    "turn": { "id": msg["params"]["turnId"], "status": "interrupted" }
                                }
                            }));
                            if let Some(id_val) = id {
                                send_json_line(
                                    &w_slot,
                                    serde_json::json!({ "id": id_val, "result": {} }),
                                );
                            }
                        }
                        _ => {
                            if let Some(id_val) = id {
                                send_json_line(
                                    &w_slot,
                                    serde_json::json!({ "id": id_val, "result": {} }),
                                );
                            }
                        }
                    }
                }
                // Explicit drop of pipe write end to prevent any shutdown deadlock.
                *w_slot.lock().unwrap() = None;
            });

            Ok(CodexClient::from_io(s2c_read, c2s_write, None))
        });

        Self {
            factory,
            writer,
            received_prompts,
            next_native_id,
            probes,
        }
    }

    fn emit(&self, val: serde_json::Value) {
        send_json_line(&self.writer, val);
    }

    fn close_writer(&self) {
        *self.writer.lock().unwrap() = None;
    }

    fn prompt_count_matching(&self, pred: impl Fn(&str, &str) -> bool) -> usize {
        self.received_prompts
            .lock()
            .unwrap()
            .iter()
            .filter(|(tid, text)| pred(tid, text))
            .count()
    }
}

impl Drop for ControlledCodexMock {
    fn drop(&mut self) {
        self.close_writer();
    }
}

/// Interactive mock Pi factory over `std::io::pipe()` keyed by local thread ID.
struct ControlledPiMock {
    factory: PiClientFactory,
    writers: Arc<Mutex<HashMap<String, Arc<Mutex<Option<std::io::PipeWriter>>>>>>,
    received_prompts: Arc<Mutex<Vec<(String, String)>>>,
}

impl ControlledPiMock {
    fn new() -> Self {
        let writers: Arc<Mutex<HashMap<String, Arc<Mutex<Option<std::io::PipeWriter>>>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let received_prompts: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));

        let writers_f = Arc::clone(&writers);
        let prompts_f = Arc::clone(&received_prompts);

        let factory: PiClientFactory = Arc::new(move |req: &PiSessionLaunchRequest| {
            let (c2s_read, c2s_write) = std::io::pipe().unwrap();
            let (s2c_read, s2c_write) = std::io::pipe().unwrap();
            let w_slot = Arc::new(Mutex::new(Some(s2c_write)));
            writers_f
                .lock()
                .unwrap()
                .insert(req.local_thread_id.clone(), Arc::clone(&w_slot));

            let tid_owned = req.local_thread_id.clone();
            let prompts_srv = Arc::clone(&prompts_f);

            thread::spawn(move || {
                let mut br = BufReader::new(c2s_read);
                let mut line = String::new();
                while br.read_line(&mut line).unwrap_or(0) > 0 {
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        line.clear();
                        continue;
                    }
                    let Ok(msg) = serde_json::from_str::<serde_json::Value>(trimmed) else {
                        line.clear();
                        continue;
                    };
                    let id = msg["id"].as_str().unwrap_or("").to_string();
                    let cmd = msg["type"].as_str().unwrap_or("");
                    match cmd {
                        "get_state" => send_json_line(
                            &w_slot,
                            serde_json::json!({
                                "id": id,
                                "type": "response",
                                "command": "get_state",
                                "success": true,
                                "data": {
                                    "sessionId": format!("pi-sess-{tid_owned}"),
                                    "sessionFile": "",
                                    "isStreaming": false
                                }
                            }),
                        ),
                        "get_available_models" => send_json_line(
                            &w_slot,
                            serde_json::json!({
                                "id": id,
                                "type": "response",
                                "command": "get_available_models",
                                "success": true,
                                "data": { "models": [] }
                            }),
                        ),
                        "prompt" => {
                            let text = msg["message"].as_str().unwrap_or("").to_string();
                            prompts_srv
                                .lock()
                                .unwrap()
                                .push((tid_owned.clone(), text.clone()));
                            send_json_line(
                                &w_slot,
                                serde_json::json!({
                                    "id": id,
                                    "type": "response",
                                    "command": "prompt",
                                    "success": true
                                }),
                            );
                            send_json_line(&w_slot, serde_json::json!({ "type": "agent_start" }));
                            if text.contains("AUTO_DONE")
                                || text
                                    .trim_start()
                                    .starts_with(WORKBENCH_WATCH_WAKE_PREFIX)
                            {
                                send_json_line(
                                    &w_slot,
                                    serde_json::json!({
                                        "type": "agent_end",
                                        "stopReason": "stop",
                                        "messages": [{
                                            "role": "assistant",
                                            "content": [{ "type": "text", "text": "pi-ok" }]
                                        }]
                                    }),
                                );
                            }
                        }
                        "abort" => send_json_line(
                            &w_slot,
                            serde_json::json!({
                                "id": id,
                                "type": "response",
                                "command": "abort",
                                "success": true
                            }),
                        ),
                        _ => send_json_line(
                            &w_slot,
                            serde_json::json!({
                                "id": id,
                                "type": "response",
                                "command": cmd,
                                "success": true
                            }),
                        ),
                    }
                    line.clear();
                }
                *w_slot.lock().unwrap() = None;
            });

            Ok(PiClient::from_io(s2c_read, c2s_write))
        });

        Self {
            factory,
            writers,
            received_prompts,
        }
    }

    fn emit_to(&self, local_tid: &str, val: serde_json::Value) {
        if let Some(slot) = self.writers.lock().unwrap().get(local_tid).cloned() {
            send_json_line(&slot, val);
        }
    }

    fn close_all_writers(&self) {
        for slot in self.writers.lock().unwrap().values() {
            *slot.lock().unwrap() = None;
        }
    }
}

impl Drop for ControlledPiMock {
    fn drop(&mut self) {
        self.close_all_writers();
    }
}

/// Interactive mock Agy ACP factory over `std::io::pipe()` keyed by local thread ID.
struct ControlledAgyMock {
    factory: AgyClientFactory,
    writers: Arc<Mutex<HashMap<String, Arc<Mutex<Option<std::io::PipeWriter>>>>>>,
    received_prompts: Arc<Mutex<Vec<(String, String)>>>,
}

impl ControlledAgyMock {
    fn new() -> Self {
        let writers: Arc<Mutex<HashMap<String, Arc<Mutex<Option<std::io::PipeWriter>>>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let received_prompts: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));

        let writers_f = Arc::clone(&writers);
        let prompts_f = Arc::clone(&received_prompts);

        let factory: AgyClientFactory = Arc::new(move |req: &AgySessionLaunchRequest| {
            let (c2s_read, c2s_write) = std::io::pipe().unwrap();
            let (s2c_read, s2c_write) = std::io::pipe().unwrap();
            let w_slot = Arc::new(Mutex::new(Some(s2c_write)));
            writers_f
                .lock()
                .unwrap()
                .insert(req.local_thread_id.clone(), Arc::clone(&w_slot));

            let tid_owned = req.local_thread_id.clone();
            let prompts_srv = Arc::clone(&prompts_f);

            thread::spawn(move || {
                let mut br = BufReader::new(c2s_read);
                let mut line = String::new();
                while br.read_line(&mut line).unwrap_or(0) > 0 {
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        line.clear();
                        continue;
                    }
                    let Ok(msg) = serde_json::from_str::<serde_json::Value>(trimmed) else {
                        line.clear();
                        continue;
                    };
                    let id = msg.get("id").cloned();
                    let method = msg.get("method").and_then(serde_json::Value::as_str).unwrap_or("");
                    match method {
                        "initialize" => send_json_line(
                            &w_slot,
                            serde_json::json!({
                                "jsonrpc": "2.0",
                                "id": id.unwrap(),
                                "result": {
                                    "protocolVersion": 1,
                                    "agentCapabilities": {}
                                }
                            }),
                        ),
                        "session/new" => send_json_line(
                            &w_slot,
                            serde_json::json!({
                                "jsonrpc": "2.0",
                                "id": id.unwrap(),
                                "result": {
                                    "sessionId": format!("agy-sess-{tid_owned}"),
                                    "configOptions": []
                                }
                            }),
                        ),
                        "session/prompt" => {
                            let text = msg["params"]["prompt"][0]["text"]
                                .as_str()
                                .unwrap_or("")
                                .to_string();
                            prompts_srv
                                .lock()
                                .unwrap()
                                .push((tid_owned.clone(), text.clone()));
                            if text.contains("AUTO_DONE")
                                || text
                                    .trim_start()
                                    .starts_with(WORKBENCH_WATCH_WAKE_PREFIX)
                            {
                                send_json_line(
                                    &w_slot,
                                    serde_json::json!({
                                        "jsonrpc": "2.0",
                                        "id": id.unwrap(),
                                        "result": { "stopReason": "end_turn" }
                                    }),
                                );
                            }
                        }
                        "session/cancel" => {
                            if let Some(id_val) = id {
                                send_json_line(
                                    &w_slot,
                                    serde_json::json!({
                                        "jsonrpc": "2.0",
                                        "id": id_val,
                                        "result": {}
                                    }),
                                );
                            }
                        }
                        _ => {
                            if let Some(id_val) = id {
                                send_json_line(
                                    &w_slot,
                                    serde_json::json!({
                                        "jsonrpc": "2.0",
                                        "id": id_val,
                                        "result": {}
                                    }),
                                );
                            }
                        }
                    }
                    line.clear();
                }
                *w_slot.lock().unwrap() = None;
            });

            Ok(AgyClient::from_io(s2c_read, c2s_write))
        });

        Self {
            factory,
            writers,
            received_prompts,
        }
    }

    fn emit_to(&self, local_tid: &str, val: serde_json::Value) {
        if let Some(slot) = self.writers.lock().unwrap().get(local_tid).cloned() {
            send_json_line(&slot, val);
        }
    }

    fn close_all_writers(&self) {
        for slot in self.writers.lock().unwrap().values() {
            *slot.lock().unwrap() = None;
        }
    }
}

impl Drop for ControlledAgyMock {
    fn drop(&mut self) {
        self.close_all_writers();
    }
}

fn open_test_workspace(handle: &CoreHandle, guard: &mut EventSeqGuard, name: &str) -> String {
    let ws = std::env::temp_dir().join(format!(
        "gpui-wb-stall-{name}-{}-{}",
        std::process::id(),
        unix_epoch_ms()
    ));
    let _ = std::fs::create_dir_all(&ws);
    handle
        .try_send(UiCommand::OpenWorkspace {
            path: ws.to_string_lossy().into_owned(),
        })
        .unwrap();
    loop {
        if let CoreEvent::WorkspaceOpened { project, .. } = wait_event(handle, guard).event {
            return project.id;
        }
    }
}

fn wait_for_prompt_submitted(
    handle: &CoreHandle,
    guard: &mut EventSeqGuard,
    timeout: Duration,
    mut predicate: impl FnMut(&ThreadSummary, &TranscriptItem, &SubmitOrigin) -> bool,
) -> Option<(ThreadSummary, TranscriptItem, SubmitOrigin)> {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let Some(seq_ev) = handle.recv_event_timeout(remaining) else {
            return None;
        };
        let ev = guard.accept(seq_ev).unwrap().event;
        if let CoreEvent::PromptSubmitted {
            thread,
            user_item,
            origin,
            ..
        } = ev
            && predicate(&thread, &user_item.item, &origin)
        {
            return Some((thread, user_item.item, origin));
        }
    }
    None
}

fn wait_for_thread_running(
    handle: &CoreHandle,
    guard: &mut EventSeqGuard,
    thread_id: &str,
    timeout: Duration,
) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let Some(seq_ev) = handle.recv_event_timeout(remaining) else {
            return false;
        };
        let ev = guard.accept(seq_ev).unwrap().event;
        if let CoreEvent::ThreadStateUpdated {
            thread_id: tid,
            state: ThreadRunState::Running { .. },
            ..
        } = ev
            && tid == thread_id
        {
            return true;
        }
    }
    false
}

#[test]
fn wo080_activity_cancels_observation_and_preserves_armed_watch() {
    let mock = ControlledCodexMock::new(vec!["PARENT_INIT".into()]);
    let config = CoreRuntimeConfig::default()
        .with_control_pipe(false)
        .with_stall_observation_window(Duration::from_millis(120))
        .with_child_stall_check_timeout(Some(Duration::from_millis(120)));

    let handle = CoreRuntime::spawn_in_memory_with_all_factories(
        config,
        Some(Arc::clone(&mock.factory)),
        None,
        None,
    );
    let mut guard = EventSeqGuard::new();
    let ws_id = open_test_workspace(&handle, &mut guard, "codex-stall");

    // 1. Start parent thread and let its initial turn finish so parent is idle.
    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id.clone(),
            thread_id: None,
            content: "PARENT_INIT".into(),
            harness: HarnessKind::Codex,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::user(None, 0),
            references: Vec::new(),
        })
        .unwrap();
    let (parent_thread, _, _) =
        wait_for_prompt_submitted(&handle, &mut guard, Duration::from_secs(3), |_, _, o| {
            o.is_user()
        })
        .expect("parent prompt submitted");
    let parent_tid = parent_thread.id.clone();

    // Wait for parent turn to complete.
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        let ev = wait_event(&handle, &mut guard).event;
        if let CoreEvent::ThreadStateUpdated {
            thread_id,
            state: ThreadRunState::Completed,
            ..
        } = ev
            && thread_id == parent_tid
        {
            break;
        }
    }

    // 2. Spawn a delegated child thread whose turn hangs silently.
    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id.clone(),
            thread_id: None,
            content: "CHILD_HANG_SILENT".into(),
            harness: HarnessKind::Codex,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::Delegation {
                request_id: "req-stall-1".into(),
                parent_thread_id: parent_tid.clone(),
            },
            references: Vec::new(),
        })
        .unwrap();
    let (child_thread, _, _) =
        wait_for_prompt_submitted(&handle, &mut guard, Duration::from_secs(3), |_, _, o| {
            matches!(o, SubmitOrigin::Delegation { .. })
        })
        .expect("child prompt submitted");
    let child_tid = child_thread.id.clone();
    assert!(wait_for_thread_running(
        &handle,
        &mut guard,
        &child_tid,
        Duration::from_secs(3)
    ));

    // Observation alone must not consume an armed watch.
    let watch_resp = handle
        .control()
        .call(
            ControlRequest::RegisterWatch(RegisterWatchRequest {
                delegation_request_id: None,
                target_thread_id: child_tid.clone(),
                target_host_id: None,
                notify_thread_id: parent_tid.clone(),
                timeout_ms: None,
            }),
            Duration::from_secs(3),
        )
        .unwrap();
    let watch_id = match watch_resp {
        ControlResponse::WatchRegistered(outcome) => {
            assert_eq!(outcome.record().state, WatchState::Armed);
            outcome.record().id.clone()
        }
        other => panic!("expected WatchRegistered, got {other:?}"),
    };

    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        assert!(Instant::now() < deadline, "watchdog transition timed out");
        match wait_event(&handle, &mut guard).event {
            CoreEvent::WatchdogStatusUpdated { alerts }
                if alerts.iter().any(|a| {
                    a.thread_id == child_tid
                        && matches!(a.phase, WatchdogEntryPhase::Observing { .. })
                }) =>
            {
                break;
            }
            CoreEvent::PromptSubmitted { .. } | CoreEvent::TurnStopped { .. } => {
                panic!("observation must be silent")
            }
            _ => {}
        }
    }
    let child_native_tid = format!(
        "codex-stall-thr-{}",
        mock.next_native_id.load(Ordering::SeqCst) - 1
    );
    mock.emit(serde_json::json!({
        "method": "item/reasoning/summaryTextDelta",
        "params": {
            "threadId": child_native_tid,
            "turnId": format!("turn-{child_native_tid}-2"),
            "itemId": "rs-1",
            "delta": "resumed thinking"
        }
    }));

    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        assert!(Instant::now() < deadline, "watchdog transition timed out");
        match wait_event(&handle, &mut guard).event {
            CoreEvent::WatchdogStatusUpdated { alerts } if alerts.is_empty() => break,
            CoreEvent::PromptSubmitted { .. } | CoreEvent::TurnStopped { .. } => {
                panic!("resumed child must not be stopped or reported")
            }
            _ => {}
        }
    }
    let response = handle
        .control()
        .call(
            ControlRequest::GetWatch { watch_id },
            Duration::from_secs(3),
        )
        .unwrap();
    assert!(matches!(response, ControlResponse::Watch(Some(w)) if w.state == WatchState::Armed));

    mock.emit(serde_json::json!({
        "method": "item/completed",
        "params": {
            "threadId": child_native_tid,
            "turnId": format!("turn-{child_native_tid}-2"),
            "item": {
                "type": "agentMessage",
                "id": "msg-child-done",
                "text": "recovered and done"
            }
        }
    }));
    mock.emit(serde_json::json!({
        "method": "turn/completed",
        "params": {
            "threadId": child_native_tid,
            "turn": {
                "id": format!("turn-{child_native_tid}-2"),
                "status": "completed",
                "durationMs": 42
            }
        }
    }));

    let (_, wake_item, _) = wait_for_prompt_submitted(
        &handle,
        &mut guard,
        Duration::from_secs(3),
        |thr, item, _| {
            thr.id == parent_tid
                && matches!(
                    item,
                    TranscriptItem::UserMessage { content, .. }
                        if is_watch_wake_user_message(content)
                )
        },
    )
    .expect(
        "original armed watch must still deliver [workbench thread watch] upon child completion",
    );
    if let TranscriptItem::UserMessage { content, .. } = wake_item {
        assert!(content.contains(&format!("thread://{child_tid}")));
        assert!(content.contains("succeeded"));
    }

    handle.shutdown();
    mock.close_writer();
}

#[test]
fn wo080_pi_thinking_and_tool_activity_delay_termination() {
    let pi_mock = ControlledPiMock::new();
    let config_pi = CoreRuntimeConfig::default()
        .with_control_pipe(false)
        .with_pi_idle_reclaim_timeout(None)
        .with_stall_observation_window(Duration::from_millis(120))
        .with_child_stall_check_timeout(Some(Duration::from_millis(220)));

    let handle_pi = CoreRuntime::spawn_in_memory_with_all_factories(
        config_pi,
        None,
        Some(Arc::clone(&pi_mock.factory)),
        None,
    );
    let mut guard_pi = EventSeqGuard::new();
    let ws_pi = open_test_workspace(&handle_pi, &mut guard_pi, "pi-stall");

    handle_pi
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_pi.clone(),
            thread_id: None,
            content: "AUTO_DONE parent".into(),
            harness: HarnessKind::Pi,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::user(None, 0),
            references: Vec::new(),
        })
        .unwrap();
    let (pi_parent, _, _) = wait_for_prompt_submitted(
        &handle_pi,
        &mut guard_pi,
        Duration::from_secs(3),
        |_, _, o| o.is_user(),
    )
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if let CoreEvent::ThreadStateUpdated {
            thread_id,
            state: ThreadRunState::Completed,
            ..
        } = wait_event(&handle_pi, &mut guard_pi).event
            && thread_id == pi_parent.id
        {
            break;
        }
    }

    handle_pi
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_pi.clone(),
            thread_id: None,
            content: "PI_CHILD_WORK".into(),
            harness: HarnessKind::Pi,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::Delegation {
                request_id: "req-pi-1".into(),
                parent_thread_id: pi_parent.id.clone(),
            },
            references: Vec::new(),
        })
        .unwrap();
    let (pi_child, _, _) = wait_for_prompt_submitted(
        &handle_pi,
        &mut guard_pi,
        Duration::from_secs(3),
        |_, _, o| matches!(o, SubmitOrigin::Delegation { .. }),
    )
    .unwrap();
    assert!(wait_for_thread_running(
        &handle_pi,
        &mut guard_pi,
        &pi_child.id,
        Duration::from_secs(3)
    ));

    // Pump tool/thinking deltas every 70ms for 420ms (> 220ms threshold): must NOT trigger!
    for i in 0..6 {
        thread::sleep(Duration::from_millis(70));
        if i % 2 == 0 {
            pi_mock.emit_to(
                &pi_child.id,
                serde_json::json!({
                    "type": "message_update",
                    "message": { "id": "pi-m1" },
                    "assistantMessageEvent": {
                        "type": "thinking_delta",
                        "delta": format!("step {i} ")
                    }
                }),
            );
        } else {
            pi_mock.emit_to(
                &pi_child.id,
                serde_json::json!({
                    "type": "tool_execution_update",
                    "toolCallId": "tc-1",
                    "toolName": "bash",
                    "partialResult": {
                        "content": [{ "type": "text", "text": format!("line {i}\n") }]
                    }
                }),
            );
        }
    }
    let premature_pi = wait_for_prompt_submitted(
        &handle_pi,
        &mut guard_pi,
        Duration::from_millis(80),
        |thr, item, _| {
            thr.id == pi_parent.id
                && matches!(
                    item,
                    TranscriptItem::UserMessage { content, .. }
                        if is_watch_wake_user_message(content)
                )
        },
    );
    assert!(
        premature_pi.is_none(),
        "continuous thinking/tool updates must keep Pi child alive without false stall alert"
    );

    // Stop emitting updates -> Pi child stalls and notifies parent!
    let pi_stall = wait_for_prompt_submitted(
        &handle_pi,
        &mut guard_pi,
        Duration::from_secs(3),
        |thr, item, _| {
            thr.id == pi_parent.id
                && matches!(
                    item,
                    TranscriptItem::UserMessage { content, .. }
                        if is_watch_wake_user_message(content)
                )
        },
    );
    assert!(
        pi_stall.is_some(),
        "Pi child must trigger terminal watch after falling silent"
    );
    // Wait for parent's Pi turn triggered by the terminal watch to finish so the mock server has
    // definitely received the `prompt` frame over the pipe.
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if let CoreEvent::ThreadStateUpdated {
            thread_id,
            state: ThreadRunState::Completed,
            ..
        } = wait_event(&handle_pi, &mut guard_pi).event
            && thread_id == pi_parent.id
        {
            break;
        }
    }
    assert!(
        pi_mock
            .received_prompts
            .lock()
            .unwrap()
            .iter()
            .any(|(tid, txt)| tid == &pi_parent.id && is_watch_wake_user_message(txt))
    );
    handle_pi.shutdown();
    pi_mock.close_all_writers();
}

#[test]
fn wo080_agy_thought_activity_delays_termination() {
    let agy_mock = ControlledAgyMock::new();
    let config_agy = CoreRuntimeConfig::default()
        .with_control_pipe(false)
        .with_agy_idle_reclaim_timeout(None)
        .with_stall_observation_window(Duration::from_millis(120))
        .with_child_stall_check_timeout(Some(Duration::from_millis(160)));

    let handle_agy = CoreRuntime::spawn_in_memory_with_all_factories(
        config_agy,
        None,
        None,
        Some(Arc::clone(&agy_mock.factory)),
    );
    let mut guard_agy = EventSeqGuard::new();
    let ws_agy = open_test_workspace(&handle_agy, &mut guard_agy, "agy-stall");

    handle_agy
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_agy.clone(),
            thread_id: None,
            content: "AUTO_DONE agy parent".into(),
            harness: HarnessKind::Agy,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::user(None, 0),
            references: Vec::new(),
        })
        .unwrap();
    let (agy_parent, _, _) = wait_for_prompt_submitted(
        &handle_agy,
        &mut guard_agy,
        Duration::from_secs(3),
        |_, _, o| o.is_user(),
    )
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if let CoreEvent::ThreadStateUpdated {
            thread_id,
            state: ThreadRunState::Completed,
            ..
        } = wait_event(&handle_agy, &mut guard_agy).event
            && thread_id == agy_parent.id
        {
            break;
        }
    }

    handle_agy
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_agy.clone(),
            thread_id: None,
            content: "AGY_CHILD_HANG".into(),
            harness: HarnessKind::Agy,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::Delegation {
                request_id: "req-agy-1".into(),
                parent_thread_id: agy_parent.id.clone(),
            },
            references: Vec::new(),
        })
        .unwrap();
    let (agy_child, _, _) = wait_for_prompt_submitted(
        &handle_agy,
        &mut guard_agy,
        Duration::from_secs(3),
        |_, _, o| matches!(o, SubmitOrigin::Delegation { .. }),
    )
    .unwrap();
    assert!(wait_for_thread_running(
        &handle_agy,
        &mut guard_agy,
        &agy_child.id,
        Duration::from_secs(3)
    ));

    // Emit periodic agy thought chunks for 260ms (> 160ms threshold) -> must NOT fire yet.
    for i in 0..4 {
        thread::sleep(Duration::from_millis(65));
        agy_mock.emit_to(
            &agy_child.id,
            serde_json::json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": format!("agy-sess-{}", agy_child.id),
                    "update": {
                        "sessionUpdate": "agent_thought_chunk",
                        "content": { "type": "text", "text": format!("thinking-{i} ") }
                    }
                }
            }),
        );
    }
    let premature_agy = wait_for_prompt_submitted(
        &handle_agy,
        &mut guard_agy,
        Duration::from_millis(60),
        |thr, item, _| {
            thr.id == agy_parent.id
                && matches!(
                    item,
                    TranscriptItem::UserMessage { content, .. }
                        if is_watch_wake_user_message(content)
                )
        },
    );
    assert!(
        premature_agy.is_none(),
        "active agy thought chunks must prevent premature terminal watch"
    );

    // Now let agy child sit silent -> must trigger terminal watch!
    let agy_stall = wait_for_prompt_submitted(
        &handle_agy,
        &mut guard_agy,
        Duration::from_secs(3),
        |thr, item, _| {
            thr.id == agy_parent.id
                && matches!(
                    item,
                    TranscriptItem::UserMessage { content, .. }
                        if is_watch_wake_user_message(content)
                )
        },
    );
    assert!(
        agy_stall.is_some(),
        "agy child must trigger terminal watch after falling silent"
    );
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if let CoreEvent::ThreadStateUpdated {
            thread_id,
            state: ThreadRunState::Completed,
            ..
        } = wait_event(&handle_agy, &mut guard_agy).event
            && thread_id == agy_parent.id
        {
            break;
        }
    }
    assert!(
        agy_mock
            .received_prompts
            .lock()
            .unwrap()
            .iter()
            .any(|(tid, txt)| tid == &agy_parent.id && is_watch_wake_user_message(txt))
    );
    handle_agy.shutdown();
    agy_mock.close_all_writers();
}

#[test]
fn wo080_terminated_child_notifies_busy_parent_once_when_idle() {
    let mock = ControlledCodexMock::new(Vec::new());
    let config = CoreRuntimeConfig::default()
        .with_control_pipe(false)
        .with_stall_observation_window(Duration::from_millis(120))
        .with_child_stall_check_timeout(Some(Duration::from_millis(120)));

    let handle = CoreRuntime::spawn_in_memory_with_all_factories(
        config,
        Some(Arc::clone(&mock.factory)),
        None,
        None,
    );
    let mut guard = EventSeqGuard::new();
    let ws_id = open_test_workspace(&handle, &mut guard, "busy-parent");

    // 1. Start parent thread and KEEP parent busy (do not complete its turn yet).
    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id.clone(),
            thread_id: None,
            content: "PARENT_BUSY_TURN".into(),
            harness: HarnessKind::Codex,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::user(None, 0),
            references: Vec::new(),
        })
        .unwrap();
    let (parent_thread, _, _) =
        wait_for_prompt_submitted(&handle, &mut guard, Duration::from_secs(3), |_, _, o| {
            o.is_user()
        })
        .unwrap();
    assert!(wait_for_thread_running(
        &handle,
        &mut guard,
        &parent_thread.id,
        Duration::from_secs(3)
    ));
    let parent_native_tid = "codex-stall-thr-1".to_string();

    // 2. Spawn delegated child thread that hangs silently while parent is busy.
    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id.clone(),
            thread_id: None,
            content: "CHILD_HANG_WHILE_PARENT_BUSY".into(),
            harness: HarnessKind::Codex,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::Delegation {
                request_id: "req-busy-1".into(),
                parent_thread_id: parent_thread.id.clone(),
            },
            references: Vec::new(),
        })
        .unwrap();
    let (child_thread, _, _) =
        wait_for_prompt_submitted(&handle, &mut guard, Duration::from_secs(3), |_, _, o| {
            matches!(o, SubmitOrigin::Delegation { .. })
        })
        .unwrap();
    assert!(wait_for_thread_running(
        &handle,
        &mut guard,
        &child_thread.id,
        Duration::from_secs(3)
    ));

    let watch = handle
        .control()
        .call(
            ControlRequest::RegisterWatch(RegisterWatchRequest {
                delegation_request_id: None,
                target_thread_id: child_thread.id.clone(),
                target_host_id: None,
                notify_thread_id: parent_thread.id.clone(),
                timeout_ms: None,
            }),
            Duration::from_secs(3),
        )
        .unwrap();
    let ControlResponse::WatchRegistered(registered) = watch else {
        panic!("watch registration failed")
    };
    let watch_id = registered.record().id.clone();
    let mut observed = false;
    let mut stopped = false;
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        assert!(Instant::now() < deadline, "child failed to stop");
        match wait_event(&handle, &mut guard).event {
            CoreEvent::PromptSubmitted { .. } => panic!("busy parent was interrupted"),
            CoreEvent::TurnStopped { updated_thread, .. } => {
                assert!(observed);
                assert_eq!(updated_thread.id, child_thread.id);
                assert!(!updated_thread.state.is_running());
                stopped = true;
            }
            CoreEvent::WatchdogStatusUpdated { alerts } => {
                if let Some(alert) = alerts.iter().find(|a| a.thread_id == child_thread.id) {
                    assert!(!alert.is_parent);
                    assert_eq!(alert.parent_thread_id.as_ref(), Some(&parent_thread.id));
                    match alert.phase {
                        WatchdogEntryPhase::Observing { .. } => observed = true,
                        WatchdogEntryPhase::Terminated => {
                            assert!(stopped);
                            break;
                        }
                        _ => panic!("unexpected child phase"),
                    }
                }
            }
            _ => {}
        }
    }
    assert_eq!(
        mock.prompt_count_matching(
            |tid, txt| tid == parent_native_tid && is_watch_wake_user_message(txt)
        ),
        0
    );

    // 3. Complete parent's active turn -> queued terminal watch must be delivered immediately!
    mock.emit(serde_json::json!({
        "method": "turn/completed",
        "params": {
            "threadId": parent_native_tid,
            "turn": {
                "id": format!("turn-{parent_native_tid}-1"),
                "status": "completed",
                "durationMs": 50
            }
        }
    }));

    let delivered = wait_for_prompt_submitted(
        &handle,
        &mut guard,
        Duration::from_secs(3),
        |thr, item, _| {
            thr.id == parent_thread.id
                && matches!(
                    item,
                    TranscriptItem::UserMessage { content, .. }
                        if is_watch_wake_user_message(content)
                )
        },
    );
    let (_, item, origin) = delivered.expect("terminal notification after parent becomes idle");
    assert!(matches!(origin, SubmitOrigin::WatchWake { watch_ids } if watch_ids == vec![watch_id]));
    assert!(matches!(item, TranscriptItem::UserMessage { content, .. }
        if content.contains("自动终止") && content.contains(&child_thread.id) && !content.contains("thread_read")));
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if let CoreEvent::ThreadStateUpdated {
            thread_id,
            state: ThreadRunState::Completed,
            ..
        } = wait_event(&handle, &mut guard).event
            && thread_id == parent_thread.id
        {
            break;
        }
    }

    assert_eq!(
        mock.prompt_count_matching(
            |tid, txt| tid == parent_native_tid && is_watch_wake_user_message(txt)
        ),
        1
    );
    assert_eq!(
        mock.prompt_count_matching(|_, txt| is_child_stall_check_user_message(txt)),
        0
    );
    handle.shutdown();
    mock.close_writer();
}

#[test]
fn wo028_excludes_listening_state_armed_watch_active_sub_delegation_and_pending_approval() {
    let mock = ControlledCodexMock::new(vec!["PARENT_INIT".into()]);
    let config = CoreRuntimeConfig::default()
        .with_control_pipe(false)
        .with_stall_observation_window(Duration::from_millis(120))
        .with_child_stall_check_timeout(Some(Duration::from_millis(120)));

    let handle = CoreRuntime::spawn_in_memory_with_all_factories(
        config,
        Some(Arc::clone(&mock.factory)),
        None,
        None,
    );
    let mut guard = EventSeqGuard::new();
    let ws_id = open_test_workspace(&handle, &mut guard, "exclusions");

    // Create & finish parent thread.
    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id.clone(),
            thread_id: None,
            content: "PARENT_INIT".into(),
            harness: HarnessKind::Codex,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::user(None, 0),
            references: Vec::new(),
        })
        .unwrap();
    let (parent_thread, _, _) =
        wait_for_prompt_submitted(&handle, &mut guard, Duration::from_secs(3), |_, _, o| {
            o.is_user()
        })
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if let CoreEvent::ThreadStateUpdated {
            thread_id,
            state: ThreadRunState::Completed,
            ..
        } = wait_event(&handle, &mut guard).event
            && thread_id == parent_thread.id
        {
            break;
        }
    }

    // Spawn child_a (will enter listening state via armed watch on grandchild)
    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id.clone(),
            thread_id: None,
            content: "CHILD_A_LISTENING".into(),
            harness: HarnessKind::Codex,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::Delegation {
                request_id: "req-excl-a".into(),
                parent_thread_id: parent_thread.id.clone(),
            },
            references: Vec::new(),
        })
        .unwrap();
    let (child_a, _, _) =
        wait_for_prompt_submitted(&handle, &mut guard, Duration::from_secs(3), |_, _, o| {
            matches!(o, SubmitOrigin::Delegation { request_id, .. } if request_id == "req-excl-a")
        })
        .unwrap();
    assert!(wait_for_thread_running(
        &handle,
        &mut guard,
        &child_a.id,
        Duration::from_secs(3)
    ));

    // Create a grandchild thread and arm a watch notifying child_a -> child_a is in LISTENING state!
    handle
        .try_send(UiCommand::CreateThread {
            workspace_id: ws_id.clone(),
            title: "grandchild".into(),
            harness: HarnessKind::Codex,
            model_id: None,
            thinking_level: None,
            native_session_id: None,
        })
        .unwrap();
    let grandchild_tid = loop {
        if let CoreEvent::ThreadCreated { thread, .. } = wait_event(&handle, &mut guard).event {
            break thread.id;
        }
    };
    handle
        .control()
        .call(
            ControlRequest::RegisterWatch(RegisterWatchRequest {
                delegation_request_id: None,
                target_thread_id: grandchild_tid.clone(),
                target_host_id: None,
                notify_thread_id: child_a.id.clone(),
                timeout_ms: None,
            }),
            Duration::from_secs(3),
        )
        .unwrap();

    // Spawn child_b (will enter WaitingForInput / pending approval state)
    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id.clone(),
            thread_id: None,
            content: "CHILD_B_APPROVAL".into(),
            harness: HarnessKind::Codex,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::Delegation {
                request_id: "req-excl-b".into(),
                parent_thread_id: parent_thread.id.clone(),
            },
            references: Vec::new(),
        })
        .unwrap();
    let (child_b, _, _) =
        wait_for_prompt_submitted(&handle, &mut guard, Duration::from_secs(3), |_, _, o| {
            matches!(o, SubmitOrigin::Delegation { request_id, .. } if request_id == "req-excl-b")
        })
        .unwrap();
    assert!(wait_for_thread_running(
        &handle,
        &mut guard,
        &child_b.id,
        Duration::from_secs(3)
    ));
    let child_b_native_tid = format!(
        "codex-stall-thr-{}",
        mock.next_native_id.load(Ordering::SeqCst) - 1
    );

    // Send a server approval request to child_b so child_b enters NeedsAttention.
    mock.emit(serde_json::json!({
        "id": 9901,
        "method": "item/commandExecution/requestApproval",
        "params": {
            "threadId": child_b_native_tid,
            "turnId": format!("turn-{child_b_native_tid}-3"),
            "itemId": "cmd-approve-1",
            "command": "echo hi",
            "cwd": "/tmp"
        }
    }));
    let interaction_id = loop {
        if let CoreEvent::InteractionRequested {
            updated_thread,
            item,
        } = wait_event(&handle, &mut guard).event
            && updated_thread.id == child_b.id
        {
            break item.item.interaction_id().unwrap().to_string();
        }
    };

    // Wait > 300ms (2.5x threshold): NEITHER child_a (listening) NOR child_b (pending approval) may fire!
    let false_alarm = wait_for_prompt_submitted(
        &handle,
        &mut guard,
        Duration::from_millis(320),
        |thr, item, _| {
            thr.id == parent_thread.id
                && matches!(
                    item,
                    TranscriptItem::UserMessage { content, .. }
                        if is_watch_wake_user_message(content)
                )
        },
    );
    assert!(
        false_alarm.is_none(),
        "listening child (armed watch) and pending-approval child must NEVER trigger terminal watch"
    );

    // Cancel child_a's watch on grandchild -> child_a leaves listening state, stays silent -> NOW fires!
    handle
        .control()
        .call(
            ControlRequest::CancelWatchesForTarget {
                target_thread_id: grandchild_tid,
                reason: Some("grandchild done".into()),
            },
            Duration::from_secs(3),
        )
        .unwrap();
    let (_, after_listen_item, _) = wait_for_prompt_submitted(
        &handle,
        &mut guard,
        Duration::from_secs(3),
        |thr, item, _| {
            thr.id == parent_thread.id
                && matches!(
                    item,
                    TranscriptItem::UserMessage { content, .. }
                        if is_watch_wake_user_message(content)
                )
        },
    )
    .expect(
        "child_a must trigger terminal watch after leaving listening state and remaining silent",
    );
    if let TranscriptItem::UserMessage { content, .. } = after_listen_item {
        assert!(content.contains(&format!("thread://{}", child_a.id)));
        assert!(!content.contains(&format!("thread://{}", child_b.id)));
    }

    // Resolve child_b's approval -> child_b leaves NeedsAttention; must NOT fire immediately,
    // then MUST fire after another full silence window (>120ms)!
    handle
        .try_send(UiCommand::ResolveApproval {
            thread_id: child_b.id.clone(),
            interaction_id,
            approved: true,
            note: None,
        })
        .unwrap();
    let (_, after_approve_item, _) = wait_for_prompt_submitted(
        &handle,
        &mut guard,
        Duration::from_secs(3),
        |thr, item, _| {
            thr.id == parent_thread.id
                && matches!(
                    item,
                    TranscriptItem::UserMessage { content, .. }
                        if is_watch_wake_user_message(content)
                )
        },
    )
    .expect("child_b must trigger terminal watch after approval resolves and it stays silent");
    if let TranscriptItem::UserMessage { content, .. } = after_approve_item {
        assert!(content.contains(&format!("thread://{}", child_b.id)));
    }
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if let CoreEvent::ThreadStateUpdated {
            thread_id,
            state: ThreadRunState::Completed,
            ..
        } = wait_event(&handle, &mut guard).event
            && thread_id == parent_thread.id
        {
            break;
        }
    }

    handle.shutdown();
    mock.close_writer();
}

fn worker_with_subdelegation() -> (CoreWorker, String, String, String) {
    let mut db = WorkbenchDb::open_in_memory().unwrap();
    let now = unix_epoch_ms();
    let ws = db.open_or_create_project("/tmp/stall-subdel", now).unwrap();
    let parent = db
        .create_thread(&ws.id, "parent", HarnessKind::Codex, None, None, None, now)
        .unwrap();
    let child = db
        .create_thread(&ws.id, "child", HarnessKind::Codex, None, None, None, now)
        .unwrap();
    db.set_thread_lineage(&child.id, Some(&parent.id), None, now)
        .unwrap();
    db.update_thread_state_and_metrics(
        &child.id,
        &ThreadRunState::Running {
            action_summary: "working".into(),
        },
        &TurnMetrics::empty(),
        now,
    )
    .unwrap();
    let grandchild = db
        .create_thread(
            &ws.id,
            "grandchild",
            HarnessKind::Codex,
            None,
            None,
            None,
            now,
        )
        .unwrap();
    db.set_thread_lineage(&grandchild.id, Some(&child.id), None, now)
        .unwrap();
    db.update_thread_state_and_metrics(
        &grandchild.id,
        &ThreadRunState::Running {
            action_summary: "sub-work".into(),
        },
        &TurnMetrics::empty(),
        now,
    )
    .unwrap();

    // Register an active sub-delegation (accepted, running grandchild, NO watch) owned by child.
    let del = register_delegation(
        &mut db,
        &RegisterDelegationRequest {
            caller_principal: format!("thread:{}", child.id),
            request_id: "sub-del-1".into(),
            payload_hash: "hash-1".into(),
            parent_thread_id: Some(child.id.clone()),
            target_host_id: None,
            workspace_id: ws.id.clone(),
            harness: HarnessKind::Codex,
            worktree_branch: None,
            worktree_base_ref: None,
        },
        now,
    )
    .unwrap()
    .record()
    .clone();
    let _ = mark_dispatching(&mut db, &del.id, Some(&grandchild.id), now).unwrap();
    let _ = mark_accepted(
        &mut db,
        &del.id,
        Some(&grandchild.id),
        &NativeAcceptanceEvidence::Codex {
            native_thread_id: "nat-gc".into(),
            turn_id: "t-gc".into(),
            connection_generation: Some(1),
        },
        now,
    )
    .unwrap();

    let (async_tx, async_rx) = flume::bounded(8);
    let (ctrl_tx, _ctrl_rx) = flume::bounded(8);
    let worker = CoreWorker {
        db,
        seq_gen: SeqGenerator::new(),
        subscriptions: EventSubscriptionRegistry::new(),
        shared: Arc::new(SharedChannelState::default()),
        async_result_tx: async_tx,
        async_result_rx: Some(async_rx),
        pending_turn_launches: PendingTurnLaunchGuard::new(),
        codex_dispatch_workers: Vec::new(),
        codex_factory: None,
        codex_client: None,
        codex_catalog: Vec::new(),
        pi_factory: None,
        agy_factory: None,
        agy_native_home: None,
        codex_mode: CoreCodexMode::Disabled,
        pi_mode: CorePiMode::Disabled,
        agy_quota_mode: CoreAgyMode::Disabled,
        btw_tasks: HashMap::new(),
        btw_finished_workers: Vec::new(),
        agy_quota: None,
        agy_quota_in_flight: false,
        agy_quota_worker: None,
        agy_quota_done_rx: None,
        agy_quota_last_fetched_at: None,
        agy_quota_failure_count: 0,
        price_catalog: Arc::new(ModelPriceCatalog::builtin()),
        agy_usage_generations: HashMap::new(),
        agy_usage_in_flight: HashSet::new(),
        agy_usage_queued: HashMap::new(),
        codex_last_billed_totals: HashMap::new(),
        agy_native_reader: Arc::new(FsAgyNativeStateReader::new(None)),
        agy_idle_reclaim_timeout: None,
        agy_wake_poll_interval: DEFAULT_AGY_WAKE_POLL_INTERVAL,
        agy_wake_expect_timeout: DEFAULT_AGY_WAKE_EXPECT_TIMEOUT,
        agy_clients: HashMap::new(),
        agy_session_ids: HashMap::new(),
        agy_config_options: HashMap::new(),
        agy_available_models: HashMap::new(),
        agy_prompt_image_support: HashMap::new(),
        agy_current_modes: HashMap::new(),
        agy_pending_mode_restore: HashMap::new(),
        active_agy_turns: HashMap::new(),
        agy_inflight_tools_by_wire_id: HashMap::new(),
        agy_aborted_prompt_ids: HashMap::new(),
        pending_agy_interactions: HashMap::new(),
        agy_lifecycles: HashMap::new(),
        agy_last_activity_at: HashMap::new(),
        agy_auto_reclaim_blocked_kinds: HashMap::new(),
        agy_reclaim_done_rxs: HashMap::new(),
        agy_reclaim_workers: HashMap::new(),
        last_agy_resume_latency_ms: None,
        last_agy_resumed_session_id: None,
        agy_background_trackers: HashMap::new(),
        agy_wake_observers: HashMap::new(),
        agy_last_emitted_bg_status: HashMap::new(),
        pi_idle_reclaim_timeout: None,
        pi_clients: HashMap::new(),
        pi_catalog: Vec::new(),
        pi_thinking_levels: Vec::new(),
        active_pi_turns: HashMap::new(),
        next_pi_turn_token: 1,
        pi_aborted_turn_tokens: HashMap::new(),
        pi_compacting_threads: HashSet::new(),
        pi_lifecycles: HashMap::new(),
        pi_last_activity_at: HashMap::new(),
        pi_auto_reclaim_blocked_kinds: HashMap::new(),
        pi_reclaim_done_rxs: HashMap::new(),
        pi_reclaim_workers: HashMap::new(),
        last_pi_resume_latency_ms: None,
        last_pi_resumed_session_id: None,
        pending_pi_interactions: HashMap::new(),
        codex_lifecycle: ProcessLifecycleQueue::new(),
        codex_hosted_threads: HashSet::new(),
        compacting_threads: HashSet::new(),
        interrupting_turns: HashMap::new(),
        active_background_tasks: HashMap::new(),
        reclaim_done_rx: None,
        reclaim_worker: None,
        last_resume_latency_ms: None,
        last_resumed_session_id: None,
        native_to_local_thread: HashMap::new(),
        attached_native_threads: HashSet::new(),
        active_turns: HashMap::from([(
            child.id.clone(),
            ActiveCodexTurn {
                connection_generation: 1,
                launch_id: 1,
                native_thread_id: "nat-child".into(),
                turn_id: "t-child".into(),
                prompt_text: "work".into(),
                images: Vec::new(),
                image_sha256s: Vec::new(),
                model_id: None,
                thinking_level: None,
                started_at: Instant::now() - Duration::from_secs(120),
                first_output_at: None,
                last_elapsed_secs: 0,
                last_action_summary: "working".into(),
                turn_metrics: TurnMetrics::empty(),
                in_flight_text: HashMap::new(),
                in_flight_reasoning: HashMap::new(),
                in_flight_tool_output: HashMap::new(),
                pending_file_previews: HashMap::new(),
                confirmed_file_changes: Vec::new(),
            },
        )]),
        cancelled_codex_turns: HashMap::new(),
        codex_cancelled_unconfirmed_launches: HashMap::new(),
        pending_server_requests: HashMap::new(),
        pending_disconnect_checks: HashMap::new(),
        pending_disconnect_retries: HashMap::new(),
        last_completed_turn_ids: HashMap::new(),
        memory_sampler: ProcessTreeSampler::new(),
        last_memory_sample_at: Instant::now(),
        notice_seq: 0,
        control_pipe_name: None,
        session_credentials: SessionCredentialRegistry::new(),
        active_delegations_by_child: HashMap::new(),
        in_flight_watch_wakes: HashMap::new(),
        watchdog: Watchdog::from_runtime(
            &CoreRuntimeConfig::default()
                .with_child_stall_check_timeout(Some(Duration::from_secs(60)))
                .with_stall_observation_window(Duration::from_millis(120)),
        ),
        child_turn_last_activity_at: HashMap::from([(
            child.id.clone(),
            Instant::now() - Duration::from_secs(90),
        )]),
        host_identity: HostIdentity::generate_ephemeral().unwrap(),
        pairing_nonces: PairingNonceRegistry::new(),
        peer_trust_store: LivePeerTrustStore::new(),
        peer_shared: Arc::new(PeerRuntimeShared::new()),
        peer_net: Arc::new(PeerNetworkRuntime::new()),
        peer_control_client: ControlClient::new(ctrl_tx),
        remote_views: RemoteHostViewManager::new(),
        active_remote_stream: None,
        remote_stream_gen: 0,
        remote_watch_subscribers: HashMap::new(),
        peer_relay_url: None,
        peer_relay_tls: RelayTlsConfig::SystemRoots,
        peer_disable_direct_for_test: false,
        next_local_import_batch_id: 0,
        active_local_imports: HashMap::new(),
        local_session_cancel: Arc::new(AtomicBool::new(false)),
        local_session_workers: Vec::new(),
        bili_config: BiliConfig::default(),
        bili_manager: BiliManager::new(),
        bili_injector: BiliLaunchInjector::default(),
        bili_service_status: BiliServiceStatus::Stopped,
        bili_discovered_binary: None,
        bili_pi_plugin: BiliPiPluginStatus::default(),
        bili_codex_ca_path: None,
        bili_codex_ca_missing_reason: None,
        bili_harness_needs_restart: BTreeMap::new(),
        bili_last_checked_at: None,
        bili_last_error: None,
        bili_probe_generation: 0,
        bili_session_in_flight: HashSet::new(),
        bili_cancel: Arc::new(AtomicBool::new(false)),
        bili_workers: Vec::new(),
        codex_bili_fingerprint: None,
        pi_bili_fingerprints: HashMap::new(),
        agy_bili_fingerprints: HashMap::new(),
    };

    (worker, child.id, grandchild.id, del.id)
}

#[test]
fn wo028_excludes_active_sub_delegation_without_watch_and_terminal_states() {
    let (mut worker, id, grandchild, delegation) = worker_with_subdelegation();
    let now = unix_epoch_ms();
    worker.check_stalled_child_threads(now);
    assert!(worker.watchdog.alerts.is_empty());
    assert!(worker.child_turn_last_activity_at[&id].elapsed() < Duration::from_secs(60));
    mark_terminal(
        &mut worker.db,
        &delegation,
        DelegationPhase::Succeeded,
        None,
        None,
        now,
    )
    .unwrap();
    for tid in [&grandchild, &id] {
        worker
            .db
            .update_thread_state_and_metrics(
                tid,
                &ThreadRunState::Completed,
                &TurnMetrics::empty(),
                now,
            )
            .unwrap();
    }
    worker
        .child_turn_last_activity_at
        .insert(id.clone(), Instant::now() - Duration::from_secs(75));
    worker.check_stalled_child_threads(now);
    assert!(worker.watchdog.alerts.is_empty());
    worker
        .db
        .update_thread_state_and_metrics(
            &id,
            &ThreadRunState::Running {
                action_summary: "hung".into(),
            },
            &TurnMetrics::empty(),
            now,
        )
        .unwrap();
    worker
        .child_turn_last_activity_at
        .insert(id.clone(), Instant::now() - Duration::from_secs(75));
    worker.check_stalled_child_threads(now);
    assert!(matches!(
        worker.watchdog.alerts[&id].phase,
        WatchdogEntryPhase::Observing { .. }
    ));
}

fn running_parent() -> (CoreWorker, String) {
    let (mut worker, id, _, delegation) = worker_with_subdelegation();
    let now = unix_epoch_ms();
    mark_terminal(
        &mut worker.db,
        &delegation,
        DelegationPhase::Succeeded,
        None,
        None,
        now,
    )
    .unwrap();
    worker.db.set_thread_lineage(&id, None, None, now).unwrap();
    (worker, id)
}

#[test]
fn wo080_interrupt_ack_alone_does_not_terminate_or_notify() {
    let (mut worker, id, _, delegation) = worker_with_subdelegation();
    let now = unix_epoch_ms();
    mark_terminal(
        &mut worker.db,
        &delegation,
        DelegationPhase::Succeeded,
        None,
        None,
        now,
    )
    .unwrap();
    let mock = ControlledCodexMock::new(Vec::new());
    let client = (mock.factory)().unwrap();
    let events = client.clone_event_receiver();
    worker.codex_client = Some(client);
    worker
        .native_to_local_thread
        .insert("nat-child".into(), id.clone());
    worker.watchdog.window = Duration::ZERO;
    worker.check_stalled_child_threads(now);
    worker.check_stalled_child_threads(now);
    let interrupted = events.recv_timeout(Duration::from_millis(500)).unwrap();
    assert!(worker.has_active_foreground_turn(&id));
    assert!(matches!(
        worker.watchdog.alerts[&id].phase,
        WatchdogEntryPhase::Observing { .. }
    ));
    assert!(
        list_watches(&worker.db, &WatchListFilter::default())
            .unwrap()
            .is_empty()
    );
    assert!(worker.handle_watchdog_codex_event(&interrupted));
    assert!(!worker.has_active_foreground_turn(&id));
    assert!(matches!(
        worker.watchdog.alerts[&id].phase,
        WatchdogEntryPhase::Terminated
    ));
    let pending = list_watches(&worker.db, &WatchListFilter::default()).unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(
        pending[0].terminal_outcome,
        Some(WatchTerminalOutcome::Cancelled)
    );
}

#[test]
fn wo080_parent_wakes_once_until_real_activity_even_after_dismissal() {
    let (mut worker, id) = running_parent();
    let now = unix_epoch_ms();
    let mock = ControlledCodexMock::new(Vec::new());
    worker.codex_client = Some((mock.factory)().unwrap());
    let events = CoreEventReceiver {
        subscription: worker.subscriptions.subscribe(32),
    };
    worker.watchdog.window = Duration::ZERO;
    for _ in 0..4 {
        worker.check_stalled_child_threads(now);
    }
    assert!(matches!(
        worker.watchdog.alerts[&id].phase,
        WatchdogEntryPhase::ParentWakeAttempted
    ));
    worker.handle_command(CoreCommand::DismissWatchdogAlert {
        thread_id: id.clone(),
    });
    for _ in 0..4 {
        worker.check_stalled_child_threads(now);
    }
    assert!(worker.watchdog.alerts.is_empty());
    assert!(worker.has_active_foreground_turn(&id));
    assert_eq!(
        events
            .drain_ready()
            .iter()
            .filter(|event| matches!(&event.event,
        CoreEvent::WatchdogStatusUpdated { alerts } if alerts.iter().any(|alert|
            matches!(alert.phase, WatchdogEntryPhase::ParentWakeAttempted))))
            .count(),
        1
    );
    assert_eq!(mock.probes.load(Ordering::SeqCst), 1);
    worker.record_child_turn_activity(&id);
    worker
        .child_turn_last_activity_at
        .insert(id.clone(), Instant::now() - Duration::from_secs(75));
    worker.check_stalled_child_threads(now);
    worker.check_stalled_child_threads(now);
    assert!(matches!(
        worker.watchdog.alerts[&id].phase,
        WatchdogEntryPhase::ParentWakeAttempted
    ));
    assert_eq!(mock.probes.load(Ordering::SeqCst), 2);
    assert!(mock.received_prompts.lock().unwrap().is_empty());
}

#[test]
fn wo080_parent_tool_and_disabled_auto_wake_block_recovery() {
    let (mut worker, id) = running_parent();
    let now = unix_epoch_ms();
    worker
        .native_to_local_thread
        .insert("nat-child".into(), id.clone());
    let item = CodexThreadItem::WebSearch {
        id: "search".into(),
        query: "query".into(),
    };
    worker.handle_watchdog_codex_event(&CodexEvent::ItemStarted {
        thread_id: "nat-child".into(),
        turn_id: "t-child".into(),
        item: item.clone(),
    });
    worker.check_stalled_child_threads(now);
    assert!(worker.watchdog.alerts.is_empty());
    worker.handle_watchdog_codex_event(&CodexEvent::ItemCompleted {
        thread_id: "nat-child".into(),
        turn_id: "t-child".into(),
        item,
    });
    worker.handle_command(CoreCommand::SetWatchdogConfig {
        config: WatchdogConfig {
            timeout_secs: Some(0),
            auto_wake_parent: false,
            ..Default::default()
        },
    });
    worker.check_stalled_child_threads(now);
    assert!(worker.watchdog.alerts.is_empty());
    worker.handle_command(CoreCommand::SetWatchdogConfig {
        config: WatchdogConfig {
            timeout_secs: Some(0),
            ..Default::default()
        },
    });
    worker.check_stalled_child_threads(now);
    assert!(matches!(
        worker.watchdog.alerts[&id].phase,
        WatchdogEntryPhase::Observing { .. }
    ));
}

#[test]
fn wo080_hot_update_and_disable_cancel_observation() {
    let (mut worker, id) = running_parent();
    let now = unix_epoch_ms();
    let config = WatchdogConfig::default();
    assert_eq!(config.timeout_secs, Some(300));
    assert_eq!(config.observation_secs, 30);
    worker.handle_command(CoreCommand::SetWatchdogConfig {
        config: config.clone(),
    });
    worker.check_stalled_child_threads(now);
    assert!(worker.watchdog.alerts.is_empty());
    worker.handle_command(CoreCommand::SetWatchdogConfig {
        config: WatchdogConfig {
            timeout_secs: Some(5),
            ..config.clone()
        },
    });
    worker.check_stalled_child_threads(now);
    assert!(matches!(
        worker.watchdog.alerts[&id].phase,
        WatchdogEntryPhase::Observing { remaining_secs: 30 }
    ));
    worker.handle_command(CoreCommand::SetWatchdogConfig {
        config: WatchdogConfig {
            timeout_secs: None,
            ..config
        },
    });
    worker.check_stalled_child_threads(now);
    assert!(worker.watchdog.alerts.is_empty());
    assert!(worker.watchdog.states.is_empty());
    assert!(worker.has_active_foreground_turn(&id));
}

#[test]
fn wo080_judge_working_resets_and_late_stalled_result_is_discarded() {
    let (mut worker, id) = running_parent();
    for working in [true, false] {
        let (tx, rx) = flume::bounded(1);
        worker.watchdog.states.insert(
            id.clone(),
            WatchdogObservationState::Judging {
                result: rx,
                deadline: Instant::now() + Duration::from_secs(20),
            },
        );
        if working {
            tx.send(true).unwrap();
        } else {
            worker.record_child_turn_activity(&id);
            assert!(tx.send(false).is_err());
        }
        worker.check_stalled_child_threads(unix_epoch_ms());
        assert!(worker.watchdog.states.is_empty());
        assert!(worker.watchdog.alerts.is_empty());
        assert!(worker.child_turn_last_activity_at[&id].elapsed() < Duration::from_secs(60));
    }
}

#[test]
fn wo080_judge_timeout_falls_back_without_waiting() {
    let (mut worker, id) = running_parent();
    let (_tx, result) = flume::bounded(1);
    worker.watchdog.states.insert(
        id.clone(),
        WatchdogObservationState::Judging {
            result,
            deadline: Instant::now(),
        },
    );
    worker.check_stalled_child_threads(unix_epoch_ms());
    assert!(matches!(
        worker.watchdog.alerts[&id].phase,
        WatchdogEntryPhase::ParentWakeAttempted
    ));
}

#[test]
fn wo028_system_message_helpers_exclude_stall_check_from_user_backfill_and_anchors() {
    let stall_msg = format!(
        "{WORKBENCH_CHILD_STALL_CHECK_PREFIX} 子会话 [wo-022](thread://thr-child) 已超过 60s 无任何动作（非监听态），请通过 thread_read 检查其最新状态与进程，判断是否卡死并处理。"
    );
    let watch_msg = format!(
        "{WORKBENCH_WATCH_WAKE_PREFIX} Watched child thread(s) reached terminal state."
    );
    let real_user = "请继续排查 022 的管道死锁";

    assert!(is_child_stall_check_user_message(&stall_msg));
    assert!(is_child_stall_check_user_message(&format!(
        "  [WORKBENCH CHILD STALL CHECK] test"
    )));
    assert!(!is_child_stall_check_user_message(&watch_msg));
    assert!(!is_child_stall_check_user_message(real_user));

    assert!(is_system_watch_wake_message(&stall_msg));
    assert!(is_system_watch_wake_message(&watch_msg));
    assert!(!is_system_watch_wake_message(real_user));

    // `is_watch_wake_user_message` remains scoped to `[workbench thread watch]` so watch_notice
    // bullet parsing is not disturbed.
    assert!(is_watch_wake_user_message(&watch_msg));
    assert!(!is_watch_wake_user_message(&stall_msg));

    // `is_watch_wake_prompt_text` & `is_user_or_parent_prompt_item` exclude stall checks from
    // 014 history backfill and prompt anchor rails.
    assert!(is_watch_wake_prompt_text(&stall_msg));
    assert!(is_watch_wake_prompt_text(&watch_msg));
    assert!(!is_watch_wake_prompt_text(real_user));

    let user_item = TranscriptItem::user("u1", real_user, "10:00");
    let stall_item = TranscriptItem::user("u2", stall_msg.clone(), "10:01");
    let assistant_item = TranscriptItem::assistant("a1", "收到，正在巡检", "10:01", false);
    assert!(is_user_or_parent_prompt_item(&user_item));
    assert!(!is_user_or_parent_prompt_item(&stall_item));
    assert!(!is_user_or_parent_prompt_item(&assistant_item));

    let anchors = build_prompt_anchors_from_items([
        (1, &user_item),
        (2, &stall_item),
        (3, &assistant_item),
    ]);
    assert_eq!(anchors.len(), 1);
    assert_eq!(anchors[0].item_id, "u1");
    assert_eq!(anchors[0].prompt_preview, real_user);

    // Verify SQLite rollback target inspection also blocks editing stall-check notices.
    let mut db = WorkbenchDb::open_in_memory().unwrap();
    let now = unix_epoch_ms();
    let ws = db.open_or_create_project("/tmp/stall-sysmsg", now).unwrap();
    let thr = db
        .create_thread(&ws.id, "parent", HarnessKind::Agy, None, None, None, now)
        .unwrap();
    db.append_transcript_item(&thr.id, &user_item, now).unwrap();
    db.append_transcript_item(&thr.id, &stall_item, now)
        .unwrap();
    let info = db
        .resolve_agy_rollback_target(&thr.id, "u2")
        .unwrap()
        .expect("target must exist");
    assert!(info.target_is_watch_wake);
}
