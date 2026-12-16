#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod cards;
mod composer;
mod layout;
mod right_panel;
mod sidebar;
mod theme;
mod thread;
#[allow(clippy::collapsible_if)]
mod window;

use std::path::PathBuf;
use std::sync::Arc;

use gpui::{App, AppContext as _, Global, QuitMode, WeakEntity, WindowHandle};
use gpui_component::Root;
use gpui_kit_assets::icon_assets;
use workbench_core::command::{CoreHandle, CoreRuntime, CoreRuntimeConfig, UiCommand};
use workbench_core::process::{
    CloseDecision, CloseRequest, LifecycleMode, ParentWatchTarget, WindowClosePolicy,
    arm_parent_exit_watchdog_from_env, spawn_parent_exit_watchdog,
};
use workbench_core::replay::{
    DEFAULT_BENCH_TOKEN_COUNT, DEFAULT_REPLAY_TOKENS_PER_SEC, DEFAULT_STRESS_ITEMS_PER_THREAD,
    DEFAULT_STRESS_THREAD_COUNT, ReplayScenario, generate_stress_sqlite_db,
};

use crate::layout::WorkbenchShell;
use crate::theme::{
    FontConfig, GpuiTheme, apply_theme_mode, current_theme_mode, init_theme_preference,
    load_persisted_theme_mode, theme_preference_path_for_db,
};
use crate::window::{
    LaunchConfig, TRAY_COMMAND_CHANNEL_CAPACITY, TrayCommand, TrayController, build_window_options,
};

/// CLI options controlling SQLite persistence (`--db-path`), deterministic M0 replay scenarios
/// (`--scenario`), live streaming, and automated real-process memory / 60 token/s telemetry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutomationConfig {
    pub scenario: ReplayScenario,
    pub scenario_explicit: bool,
    pub db_path: Option<PathBuf>,
    pub codex_path: Option<PathBuf>,
    pub pi_path: Option<PathBuf>,
    pub agy_path: Option<PathBuf>,
    pub replay_stream: bool,
    pub sample_memory_out: Option<PathBuf>,
    pub replay_bench_out: Option<PathBuf>,
    pub stress_m1_out: Option<PathBuf>,
    pub stress_generate: bool,
    pub stress_generate_only: bool,
    pub stress_threads: usize,
    pub stress_items_per_thread: usize,
    pub settle_ms: u64,
    pub settle_secs: u64,
    pub bench_tokens: usize,
    pub bench_tokens_per_sec: u32,
}

impl Default for AutomationConfig {
    fn default() -> Self {
        Self {
            scenario: ReplayScenario::DefaultWorkbench,
            scenario_explicit: false,
            db_path: None,
            codex_path: None,
            pi_path: None,
            agy_path: None,
            replay_stream: false,
            sample_memory_out: None,
            replay_bench_out: None,
            stress_m1_out: None,
            stress_generate: false,
            stress_generate_only: false,
            stress_threads: DEFAULT_STRESS_THREAD_COUNT,
            stress_items_per_thread: DEFAULT_STRESS_ITEMS_PER_THREAD,
            settle_ms: 1500,
            settle_secs: 120,
            bench_tokens: DEFAULT_BENCH_TOKEN_COUNT,
            bench_tokens_per_sec: DEFAULT_REPLAY_TOKENS_PER_SEC,
        }
    }
}

/// Resolves the default Windows local SQLite database path:
/// `%LOCALAPPDATA%\gpui-harness-workbench\workbench.db`.
pub fn default_sqlite_db_path() -> PathBuf {
    if let Some(local_app_data) = std::env::var_os("LOCALAPPDATA")
        && !local_app_data.is_empty()
    {
        return PathBuf::from(local_app_data)
            .join("gpui-harness-workbench")
            .join("workbench.db");
    }
    PathBuf::from("workbench.db")
}

impl AutomationConfig {
    pub fn from_args() -> Self {
        let args: Vec<String> = std::env::args().skip(1).collect();
        Self::parse_args(&args)
    }

