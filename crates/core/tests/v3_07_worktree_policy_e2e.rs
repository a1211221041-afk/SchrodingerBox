//! End-to-end integration tests for `V3-07`:
//! - Real `git init` repository parallel `--worktree branch-a` / `--worktree branch-b` isolation,
//!   child session `cwd` binding, SQLite persistence, and cold-start snapshot hydration.
//! - Unity project detection + `worktree_policy = forbid` hard rejection across ALL 4 entrypoints
//!   (local Core, CLI/Named Pipe session control, Codex `dynamicTools`, and remote Peer RPC) with
//!   zero worktree creation.
//! - Strict Git ref security validation rejecting option injection (`--upload-pack=...`) and path
//!   traversal (`../escape`) across all entrypoints.

use std::io::{BufRead, BufReader, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use workbench_core::command::{
    CodexClientFactory, CoreEvent, CoreHandle, CoreRuntime, CoreRuntimeConfig, UiCommand,
};
use workbench_core::control::{
    ControlClient, ControlRequest, ControlResponse, SessionControlCommand, SessionToolReply,
};
use workbench_core::delegation::{
    WORKTREE_FORBIDDEN_ERROR_CODE, VerifiedToolCaller, execute_dynamic_tool_call,
    managed_worktrees_root,
};
use workbench_core::harness::codex::{
    CodexClient, CodexDynamicToolOutputItem, default_workbench_dynamic_tools,
};
use workbench_core::model::{HarnessKind, ThreadWorktreeInfo, WorktreePolicy, detect_unity_project};
use workbench_core::peer::{
    PeerRpcClient, RemoteDelegateStartParams, authorize_remote_request_json,
};
use workbench_core::store::{WorkbenchDb, unix_epoch_ms};

fn write_json_line(w: &mut impl Write, val: Value) {
    let mut s = serde_json::to_string(&val).unwrap();
    s.push('\n');
    w.write_all(s.as_bytes()).unwrap();
    w.flush().unwrap();
}

fn run_git(repo: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .current_dir(repo)
        .args(args)
        .output()
        .unwrap_or_else(|e| panic!("failed to run git {:?}: {e}", args));
    assert!(
        output.status.success(),
        "git {:?} failed in {}:\nstdout: {}\nstderr: {}",
        args,
        repo.display(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

fn init_real_git_repo(repo_dir: &Path) {
    std::fs::create_dir_all(repo_dir).unwrap();
    run_git(repo_dir, &["init"]);
    run_git(repo_dir, &["config", "user.email", "v307-test@example.com"]);
    run_git(repo_dir, &["config", "user.name", "V307 Tester"]);
    std::fs::write(repo_dir.join("README.md"), "base repo content\n").unwrap();
    run_git(repo_dir, &["add", "README.md"]);
    run_git(repo_dir, &["commit", "-m", "initial commit"]);
    run_git(repo_dir, &["tag", "base-v1"]);
}

fn recv_matching<F, T>(handle: &CoreHandle, timeout: Duration, mut pred: F) -> T
where
    F: FnMut(CoreEvent) -> Option<T>,
{
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if let Some(ev) = handle.recv_event_timeout(remaining.min(Duration::from_millis(200)))
            && let Some(matched) = pred(ev.event)
        {
            return matched;
        }
    }
    panic!("timed out waiting for expected CoreEvent");
}

fn normalize_path_for_cmp(p: &str) -> String {
    let stripped = p.trim().strip_prefix(r"\\?\").unwrap_or(p.trim());
    stripped.replace('/', "\\").to_ascii_lowercase()
}

fn exec_session_tool(
    ctrl: &ControlClient,
    caller_thread_id: &str,
    harness: HarnessKind,
    caller_principal: &str,
    command: SessionControlCommand,
    arguments: Value,
) -> SessionToolReply {
    match ctrl
        .call(
            ControlRequest::ExecuteSessionTool {
                caller_thread_id: caller_thread_id.to_string(),
                harness,
                caller_principal: caller_principal.to_string(),
                command,
                arguments,
            },
            Duration::from_secs(5),
        )
        .expect("execute session tool control call")
    {
        ControlResponse::SessionToolResult(reply) => reply,
        other => panic!("unexpected ControlResponse: {other:?}"),
    }
}

type StartedCwdLog = Arc<Mutex<Vec<(String, Option<String>)>>>;

/// Mock Codex server that records every `thread/start` `cwd` received and optionally triggers a
/// server-initiated `item/tool/call` (`delegate_start`) during the first turn.
fn mock_codex_worktree_factory(
    started_cwds: StartedCwdLog,
    dynamic_tool_call: Option<Value>,
    dynamic_tool_reply: Arc<Mutex<Option<Value>>>,
) -> CodexClientFactory {
    let tool_call = Arc::new(Mutex::new(dynamic_tool_call));
    Arc::new(move || {
        let (c2s_read, c2s_write) = std::io::pipe().unwrap();
        let (s2c_read, mut s2c_write) = std::io::pipe().unwrap();
        let cwds = Arc::clone(&started_cwds);
        let pending_tool = Arc::clone(&tool_call);
        let tool_reply_slot = Arc::clone(&dynamic_tool_reply);

        thread::spawn(move || {
            let mut br = BufReader::new(c2s_read);
            let mut line = String::new();
            let mut thread_seq = 0usize;
            let mut turn_seq = 0usize;

            loop {
                line.clear();
                if br.read_line(&mut line).unwrap_or(0) == 0 {
                    break;
                }
                let Ok(msg) = serde_json::from_str::<Value>(line.trim()) else {
                    continue;
                };
                if msg.get("method").is_none() && msg.get("id").and_then(Value::as_str) == Some("dyn-tool-v307") {
                    *tool_reply_slot.lock().unwrap() = Some(msg.clone());
                    continue;
                }
                match msg.get("method").and_then(Value::as_str) {
                    Some("initialize") => write_json_line(
                        &mut s2c_write,
                        json!({
                            "id": msg["id"],
                            "result": { "userAgent": "mock-codex/v307", "codexHome": "C:\\mock" }
                        }),
                    ),
                    Some("initialized") => {}
                    Some("thread/start") => {
                        thread_seq += 1;
                        let ntid = format!("nat-v307-thr-{thread_seq}");
                        let cwd = msg["params"]["cwd"].as_str().map(str::to_string);
                        cwds.lock().unwrap().push((ntid.clone(), cwd));
                        write_json_line(
                            &mut s2c_write,
                            json!({
                                "id": msg["id"],
                                "result": { "thread": { "id": ntid }, "model": "gpt-6" }
                            }),
                        );
                    }
                    Some("thread/resume") => {
                        let ntid = msg["params"]["threadId"]
                            .as_str()
                            .unwrap_or("nat-resumed")
                            .to_string();
                        write_json_line(
                            &mut s2c_write,
                            json!({
                                "id": msg["id"],
                                "result": { "thread": { "id": ntid }, "model": "gpt-6" }
                            }),
                        );
                    }
                    Some("turn/start") => {
                        turn_seq += 1;
                        let ntid = msg["params"]["threadId"].as_str().unwrap().to_string();
                        let turn_id = format!("turn-v307-{turn_seq}");
                        let item_id = format!("msg-v307-{turn_seq}");
                        write_json_line(
                            &mut s2c_write,
                            json!({
                                "id": msg["id"],
                                "result": { "turn": { "id": turn_id, "status": "inProgress" } }
                            }),
                        );
                        write_json_line(
                            &mut s2c_write,
                            json!({
                                "method": "turn/started",
                                "params": { "threadId": ntid, "turn": { "id": turn_id, "status": "inProgress" } }
                            }),
                        );
                        if let Some(tool_args) = pending_tool.lock().unwrap().take() {
                            write_json_line(
                                &mut s2c_write,
                                json!({
                                    "id": "dyn-tool-v307",
                                    "method": "item/tool/call",
                                    "params": {
                                        "threadId": ntid,
                                        "turnId": turn_id,
                                        "callId": "call-v307-1",
                                        "tool": "delegate_start",
                                        "arguments": tool_args,
                                    }
                                }),
                            );
                            // Wait briefly for the tool reply before completing the turn.
                            for _ in 0..50 {
                                line.clear();
                                if br.read_line(&mut line).unwrap_or(0) == 0 {
                                    break;
                                }
                                if let Ok(reply) = serde_json::from_str::<Value>(line.trim())
                                    && reply.get("id").and_then(Value::as_str) == Some("dyn-tool-v307")
                                {
                                    *tool_reply_slot.lock().unwrap() = Some(reply);
                                    break;
                                }
                            }
                        }
                        write_json_line(
                            &mut s2c_write,
                            json!({
                                "method": "item/completed",
                                "params": {
                                    "threadId": ntid,
                                    "turnId": turn_id,
                                    "item": { "type": "agentMessage", "id": item_id, "text": "done" }
                                }
                            }),
                        );
                        write_json_line(
                            &mut s2c_write,
                            json!({
                                "method": "turn/completed",
                                "params": {
                                    "threadId": ntid,
                                    "turn": { "id": turn_id, "status": "completed" }
                                }
                            }),
                        );
                    }
                    _ => {}
                }
            }
        });

        Ok(CodexClient::from_io(s2c_read, c2s_write, None))
    })
}

#[test]
fn v3_07_parallel_managed_worktrees_on_real_git_repo_isolate_branches_paths_and_child_cwds() {
    let now = unix_epoch_ms();
    let root = std::env::temp_dir().join(format!("gpui-wb-v307-parallel-{}-{now}", std::process::id()));
    let repo_dir = root.join("main-repo");
    let db_path = root.join("workbench.sqlite");
    init_real_git_repo(&repo_dir);

    let started_cwds = Arc::new(Mutex::new(Vec::new()));
    let dummy_reply = Arc::new(Mutex::new(None));
    let factory = mock_codex_worktree_factory(Arc::clone(&started_cwds), None, dummy_reply);
    let cfg = CoreRuntimeConfig::default().with_control_pipe(false);
    let handle = CoreRuntime::spawn_file_with_codex_factory(db_path.clone(), cfg, factory);

    // Open the real Git repository as a workspace project.
    handle
        .try_send(UiCommand::OpenWorkspace {
            path: repo_dir.to_string_lossy().to_string(),
        })
        .unwrap();
    let project = recv_matching(&handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::WorkspaceOpened { project, .. } => Some(project),
        _ => None,
    });
    assert!(!project.is_unity_project);
    assert_eq!(project.worktree_policy, WorktreePolicy::Allow);

    // Create parent thread.
    handle
        .try_send(UiCommand::CreateThread {
            workspace_id: project.id.clone(),
            title: "并行工作树主控".into(),
            harness: HarnessKind::Codex,
            model_id: None,
            thinking_level: None,
            native_session_id: None,
        })
        .unwrap();
    let parent = recv_matching(&handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ThreadCreated { thread, .. } => Some(thread),
        _ => None,
    });

    let ctrl = handle.control();

    // Parallel delegation #1: `--worktree branch-a`
    let reply_a = exec_session_tool(
        ctrl,
        &parent.id,
        HarnessKind::Codex,
        &format!("codex:{}", parent.id),
        SessionControlCommand::DelegateStart,
        json!({
            "request_id": "req-wt-a",
            "prompt": "implement feature A",
            "harness": "codex",
            "worktree": "branch-a",
        }),
    );
    assert!(reply_a.ok, "branch-a failed: {:?}", reply_a.body);
    let child_a_id = reply_a.body["delegation"]["child_thread_id"]
        .as_str()
        .expect("child_a thread id")
        .to_string();
    let wt_a_path = reply_a.body["worktree_path"]
        .as_str()
        .expect("worktree_a path")
        .to_string();
    assert_eq!(reply_a.body["worktree_branch"], "branch-a");

    // Parallel delegation #2: `--worktree branch-b --base base-v1`
    let reply_b = exec_session_tool(
        ctrl,
        &parent.id,
        HarnessKind::Codex,
        &format!("codex:{}", parent.id),
        SessionControlCommand::DelegateStart,
        json!({
            "request_id": "req-wt-b",
            "prompt": "implement feature B",
            "harness": "codex",
            "worktree": "branch-b",
            "base_ref": "base-v1",
        }),
    );
    assert!(reply_b.ok, "branch-b failed: {:?}", reply_b.body);
    let child_b_id = reply_b.body["delegation"]["child_thread_id"]
        .as_str()
        .expect("child_b thread id")
        .to_string();
    let wt_b_path = reply_b.body["worktree_path"]
        .as_str()
        .expect("worktree_b path")
        .to_string();
    assert_eq!(reply_b.body["worktree_branch"], "branch-b");
    assert_eq!(reply_b.body["worktree_base_ref"], "base-v1");

    // Verify `worktree_branch` is part of the idempotency payload hash (same request_id + different branch -> 409).
    let conflict = exec_session_tool(
        ctrl,
        &parent.id,
        HarnessKind::Codex,
        &format!("codex:{}", parent.id),
        SessionControlCommand::DelegateStart,
        json!({
            "request_id": "req-wt-a",
            "prompt": "implement feature A",
            "harness": "codex",
            "worktree": "branch-a-different",
        }),
    );
    assert!(!conflict.ok);
    assert_eq!(conflict.status_code, 409);

    // Wait for both `ThreadWorktreeUpdated` events and both child Codex turns to start with isolated cwds.
    let mut seen_wt_events: Vec<(String, ThreadWorktreeInfo)> = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && (seen_wt_events.len() < 2 || started_cwds.lock().unwrap().len() < 2) {
        if let Some(ev) = handle.recv_event_timeout(Duration::from_millis(100))
            && let CoreEvent::ThreadWorktreeUpdated { thread_id, worktree } = ev.event
        {
            seen_wt_events.push((thread_id, worktree));
        }
    }
    assert_eq!(seen_wt_events.len(), 2, "expected 2 ThreadWorktreeUpdated events");

    let recorded_cwds: Vec<String> = started_cwds
        .lock()
        .unwrap()
        .iter()
        .filter_map(|(_, cwd)| cwd.clone())
        .map(|p| normalize_path_for_cmp(&p))
        .collect();
    assert!(
        recorded_cwds.contains(&normalize_path_for_cmp(&wt_a_path)),
        "expected child A Codex thread/start cwd '{}' in {:?}",
        wt_a_path,
        recorded_cwds
    );
    assert!(
        recorded_cwds.contains(&normalize_path_for_cmp(&wt_b_path)),
        "expected child B Codex thread/start cwd '{}' in {:?}",
        wt_b_path,
        recorded_cwds
    );
    assert!(
        !recorded_cwds.contains(&normalize_path_for_cmp(&repo_dir.to_string_lossy())),
        "isolated worktree children must not use main repo cwd"
    );

    // Verify both managed worktree directories exist independently under `<repo>.worktrees/`.
    let wt_a_dir = PathBuf::from(&wt_a_path);
    let wt_b_dir = PathBuf::from(&wt_b_path);
    assert!(wt_a_dir.is_dir());
    assert!(wt_b_dir.is_dir());
    assert_ne!(normalize_path_for_cmp(&wt_a_path), normalize_path_for_cmp(&wt_b_path));

    // Verify independent git branches and isolated file writes (no cross-contamination, no auto-merge/delete).
    assert_eq!(run_git(&wt_a_dir, &["rev-parse", "--abbrev-ref", "HEAD"]), "branch-a");
    assert_eq!(run_git(&wt_b_dir, &["rev-parse", "--abbrev-ref", "HEAD"]), "branch-b");
    std::fs::write(wt_a_dir.join("only-a.txt"), "from branch-a\n").unwrap();
    std::fs::write(wt_b_dir.join("only-b.txt"), "from branch-b\n").unwrap();
    assert!(!wt_b_dir.join("only-a.txt").exists());
    assert!(!wt_a_dir.join("only-b.txt").exists());
    assert!(!repo_dir.join("only-a.txt").exists());
    assert!(!repo_dir.join("only-b.txt").exists());

    let wt_list = run_git(&repo_dir, &["worktree", "list"]);
    assert!(wt_list.contains("branch-a"), "git worktree list missing branch-a: {wt_list}");
    assert!(wt_list.contains("branch-b"), "git worktree list missing branch-b: {wt_list}");

    handle.shutdown_sync();

    // Verify SQLite persistence across restart (`threads`, `delegation_requests`, `InitialStoreSnapshot`).
    let db = WorkbenchDb::open(&db_path).expect("reopen db");
    let persisted_a = db.get_thread_worktree(&child_a_id).unwrap().expect("child A worktree");
    let persisted_b = db.get_thread_worktree(&child_b_id).unwrap().expect("child B worktree");
    assert_eq!(persisted_a.branch, "branch-a");
    assert_eq!(persisted_a.base_ref, None);
    assert_eq!(normalize_path_for_cmp(&persisted_a.path), normalize_path_for_cmp(&wt_a_path));
    assert_eq!(persisted_b.branch, "branch-b");
    assert_eq!(persisted_b.base_ref.as_deref(), Some("base-v1"));
    assert_eq!(normalize_path_for_cmp(&persisted_b.path), normalize_path_for_cmp(&wt_b_path));

    let snap = db.load_initial_snapshot(50, unix_epoch_ms()).unwrap();
    assert_eq!(snap.thread_worktrees.get(&child_a_id), Some(&persisted_a));
    assert_eq!(snap.thread_worktrees.get(&child_b_id), Some(&persisted_b));

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn v3_07_forbid_policy_hard_rejects_worktree_across_local_cli_codex_and_peer_rpc_and_blocks_unsafe_refs() {
    // Verify Codex dynamic tool schema advertises worktree fields.
    let tools = default_workbench_dynamic_tools();
    let delegate_tool = tools
        .iter()
        .find(|t| t.name == "delegate_start")
        .expect("delegate_start dynamic tool");
    let props = &delegate_tool.input_schema["properties"];
    assert!(props.get("worktree").is_some(), "codex schema missing worktree");
    assert!(props.get("worktree_branch").is_some(), "codex schema missing worktree_branch");
    assert!(props.get("worktree_base_ref").is_some(), "codex schema missing worktree_base_ref");
    assert!(props.get("base_ref").is_some(), "codex schema missing base_ref");

    let now = unix_epoch_ms();
    let root = std::env::temp_dir().join(format!("gpui-wb-v307-forbid-{}-{now}", std::process::id()));
    let unity_repo = root.join("unity-game-repo");
    init_real_git_repo(&unity_repo);
    std::fs::create_dir_all(unity_repo.join("Assets")).unwrap();
    std::fs::create_dir_all(unity_repo.join("ProjectSettings")).unwrap();
    std::fs::write(
        unity_repo.join("ProjectSettings").join("ProjectVersion.txt"),
        "m_EditorVersion: 6000.0.23f1\n",
    )
    .unwrap();
    assert!(detect_unity_project(&unity_repo.to_string_lossy()));

    let db_a_path = root.join("host-a.sqlite");
    let db_b_path = root.join("host-b.sqlite");

    // Host B hosts the Unity repo, shares it, and configures `worktree_policy = forbid`.
    // Also arm a Codex server-initiated `item/tool/call` (`delegate_start` with `worktree`) to test
    // the real Codex dynamicTools path through `CoreWorker`.
    let cwds_b = Arc::new(Mutex::new(Vec::new()));
    let codex_tool_reply = Arc::new(Mutex::new(None));
    let factory_b = mock_codex_worktree_factory(
        Arc::clone(&cwds_b),
        Some(json!({
            "request_id": "req-codex-dyn-forbid-1",
            "prompt": "codex tool trying worktree on forbid project",
            "harness": "codex",
            "worktree": "codex-forbidden-branch",
        })),
        Arc::clone(&codex_tool_reply),
    );

    let cfg_a = CoreRuntimeConfig::default()
        .with_control_pipe(false)
        .with_peer_listen_addr(
            Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)),
            true,
        );
    let cfg_b = CoreRuntimeConfig::default()
        .with_control_pipe(false)
        .with_peer_listen_addr(
            Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)),
            true,
        );

    let host_a = CoreRuntime::spawn_file(db_a_path, cfg_a);
    let host_b = CoreRuntime::spawn_file_with_codex_factory(db_b_path.clone(), cfg_b, factory_b);

    let (host_a_id, listen_a) = recv_matching(&host_a, Duration::from_secs(5), |ev| match ev {
        CoreEvent::PeerServerStarted { host_id, listen_addr } => Some((host_id, listen_addr)),
        _ => None,
    });
    let (host_b_id, listen_b) = recv_matching(&host_b, Duration::from_secs(5), |ev| match ev {
        CoreEvent::PeerServerStarted { host_id, listen_addr } => Some((host_id, listen_addr)),
        _ => None,
    });

    // Pair Host A <-> Host B.
    host_a
        .try_send(UiCommand::GeneratePairingCode {
            display_name: "Host-A".into(),
            endpoints: vec![listen_a],
            relay_url: None,
            ttl_ms: None,
        })
        .unwrap();
    let code_a = recv_matching(&host_a, Duration::from_secs(5), |ev| match ev {
        CoreEvent::PairingCodeGenerated(issued) => Some(issued.code),
        _ => None,
    });
    host_b
        .try_send(UiCommand::GeneratePairingCode {
            display_name: "Host-B".into(),
            endpoints: vec![listen_b.clone()],
            relay_url: None,
            ttl_ms: None,
        })
        .unwrap();
    let code_b = recv_matching(&host_b, Duration::from_secs(5), |ev| match ev {
        CoreEvent::PairingCodeGenerated(issued) => Some(issued.code),
        _ => None,
    });
    host_a.try_send(UiCommand::ConsumePairingCode { code: code_b }).unwrap();
    recv_matching(&host_a, Duration::from_secs(5), |ev| {
        matches!(ev, CoreEvent::PeerPaired { .. }).then_some(())
    });
    host_b.try_send(UiCommand::ConsumePairingCode { code: code_a }).unwrap();
    recv_matching(&host_b, Duration::from_secs(5), |ev| {
        matches!(ev, CoreEvent::PeerPaired { .. }).then_some(())
    });

    // Open Unity repo on Host B -> verify Unity detection -> set `worktree_policy = forbid` -> share.
    host_b
        .try_send(UiCommand::OpenWorkspace {
            path: unity_repo.to_string_lossy().to_string(),
        })
        .unwrap();
    let project_b = recv_matching(&host_b, Duration::from_secs(5), |ev| match ev {
        CoreEvent::WorkspaceOpened { project, .. } => Some(project),
        _ => None,
    });
    assert!(project_b.is_unity_project);

    host_b
        .try_send(UiCommand::SetProjectWorktreePolicy {
            project_id: project_b.id.clone(),
            policy: WorktreePolicy::Forbid,
        })
        .unwrap();
    let updated_proj_b = recv_matching(&host_b, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ProjectWorktreePolicyUpdated { project, .. } => Some(project),
        _ => None,
    });
    assert_eq!(updated_proj_b.worktree_policy, WorktreePolicy::Forbid);

    host_b
        .try_send(UiCommand::SetSharedWorkspaceEnabled {
            project_id: project_b.id.clone(),
            shared_workspace_id: Some("sws-unity-forbid".into()),
            enabled: true,
        })
        .unwrap();
    recv_matching(&host_b, Duration::from_secs(5), |ev| {
        matches!(ev, CoreEvent::SharedWorkspaceUpdated { .. }).then_some(())
    });

    {
        let mut allowed_models = std::collections::BTreeMap::new();
        allowed_models.insert(HarnessKind::Codex, vec!["gpt-6".into(), "gpt-5.4".into()]);
        host_b
            .try_send(UiCommand::UpdatePeerGrant {
                peer_id: host_a_id.clone(),
                expected_version: 0,
                draft: workbench_core::peer::PeerGrantDraft {
                    allowed_workspace_ids: vec!["sws-unity-forbid".into()],
                    allowed_harnesses: vec![HarnessKind::Codex],
                    allowed_models,
                    capabilities: workbench_core::peer::PeerCapabilities::full_for_tests(),
                    expires_at_ms: None,
                },
            })
            .unwrap();
        recv_matching(&host_b, Duration::from_secs(5), |ev| {
            matches!(ev, CoreEvent::PeerGrantUpdated { .. }).then_some(())
        });
    }

    // Create a local thread on Host B.
    host_b
        .try_send(UiCommand::CreateThread {
            workspace_id: project_b.id.clone(),
            title: "Unity 主会话".into(),
            harness: HarnessKind::Codex,
            model_id: None,
            thinking_level: None,
            native_session_id: None,
        })
        .unwrap();
    let parent_b = recv_matching(&host_b, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ThreadCreated { thread, .. } => Some(thread),
        _ => None,
    });

    // Entrypoint 1: Local CLI / Session Control Pipe path (`ControlClient` -> `ExecuteSessionTool`).
    let cli_reply = exec_session_tool(
        host_b.control(),
        &parent_b.id,
        HarnessKind::Pi,
        &format!("pi:{}", parent_b.id),
        SessionControlCommand::DelegateStart,
        json!({
            "request_id": "req-cli-forbid-1",
            "prompt": "cli attempting worktree on forbid project",
            "harness": "codex",
            "worktree": "cli-forbidden-branch",
        }),
    );
    assert!(!cli_reply.ok);
    assert_eq!(cli_reply.status_code, 403);
    assert_eq!(cli_reply.body["error"], WORKTREE_FORBIDDEN_ERROR_CODE);

    // Entrypoint 2: Real Codex `dynamicTools` (`item/tool/call` over Codex RPC into CoreWorker).
    host_b
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: project_b.id.clone(),
            thread_id: Some(parent_b.id.clone()),
            content: "trigger codex dynamic tool delegate_start with worktree".into(),
            harness: HarnessKind::Codex,
            model_id: None,
            thinking_level: None,
            origin: workbench_core::model::SubmitOrigin::user(Some(&parent_b.id), 1),
            references: Vec::new(),
        })
        .unwrap();
    let dyn_reply = {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(reply) = codex_tool_reply.lock().unwrap().clone() {
                break reply;
            }
            assert!(Instant::now() < deadline, "timed out waiting for Codex dynamic tool reply");
            thread::sleep(Duration::from_millis(25));
        }
    };
    assert_eq!(dyn_reply["result"]["success"], false);
    let dyn_text = dyn_reply["result"]["contentItems"][0]["text"]
        .as_str()
        .expect("dynamic tool response JSON text");
    let dyn_body: Value = serde_json::from_str(dyn_text).unwrap();
    assert_eq!(dyn_body["status_code"], 403);
    assert_eq!(dyn_body["error"], WORKTREE_FORBIDDEN_ERROR_CODE);

    // Entrypoint 3: Remote Peer RPC (`PeerRpcClient::delegate_start` over real mTLS).
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let connector_a = host_a.peer_mtls_connector().unwrap();
        let client = PeerRpcClient::connect_tcp(&connector_a, &host_b_id, &listen_b)
            .await
            .expect("connect A -> B");
        let peer_err = client
            .delegate_start(&RemoteDelegateStartParams {
                request_id: "req-peer-forbid-1".into(),
                payload_hash: None,
                shared_workspace_id: "sws-unity-forbid".into(),
                harness: HarnessKind::Codex,
                prompt: "remote attempting worktree on forbid project".into(),
                parent_thread_id: None,
                model_id: None,
                thinking_level: None,
                references: Vec::new(),
                watch: false,
                watch_timeout_ms: None,
                worktree_branch: Some("remote-forbidden-branch".into()),
                worktree_base_ref: None,
            })
            .await
            .expect_err("remote Peer RPC must hard-reject worktree when project is forbid");
        assert_eq!(peer_err.status_code, 403);
        assert_eq!(peer_err.code, WORKTREE_FORBIDDEN_ERROR_CODE);

        // Unsafe branch names (Git option injection & path traversal) must also be rejected over Peer RPC.
        for bad in ["--upload-pack=evil", "../escape", r"C:\evil"] {
            let bad_err = client
                .delegate_start(&RemoteDelegateStartParams {
                    request_id: format!("req-peer-bad-{}", bad.len()),
                    payload_hash: None,
                    shared_workspace_id: "sws-unity-forbid".into(),
                    harness: HarnessKind::Codex,
                    prompt: "unsafe ref test".into(),
                    parent_thread_id: None,
                    model_id: None,
                    thinking_level: None,
                    references: Vec::new(),
                    watch: false,
                    watch_timeout_ms: None,
                    worktree_branch: Some(bad.into()),
                    worktree_base_ref: None,
                })
                .await
                .expect_err("unsafe ref must be rejected over Peer RPC");
            assert_eq!(bad_err.status_code, 400);
            assert_eq!(bad_err.code, "invalid_worktree_ref");
        }
    });

    // Entrypoint 4: Direct local Core (`execute_dynamic_tool_call`) + `peer::policy::authorize_remote_request_json`.
    host_a.shutdown_sync();
    host_b.shutdown_sync();

    {
        let mut db_b = WorkbenchDb::open(&db_b_path).unwrap();
        let caller = VerifiedToolCaller::for_codex(&parent_b.id, "nat-direct", &project_b.id);
        let direct_resp = execute_dynamic_tool_call(
            &mut db_b,
            &caller,
            "delegate_start",
            &json!({
                "request_id": "req-local-forbid-1",
                "prompt": "direct local call on forbid project",
                "worktree": "local-forbidden-branch",
            }),
            unix_epoch_ms(),
        );
        assert!(!direct_resp.success);
        let text = match &direct_resp.content_items[0] {
            CodexDynamicToolOutputItem::InputText { text } => text,
        };
        let parsed: Value = serde_json::from_str(text).unwrap();
        assert_eq!(parsed["status_code"], 403);
        assert_eq!(parsed["error"], WORKTREE_FORBIDDEN_ERROR_CODE);

        // Unsafe branch names rejected locally with 400.
        for bad in ["--upload-pack=evil", "../escape", r"D:\abs", "a..b"] {
            let bad_resp = execute_dynamic_tool_call(
                &mut db_b,
                &caller,
                "delegate_start",
                &json!({
                    "request_id": format!("req-local-bad-{}", bad.len()),
                    "prompt": "unsafe local ref",
                    "worktree": bad,
                }),
                unix_epoch_ms(),
            );
            assert!(!bad_resp.success);
            let t = match &bad_resp.content_items[0] {
                CodexDynamicToolOutputItem::InputText { text } => text,
            };
            let v: Value = serde_json::from_str(t).unwrap();
            assert_eq!(v["status_code"], 400);
            assert_eq!(v["error"], "invalid_worktree_ref");
        }

        // `peer::policy::authorize_remote_request_json` also enforces forbid & blocks `worktree_path`.
        let policy_forbid = authorize_remote_request_json(
            &db_b,
            "host-a",
            &json!({
                "method": "delegate_start",
                "params": {
                    "request_id": "req-pol-forbid",
                    "shared_workspace_id": "sws-unity-forbid",
                    "harness": "Codex",
                    "prompt": "policy check",
                    "worktree_branch": "pol-branch",
                }
            })
            .to_string(),
        )
        .expect_err("policy must reject forbid worktree");
        assert_eq!(policy_forbid.status_code, 403);
        assert_eq!(policy_forbid.code, WORKTREE_FORBIDDEN_ERROR_CODE);

        let policy_path_inject = authorize_remote_request_json(
            &db_b,
            "host-a",
            &json!({
                "method": "delegate_start",
                "params": {
                    "request_id": "req-pol-path",
                    "shared_workspace_id": "sws-unity-forbid",
                    "harness": "Codex",
                    "prompt": "inject worktree_path",
                    "worktree_path": "C:\\evil",
                }
            })
            .to_string(),
        )
        .expect_err("policy must blacklist worktree_path");
        assert_eq!(policy_path_inject.status_code, 403);
        assert_eq!(policy_path_inject.code, "forbidden_field");
    }

    // Zero worktrees created on disk and zero new branches created in Git!
    let managed_root = managed_worktrees_root(&unity_repo).unwrap();
    assert!(
        !managed_root.exists(),
        "forbid policy must never create managed worktree directory '{}'",
        managed_root.display()
    );
    let branches = run_git(&unity_repo, &["branch", "--list"]);
    for forbidden in [
        "cli-forbidden-branch",
        "codex-forbidden-branch",
        "remote-forbidden-branch",
        "local-forbidden-branch",
    ] {
        assert!(
            !branches.contains(forbidden),
            "forbidden branch '{forbidden}' must not exist in git: {branches}"
        );
    }

    let _ = std::fs::remove_dir_all(&root);
}