    /// Returns the SQLite DB path when running in M1 persistence mode, or `None` when running in
    /// deterministic zero-process M0 replay mode (`--scenario`, `--replay-stream`, `--replay-bench-out`,
    /// or `--sample-memory-out` without an explicit `--db-path`).
    pub fn resolved_db_path(&self) -> Option<PathBuf> {
        if let Some(ref explicit) = self.db_path {
            return Some(explicit.clone());
        }
        if self.stress_m1_out.is_some() || self.stress_generate || self.stress_generate_only {
            return Some(default_sqlite_db_path());
        }
        if self.scenario_explicit
            || self.replay_stream
            || self.sample_memory_out.is_some()
            || self.replay_bench_out.is_some()
        {
            return None;
        }
        Some(default_sqlite_db_path())
    }

    pub fn parse_args(args: &[String]) -> Self {
        let mut cfg = Self::default();
        let mut i = 0;
        while i < args.len() {
            match args[i].as_str() {
                "--scenario" => {
                    cfg.scenario_explicit = true;
                    if let Some(val) = args.get(i + 1) {
                        if let Some(scenario) = ReplayScenario::from_cli_str(val) {
                            cfg.scenario = scenario;
                        }
                        i += 1;
                    }
                }
                "--db-path" => {
                    if let Some(val) = args.get(i + 1) {
                        if !val.trim().is_empty() {
                            cfg.db_path = Some(PathBuf::from(val));
                        }
                        i += 1;
                    }
                }
                "--codex-path" => {
                    if let Some(val) = args.get(i + 1) {
                        if !val.trim().is_empty() {
                            cfg.codex_path = Some(PathBuf::from(val));
                        }
                        i += 1;
                    }
                }
                "--pi-path" => {
                    if let Some(val) = args.get(i + 1) {
                        if !val.trim().is_empty() {
                            cfg.pi_path = Some(PathBuf::from(val));
                        }
                        i += 1;
                    }
                }
                "--agy-path" => {
                    if let Some(val) = args.get(i + 1) {
                        if !val.trim().is_empty() {
                            cfg.agy_path = Some(PathBuf::from(val));
                        }
                        i += 1;
                    }
                }
                "--replay-stream" => {
                    cfg.replay_stream = true;
                }
                "--sample-memory-out" => {
                    if let Some(val) = args.get(i + 1) {
                        if !val.trim().is_empty() {
                            cfg.sample_memory_out = Some(PathBuf::from(val));
                        }
                        i += 1;
                    }
                }
                "--replay-bench-out" => {
                    if let Some(val) = args.get(i + 1) {
                        if !val.trim().is_empty() {
                            cfg.replay_bench_out = Some(PathBuf::from(val));
                        }
                        i += 1;
                    }
                }
                "--stress-m1-out" => {
                    if let Some(val) = args.get(i + 1) {
                        if !val.trim().is_empty() {
                            cfg.stress_m1_out = Some(PathBuf::from(val));
                        }
                        i += 1;
                    }
                }
                "--stress-generate" => {
                    cfg.stress_generate = true;
                }
                "--stress-generate-only" => {
                    cfg.stress_generate_only = true;
                }
                "--stress-threads" => {
                    if let Some(val) = args.get(i + 1) {
                        if let Ok(n) = val.parse::<usize>() {
                            cfg.stress_threads = n.clamp(1, 500);
                        }
                        i += 1;
                    }
                }
                "--stress-items" => {
                    if let Some(val) = args.get(i + 1) {
                        if let Ok(n) = val.parse::<usize>() {
                            cfg.stress_items_per_thread = n.clamp(1, 20_000);
                        }
                        i += 1;
                    }
                }
                "--settle-ms" => {
                    if let Some(val) = args.get(i + 1) {
                        if let Ok(ms) = val.parse::<u64>() {
                            cfg.settle_ms = ms.clamp(100, 30_000);
                        }
                        i += 1;
                    }
                }
                "--settle-secs" => {
                    if let Some(val) = args.get(i + 1) {
                        if let Ok(secs) = val.parse::<u64>() {
                            cfg.settle_secs = secs.clamp(1, 600);
                        }
                        i += 1;
                    }
                }
                "--bench-tokens" => {
                    if let Some(val) = args.get(i + 1) {
                        if let Ok(n) = val.parse::<usize>() {
                            cfg.bench_tokens = n.clamp(10, 2000);
                        }
                        i += 1;
                    }
                }
                "--bench-tps" => {
                    if let Some(val) = args.get(i + 1) {
                        if let Ok(tps) = val.parse::<u32>() {
                            cfg.bench_tokens_per_sec = tps.clamp(1, 240);
                        }
                        i += 1;
                    }
                }
                _ => {}
            }
            i += 1;
        }
        cfg
    }
}

// Embed only the Lucide SVG icons actively used by the workbench shell (zero unused asset bloat).
icon_assets!(
    WorkbenchIcons,
    [
        Activity,
        ArrowDown,
        ArrowUp,
        Bot,
        Check,
        ChevronDown,
        ChevronRight,
        Circle,
        CircleAlert,
        CircleCheck,
        CircleDot,
        CircleX,
        Code,
        Copy,
        FileDiff,
        FileText,
        Folder,
        FolderOpen,
        FolderPlus,
        GitCompare,
        Globe,
        Hand,
        Inbox,
        Info,
        MemoryStick,
        MessageSquare,
        Moon,
        PanelLeftClose,
        PanelLeftOpen,
        PanelRightClose,
        PanelRightOpen,
        Pencil,
        Plus,
        RotateCcw,
        Search,
        ShieldAlert,
        ShieldCheck,
        ShieldX,
        Sparkles,
        Square,
        SquareCheck,
        Sun,
        Terminal,
        WindowClose,
        WindowMaximize,
        WindowMinimize,
        WindowRestore,
        X,
    ]
);

/// App-wide host state owning the shared `CoreHandle`, `WindowClosePolicy`, and native Windows
/// system tray controller so closing/reopening the main window in `BackgroundHost` mode preserves
/// all live sessions, durable watches, and Named Pipe control services (`M5-04` / `M5-05`).
pub struct AppHostState {
    launch_config: LaunchConfig,
    automation_config: AutomationConfig,
    core_handle: Option<Arc<CoreHandle>>,
    close_policy: WindowClosePolicy,
    tray: TrayController,
    main_window: Option<WindowHandle<Root>>,
    opening_window: bool,
    active_shell: Option<WeakEntity<WorkbenchShell>>,
    last_active_thread_id: Option<String>,
    explicit_exit_requested: bool,
    shutdown_completed: bool,
}

impl Global for AppHostState {}

/// Marks that the user explicitly changed `background_host_mode` at runtime so any initial
/// `--lifecycle-mode` CLI override no longer supersedes subsequent window reopens.
pub fn clear_cli_lifecycle_override(cx: &mut App) {
    if !cx.has_global::<AppHostState>() {
        return;
    }
    cx.global_mut::<AppHostState>()
        .launch_config
        .lifecycle_mode_explicit = false;
}

/// Synchronizes GPUI `QuitMode`, `WindowClosePolicy`, and native Windows system tray registration
/// with the authoritative `background_host_mode` flag (`M5-04` / `M5-05`).
pub fn sync_app_background_host_mode(cx: &mut App, enabled: bool) {
    if !cx.has_global::<AppHostState>() {
        return;
    }
    cx.set_quit_mode(if enabled {
        QuitMode::Explicit
    } else {
        QuitMode::LastWindowClosed
    });
    let host = cx.global_mut::<AppHostState>();
    host.close_policy.set_background_host_mode(enabled);
    let window_hidden = host.main_window.is_none();
    let _ = host.tray.sync(enabled, window_hidden);
}

/// Records the most recently viewed thread ID so reopening the main window from the system tray
/// restores the user's exact working context (`M5-05`).
pub fn remember_active_thread_id(cx: &mut App, thread_id: Option<String>) {
    if !cx.has_global::<AppHostState>() {
        return;
    }
    cx.global_mut::<AppHostState>().last_active_thread_id = thread_id;
}

/// Idempotently withdraws the Windows tray icon (`NIM_DELETE`) and synchronously shuts down
/// `CoreRuntime` (revoking credentials, stopping the Named Pipe server, and draining all managed
/// Job Object child process trees to zero).
fn shutdown_host_resources(cx: &mut App) {
    if !cx.has_global::<AppHostState>() {
        return;
    }
    let core_to_shutdown = {
        let host = cx.global_mut::<AppHostState>();
        host.tray.shutdown();
        if host.shutdown_completed {
            None
        } else {
            host.shutdown_completed = true;
            host.core_handle.take()
        }
    };
    if let Some(core) = core_to_shutdown {
        core.shutdown_sync();
    }
}

/// Executes an explicit full exit (from system tray 「彻底退出」 or in-window exit action),
/// unconditionally tearing down the tray icon, `CoreRuntime`, and all child processes (`M5-04`/`M5-05`).
pub fn request_explicit_app_exit(cx: &mut App) {
    if !cx.has_global::<AppHostState>() {
        cx.quit();
        return;
    }
    let (decision, open_window) = {
        let host = cx.global_mut::<AppHostState>();
        let decision = host.close_policy.decide(CloseRequest::ExplicitExit);
        host.explicit_exit_requested = true;
        (decision, host.main_window.take())
    };
    debug_assert_eq!(decision, CloseDecision::ShutdownAndExit);

    cx.set_quit_mode(QuitMode::LastWindowClosed);
    shutdown_host_resources(cx);

    if let Some(handle) = open_window {
        let _ = handle.update(cx, |_, window, _| {
            window.remove_window();
        });
    }
    cx.quit();
}

/// Evaluates `WindowClosePolicy` when the user closes the main window (`on_window_should_close`).
fn handle_main_window_should_close(cx: &mut App) -> bool {
    if !cx.has_global::<AppHostState>() {
        return true;
    }
    let (explicit_exit, decision) = {
        let host = cx.global::<AppHostState>();
        (
            host.explicit_exit_requested,
            host.close_policy.decide(CloseRequest::WindowClose),
        )
    };
    if explicit_exit {
        return true;
    }

    match decision {
        CloseDecision::ShutdownAndExit => {
            // Default DesktopCoupled mode: tear down immediately with zero orphan processes.
            cx.set_quit_mode(QuitMode::LastWindowClosed);
            shutdown_host_resources(cx);
            cx.quit();
            true
        }
        CloseDecision::HideToTray => {
            // BackgroundHost mode: close only the GUI window; CoreRuntime, Watch, Named Pipe &
            // tray icon stay alive until reopened or explicitly exited from tray.
            let tray_ready = {
                let host = cx.global_mut::<AppHostState>();
                host.tray.sync(true, true).is_ok()
            };
            if tray_ready {
                cx.set_quit_mode(QuitMode::Explicit);
                true
            } else {
                // Safety fallback: never hide into an unreachable headless state without a tray icon.
                cx.set_quit_mode(QuitMode::LastWindowClosed);
                shutdown_host_resources(cx);
                cx.quit();
                true
            }
        }
    }
}

/// Restores/focuses the existing main window or opens a fresh main window attached to the exact
/// same shared `Arc<CoreHandle>` (`M5-05`).
pub fn open_or_focus_main_window(cx: &mut App) {
    if !cx.has_global::<AppHostState>() {
        return;
    }

    let existing_window = cx.global::<AppHostState>().main_window;
    if let Some(handle) = existing_window {
        let activated = handle.update(cx, |_, window, cx| {
            window.activate_window();
            cx.activate(true);
        });
        if activated.is_ok() {
            let host = cx.global_mut::<AppHostState>();
            if host.close_policy.is_background_host_mode() {
                let _ = host.tray.sync(true, false);
            }
            return;
        }
        let host = cx.global_mut::<AppHostState>();
        host.main_window = None;
        host.active_shell = None;
    }

    let (mut launch_cfg, automation_cfg, shared_core, initial_thread_id, bg_enabled) = {
        let host = cx.global_mut::<AppHostState>();
        if host.opening_window {
            return;
        }
        host.opening_window = true;
        (
            host.launch_config.clone(),
            host.automation_config.clone(),
            host.core_handle.clone(),
            host.last_active_thread_id.clone(),
            host.close_policy.is_background_host_mode(),
        )
    };
    // Always sync recreated window's theme with the shared App global theme preference (`V4-04`).
    launch_cfg.theme = current_theme_mode(cx);

    let options = build_window_options(&launch_cfg, cx);
    cx.spawn(async move |cx| {
        let opened = cx
            .open_window(options, move |window, cx| {
                window.on_window_should_close(cx, |_window, cx| handle_main_window_should_close(cx));
                let shell = cx.new(|cx| {
                    WorkbenchShell::new(
                        &launch_cfg,
                        &automation_cfg,
                        shared_core,
                        initial_thread_id,
                        bg_enabled,
                        window,
                        cx,
                    )
                });
                if cx.has_global::<AppHostState>() {
                    cx.global_mut::<AppHostState>().active_shell = Some(shell.downgrade());
                }
                cx.new(|cx| Root::new(shell, window, cx))
            })
            .await;

        cx.update(|cx| {
            if !cx.has_global::<AppHostState>() {
                return;
            }
            let host = cx.global_mut::<AppHostState>();
            host.opening_window = false;
            if let Ok(window_handle) = opened {
                host.main_window = Some(window_handle);
                if host.close_policy.is_background_host_mode() {
                    let _ = host.tray.sync(true, false);
                }
                cx.activate(true);
            }
        });
    })
    .detach();
}

/// Handles the system tray 「关闭后台被控模式 / 开启后台被控模式」 menu item (`M5-05`).
fn toggle_background_host_mode_from_tray(cx: &mut App) {
    if !cx.has_global::<AppHostState>() {
        return;
    }
    clear_cli_lifecycle_override(cx);
    let (prev_mode, next_enabled, has_window, core, shell) = {
        let host = cx.global::<AppHostState>();
        let prev = host.close_policy.mode();
        (
            prev,
            !prev.is_background_host(),
            host.main_window.is_some(),
            host.core_handle.clone(),
            host.active_shell.clone(),
        )
    };

    if let Some(core) = core {
        let _ = core.try_send(UiCommand::SetBackgroundHostMode {
            enabled: next_enabled,
        });
        if !has_window {
            // No open shell to receive CoreEvent::BackgroundHostModeChanged; apply immediately and
            // reopen the main window when disabling so the process never becomes an unreachable zombie.
            sync_app_background_host_mode(cx, next_enabled);
            let next_mode = LifecycleMode::from_background_host_mode(next_enabled);
            if WindowClosePolicy::should_reopen_window_on_disable(prev_mode, next_mode, false) {
                open_or_focus_main_window(cx);
            }
        }
    } else if let Some(weak_shell) = shell
        && weak_shell
            .update(cx, |this, cx| {
                this.apply_background_host_mode_local(next_enabled, cx);
            })
            .is_ok()
    {
        // Demo mode with open window already synced store + AppHostState.
    } else {
        sync_app_background_host_mode(cx, next_enabled);
        let next_mode = LifecycleMode::from_background_host_mode(next_enabled);
        if WindowClosePolicy::should_reopen_window_on_disable(prev_mode, next_mode, has_window) {
            open_or_focus_main_window(cx);
        }
    }
}

fn main() {
    let mut config = LaunchConfig::from_env_and_args();
    let automation = AutomationConfig::from_args();
    let resolved_db_path = automation.resolved_db_path();
    let theme_pref_path = resolved_db_path.as_deref().map(theme_preference_path_for_db);
    let effective_theme = if config.theme_explicit {
        config.theme
    } else {
        load_persisted_theme_mode(theme_pref_path.as_deref()).unwrap_or(config.theme)
    };
    config.theme = effective_theme;

    // M4-05: In default DesktopCoupled mode, obey any explicit `--watch-parent-pid` or
    // `WORKBENCH_PARENT_PID` kernel-handle coupling so killing a supervising parent exits immediately.
    if config.lifecycle_mode == LifecycleMode::DesktopCoupled {
        if let Some(parent_pid) = config.watch_parent_pid {
            let _ = spawn_parent_exit_watchdog(ParentWatchTarget::Pid(parent_pid), 1);
        } else {
            let _ = arm_parent_exit_watchdog_from_env(1);
        }
    }

    if automation.stress_generate || automation.stress_generate_only {
        let db_path = automation
            .resolved_db_path()
            .expect("M1 stress generator requires a SQLite DB path");
        let report = generate_stress_sqlite_db(
            &db_path,
            automation.stress_threads,
            automation.stress_items_per_thread,
        )
        .expect("failed to generate M1 stress SQLite database");
        if automation.stress_generate_only {
            if let Some(ref out_path) = automation.stress_m1_out {
                if let Some(parent) = out_path.parent()
                    && !parent.as_os_str().is_empty()
                {
                    let _ = std::fs::create_dir_all(parent);
                }
                std::fs::write(out_path, report.to_json_pretty())
                    .expect("failed to write stress DB generation report");
            }
            return;
        }
    }

    let app = gpui_platform::application().with_assets(WorkbenchIcons);
    app.run(move |cx| {
        gpui_component::init(cx);
        let fonts = FontConfig::detect(cx);
        cx.set_global(GpuiTheme::new(effective_theme, fonts));
        init_theme_preference(effective_theme, theme_pref_path.clone(), cx);
        apply_theme_mode(effective_theme, cx);

        let core_handle = resolved_db_path.map(|db_path| {
            let runtime_cfg = CoreRuntimeConfig::default()
                .with_codex_auto(automation.codex_path.clone())
                .with_pi_auto(automation.pi_path.clone())
                .with_agy_auto(automation.agy_path.clone());
            Arc::new(CoreRuntime::spawn_file(db_path, runtime_cfg))
        });

        let (tray_tx, tray_rx) = flume::bounded::<TrayCommand>(TRAY_COMMAND_CHANNEL_CAPACITY);
        let close_policy = WindowClosePolicy::new(config.lifecycle_mode);
        let initial_bg = close_policy.is_background_host_mode();
        let mut tray = TrayController::new(tray_tx);
        if initial_bg {
            let _ = tray.sync(true, false);
        }

        cx.set_quit_mode(if initial_bg {
            QuitMode::Explicit
        } else {
            QuitMode::LastWindowClosed
        });

        cx.set_global(AppHostState {
            launch_config: config.clone(),
            automation_config: automation.clone(),
            core_handle,
            close_policy,
            tray,
            main_window: None,
            opening_window: false,
            active_shell: None,
            last_active_thread_id: None,
            explicit_exit_requested: false,
            shutdown_completed: false,
        });

        // Always withdraw tray icon and tear down CoreRuntime on any application quit path.
        cx.on_app_quit(|cx| {
            shutdown_host_resources(cx);
            async {}
        })
        .detach();

        // Track window closure cleanly so reopening from tray knows when to construct a new window.
        cx.on_window_closed(|cx, closed_id| {
            if !cx.has_global::<AppHostState>() {
                return;
            }
            let (update_tray, bg_mode) = {
                let host = cx.global_mut::<AppHostState>();
                if host.main_window.is_some_and(|w| w.window_id() == closed_id) {
                    host.main_window = None;
                    host.active_shell = None;
                    (
                        !host.explicit_exit_requested,
                        host.close_policy.is_background_host_mode(),
                    )
                } else {
                    (false, false)
                }
            };
            if update_tray && bg_mode {
                let host = cx.global_mut::<AppHostState>();
                let _ = host.tray.sync(true, true);
            }
        })
        .detach();

        // Event-driven async consumer for Win32 system tray commands (bounded channel, zero polling).
        cx.spawn(async move |cx| {
            while let Ok(cmd) = tray_rx.recv_async().await {
                cx.update(|cx| match cmd {
                    TrayCommand::OpenWorkbench => open_or_focus_main_window(cx),
                    TrayCommand::ToggleBackgroundHostMode => {
                        toggle_background_host_mode_from_tray(cx)
                    }
                    TrayCommand::QuitCompletely => request_explicit_app_exit(cx),
                });
            }
        })
        .detach();

        open_or_focus_main_window(cx);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn automation_cli_parser_handles_scenarios_memory_and_replay_bench_flags() {
        let args: Vec<String> = [
            "--scenario",
            "empty",
            "--sample-memory-out",
            "out/empty.json",
            "--settle-ms",
            "2000",
            "--bench-tokens",
            "240",
            "--bench-tps",
            "60",
            "--replay-stream",
        ]
        .into_iter()
        .map(String::from)
        .collect();

        let cfg = AutomationConfig::parse_args(&args);
        assert_eq!(cfg.scenario, ReplayScenario::EmptyState);
        assert_eq!(cfg.sample_memory_out, Some(PathBuf::from("out/empty.json")));
        assert_eq!(cfg.replay_bench_out, None);
        assert_eq!(cfg.settle_ms, 2000);
        assert_eq!(cfg.bench_tokens, 240);
        assert_eq!(cfg.bench_tokens_per_sec, 60);
        assert!(cfg.replay_stream);

        let bench_args: Vec<String> = [
            "--scenario",
            "pending-approval",
            "--replay-bench-out",
            "out/bench.json",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        let bench_cfg = AutomationConfig::parse_args(&bench_args);
        assert_eq!(bench_cfg.scenario, ReplayScenario::PendingApproval);
        assert_eq!(
            bench_cfg.replay_bench_out,
            Some(PathBuf::from("out/bench.json"))
        );
        assert_eq!(bench_cfg.resolved_db_path(), None);
    }

    #[test]
    fn cli_db_path_defaults_to_localappdata_and_preserves_scenario_replay_mode() {
        // Default launch (no --scenario, no --db-path) resolves to LOCALAPPDATA SQLite DB.
        let default_cfg = AutomationConfig::parse_args(&[]);
        let resolved = default_cfg
            .resolved_db_path()
            .expect("default mode uses SQLite persistence");
        assert!(resolved.ends_with(PathBuf::from("gpui-harness-workbench").join("workbench.db"))
            || resolved.ends_with("workbench.db"));

        // Explicit --db-path, --codex-path, --pi-path & --agy-path override defaults.
        let custom_args: Vec<String> = [
            "--db-path",
            r"D:\Temp\custom-workbench.db",
            "--codex-path",
            r"D:\Tools\codex.exe",
            "--pi-path",
            r"D:\Tools\pi.cmd",
            "--agy-path",
            r"D:\Tools\agy.EXE",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        let custom_cfg = AutomationConfig::parse_args(&custom_args);
        assert_eq!(
            custom_cfg.resolved_db_path(),
            Some(PathBuf::from(r"D:\Temp\custom-workbench.db"))
        );
        assert_eq!(
            custom_cfg.codex_path,
            Some(PathBuf::from(r"D:\Tools\codex.exe"))
        );
        assert_eq!(
            custom_cfg.pi_path,
            Some(PathBuf::from(r"D:\Tools\pi.cmd"))
        );
        assert_eq!(
            custom_cfg.agy_path,
            Some(PathBuf::from(r"D:\Tools\agy.EXE"))
        );

        // Explicit --scenario stays in zero-process M0 replay mode.
        let replay_args: Vec<String> = ["--scenario", "default"]
            .into_iter()
            .map(String::from)
            .collect();
        let replay_cfg = AutomationConfig::parse_args(&replay_args);
        assert!(replay_cfg.scenario_explicit);
        assert_eq!(replay_cfg.resolved_db_path(), None);
    }

    #[test]
    fn cli_parses_m1_stress_flags_and_resolves_db_path() {
        let args: Vec<String> = [
            "--db-path",
            r"D:\Temp\stress-50x2000.db",
            "--stress-generate",
            "--stress-threads",
            "50",
            "--stress-items",
            "2000",
            "--settle-secs",
            "15",
            "--stress-m1-out",
            ".workorders/011/m1-memory-bench.json",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        let cfg = AutomationConfig::parse_args(&args);
        assert!(cfg.stress_generate);
        assert!(!cfg.stress_generate_only);
        assert_eq!(cfg.stress_threads, 50);
        assert_eq!(cfg.stress_items_per_thread, 2000);
        assert_eq!(cfg.settle_secs, 15);
        assert_eq!(
            cfg.stress_m1_out,
            Some(PathBuf::from(".workorders/011/m1-memory-bench.json"))
        );
        assert_eq!(
            cfg.resolved_db_path(),
            Some(PathBuf::from(r"D:\Temp\stress-50x2000.db"))
        );
    }
}
