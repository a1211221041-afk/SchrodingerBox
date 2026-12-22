#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod cards;
mod composer;
mod layout;
mod right_panel;
mod settings;
mod sidebar;
mod theme;
mod thread;
#[allow(clippy::collapsible_if)]
mod window;

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use gpui::{App, AppContext as _, Global, QuitMode, WeakEntity, WeakFocusHandle, WindowHandle};
use gpui_component::Root;
use gpui_kit_assets::icon_assets;
use workbench_core::command::{CoreHandle, CoreRuntime, CoreRuntimeConfig, UiCommand};
use workbench_core::model::{HarnessKind, WorktreePolicy};
use workbench_core::process::{
    CloseDecision, CloseRequest, LifecycleMode, ParentWatchTarget, WindowClosePolicy,
    arm_parent_exit_watchdog_from_env, spawn_parent_exit_watchdog,
};
use workbench_core::replay::{
    DEFAULT_BENCH_TOKEN_COUNT, DEFAULT_REPLAY_TOKENS_PER_SEC, DEFAULT_STRESS_ITEMS_PER_THREAD,
    DEFAULT_STRESS_THREAD_COUNT, ReplayScenario, generate_stress_sqlite_db,
};
use workbench_core::theme::ThemeMode;

use crate::layout::WorkbenchShell;
use crate::settings::{
    DualWindowCloseTarget, SettingsEvent, SettingsOpenAction, SettingsSection, SettingsSnapshot,
    SettingsWindow, load_project_default_harnesses, persist_project_default_harnesses,
    plan_dual_window_close, plan_settings_open, workspace_harness_prefs_path_for_db,
};
use crate::theme::{
    FontConfig, GpuiTheme, apply_theme_mode, apply_theme_mode_ephemeral, current_theme_mode,
    init_theme_preference, load_persisted_theme_mode, set_theme_mode, theme_preference_path_for_db,
};
use crate::window::{
    LaunchConfig, TRAY_COMMAND_CHANNEL_CAPACITY, TrayCommand, TrayController,
    build_settings_window_options, build_window_options,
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

/// Keep the database and its sibling preferences in the platform's per-user data directory.
pub fn default_sqlite_db_path() -> PathBuf {
    #[cfg(windows)]
    let root = std::env::var_os("LOCALAPPDATA")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    #[cfg(all(unix, not(target_os = "macos")))]
    let root = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::home_dir().map(|p| p.join(".local/share")));
    #[cfg(not(target_os = "macos"))]
    let data_dir = root.map(|p| p.join("gpui-harness-workbench"));
    #[cfg(target_os = "macos")]
    let data_dir = std::env::home_dir().as_deref().map(macos_data_dir);
    data_dir.unwrap_or_default().join("workbench.db")
}

#[cfg(any(target_os = "macos", test))]
fn macos_data_dir(home: &std::path::Path) -> PathBuf {
    let native = home.join("Library/Application Support/gpui-harness-workbench");
    let legacy = home.join(".local/share/gpui-harness-workbench");
    if !native.exists() && legacy.is_dir() {
        legacy
    } else {
        native
    }
}

fn shortcut_label(text: &str) -> String {
    if cfg!(target_os = "macos") {
        text.replace("Ctrl+", "⌘+")
    } else {
        text.to_owned()
    }
}

fn is_fullscreen_shortcut(key: &str, mods: &gpui::Modifiers) -> bool {
    if mods.alt || mods.shift {
        return false;
    }
    if cfg!(target_os = "macos") {
        mods.control && mods.platform && key.eq_ignore_ascii_case("f")
    } else {
        !mods.control && !mods.platform && key.eq_ignore_ascii_case("f11")
    }
}

fn local_host_label() -> String {
    std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| {
            if cfg!(windows) {
                "Windows-Host".into()
            } else if cfg!(target_os = "macos") {
                "Mac-Host".into()
            } else {
                "Linux-Host".into()
            }
        })
}

/// Shift-click opens a terminal in the workspace on Unix. Never interpolate paths into a shell.
fn open_workspace(path: &str, terminal: bool) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        let _ = terminal;
        std::process::Command::new("explorer.exe")
            .arg(path)
            .spawn()?;
    }
    #[cfg(target_os = "macos")]
    WorkbenchShell::launch_workspace(path, terminal).map_err(std::io::Error::other)?;
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let mut child = if terminal {
            std::process::Command::new("x-terminal-emulator")
                .current_dir(path)
                .spawn()?
        } else {
            std::process::Command::new("xdg-open")
                .arg(std::path::absolute(path)?)
                .spawn()?
        };
        std::thread::spawn(move || {
            let _ = child.wait();
        });
    }
    Ok(())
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
        ArrowRight,
        ArrowUp,
        ArrowUpRight,
        Ban,
        Bot,
        Check,
        CheckCheck,
        ChevronDown,
        ChevronRight,
        ChevronUp,
        Circle,
        CircleAlert,
        CircleCheck,
        CircleDashed,
        CircleDot,
        CircleSlash,
        CircleX,
        Clock,
        Code,
        Copy,
        Cpu,
        Ellipsis,
        EyeOff,
        FileDiff,
        FileText,
        FoldVertical,
        Folder,
        FolderOpen,
        FolderPlus,
        Gauge,
        GitBranch,
        GitCompare,
        GitMerge,
        Globe,
        Hand,
        Inbox,
        Info,
        Layers,
        Link,
        List,
        Maximize2,
        MemoryStick,
        MessageSquare,
        Moon,
        Palette,
        PanelLeft,
        PanelLeftClose,
        PanelLeftOpen,
        PanelRightClose,
        PanelRightOpen,
        PanelTop,
        Pencil,
        Pin,
        PinOff,
        Plug,
        Plus,
        RotateCcw,
        Search,
        Server,
        Settings,
        ShieldAlert,
        ShieldCheck,
        ShieldX,
        SlidersHorizontal,
        Sparkles,
        Square,
        SquareCheck,
        Sun,
        Table,
        Terminal,
        TextSearch,
        TimerOff,
        Undo2,
        UnfoldVertical,
        Unlink,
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
    settings_window: Option<WindowHandle<Root>>,
    opening_settings: bool,
    settings_view: Option<WeakEntity<SettingsWindow>>,
    saved_main_focus: Option<WeakFocusHandle>,
    last_settings_section: SettingsSection,
    last_active_thread_id: Option<String>,
    pending_new_thread_workspace_id: Option<String>,
    project_harness_pref_path: Option<PathBuf>,
    project_default_harnesses: BTreeMap<String, HarnessKind>,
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
    // Without a native tray there is no way to restore a hidden window.
    let enabled = enabled && cfg!(windows);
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

/// Flushes any pending 250ms debounced composer draft from the main window shell to `CoreRuntime`.
fn flush_main_window_pending_draft(cx: &mut App) {
    if !cx.has_global::<AppHostState>() {
        return;
    }
    let active_shell = cx.global::<AppHostState>().active_shell.clone();
    if let Some(weak_shell) = active_shell
        && let Some(shell) = weak_shell.upgrade()
    {
        shell.update(cx, |this, _| {
            let _ = this.flush_pending_draft_sync();
        });
    }
}

/// Closes any open secondary Settings window safely via `cx.defer`, leaving zero orphans.
fn close_open_settings_window_deferred(cx: &mut App) {
    if !cx.has_global::<AppHostState>() {
        return;
    }
    let settings_handle = {
        let host = cx.global_mut::<AppHostState>();
        host.opening_settings = false;
        host.settings_view = None;
        host.settings_window.take()
    };
    if let Some(handle) = settings_handle {
        cx.defer(move |cx| {
            let _ = handle.update(cx, |_, window, _| {
                window.remove_window();
            });
        });
    }
}

/// Records the last viewed section inside the secondary Settings window (`V4-22`).
pub fn remember_last_settings_section(section: SettingsSection, cx: &mut App) {
    if !cx.has_global::<AppHostState>() {
        return;
    }
    cx.global_mut::<AppHostState>().last_settings_section = section;
}

/// Forwards a targeted lightweight [`SettingsEvent`] to the secondary Settings window if open
/// (`V4-24`, P0 Red Line 7: never forwards `StreamTextDelta` or transcript stream items).
pub fn push_settings_event(mut event: SettingsEvent, cx: &mut App) {
    if !cx.has_global::<AppHostState>() {
        return;
    }
    let (settings_handle, settings_view, project_harnesses) = {
        let host = cx.global::<AppHostState>();
        (
            host.settings_window,
            host.settings_view.clone(),
            host.project_default_harnesses.clone(),
        )
    };
    if let SettingsEvent::SnapshotReplaced(ref mut snap) = event {
        snap.project_default_harnesses = project_harnesses;
    }
    if let (Some(handle), Some(weak_view)) = (settings_handle, settings_view) {
        cx.defer(move |cx| {
            let _ = handle.update(cx, |_, window, cx| {
                let _ = weak_view.update(cx, |view, cx| {
                    view.apply_settings_event(event, window, cx);
                });
            });
        });
    }
}

/// Returns a snapshot of persisted per-workspace default Harness overrides.
pub fn current_project_default_harnesses(cx: &App) -> BTreeMap<String, HarnessKind> {
    if !cx.has_global::<AppHostState>() {
        return BTreeMap::new();
    }
    cx.global::<AppHostState>().project_default_harnesses.clone()
}

/// Looks up the remembered default Harness for `project_id` (`None` = follow global).
pub fn project_default_harness_for(project_id: &str, cx: &App) -> Option<HarnessKind> {
    if project_id.trim().is_empty() || !cx.has_global::<AppHostState>() {
        return None;
    }
    cx.global::<AppHostState>()
        .project_default_harnesses
        .get(project_id)
        .copied()
}

/// Updates and persists a workspace's default Harness preference from the Settings window (`V4-25`).
pub fn set_project_default_harness_from_settings(
    project_id: String,
    harness: Option<HarnessKind>,
    cx: &mut App,
) {
    if project_id.trim().is_empty() || !cx.has_global::<AppHostState>() {
        return;
    }
    let (pref_path, updated_map) = {
        let host = cx.global_mut::<AppHostState>();
        match harness {
            Some(kind) => {
                host.project_default_harnesses.insert(project_id, kind);
            }
            None => {
                host.project_default_harnesses.remove(&project_id);
            }
        }
        (
            host.project_harness_pref_path.clone(),
            host.project_default_harnesses.clone(),
        )
    };
    if let Some(path) = pref_path {
        let _ = persist_project_default_harnesses(&path, &updated_map);
    }
}

/// Requests the main window (`WorkbenchShell`) to start a new thread in `workspace_id` and
/// activate itself, scheduled via `cx.defer` to avoid `double_lease_panic` (`V4-25`).
pub fn create_new_thread_in_main_window(workspace_id: String, cx: &mut App) {
    if !cx.has_global::<AppHostState>() {
        return;
    }
    cx.defer(move |cx| {
        if !cx.has_global::<AppHostState>() {
            return;
        }
        let (main_handle, active_shell) = {
            let host = cx.global::<AppHostState>();
            (host.main_window, host.active_shell.clone())
        };
        if let (Some(handle), Some(weak_shell)) = (main_handle, active_shell) {
            let ok = handle.update(cx, |_, window, cx| {
                let _ = weak_shell.update(cx, |shell, cx| {
                    shell.start_new_thread(Some(workspace_id.clone()), window, cx);
                });
                window.activate_window();
                cx.activate(true);
            });
            if ok.is_ok() {
                return;
            }
        }
        {
            let host = cx.global_mut::<AppHostState>();
            host.last_active_thread_id = None;
            host.pending_new_thread_workspace_id = Some(workspace_id);
        }
        open_or_focus_main_window(cx);
    });
}

/// Synchronizes a workspace Worktree policy edit into the replay-mode main shell without switching threads.
pub fn sync_workspace_worktree_policy_local(
    project_id: String,
    policy: WorktreePolicy,
    cx: &mut App,
) {
    if !cx.has_global::<AppHostState>() {
        return;
    }
    let Some(weak_shell) = cx.global::<AppHostState>().active_shell.clone() else {
        return;
    };
    cx.defer(move |cx| {
        let _ = weak_shell.update(cx, |shell, cx| {
            shell.set_project_worktree_policy(project_id, policy, cx);
        });
    });
}

/// Synchronizes a shared workspace whitelist toggle into the replay-mode main shell.
pub fn sync_shared_workspace_local(
    project_id: String,
    shared_workspace_id: Option<String>,
    enabled: bool,
    cx: &mut App,
) {
    if !cx.has_global::<AppHostState>() {
        return;
    }
    let Some(weak_shell) = cx.global::<AppHostState>().active_shell.clone() else {
        return;
    };
    cx.defer(move |cx| {
        let _ = weak_shell.update(cx, |shell, cx| {
            shell.set_shared_workspace_enabled(project_id, shared_workspace_id, enabled, cx);
        });
    });
}

/// Applies a shared theme change from Settings, persists it, and synchronizes all windows.
pub fn set_theme_and_sync_windows(mode: ThemeMode, cx: &mut App) {
    set_theme_mode(mode, cx);
    if !cx.has_global::<AppHostState>() {
        return;
    }
    let active_shell = cx.global::<AppHostState>().active_shell.clone();
    if let Some(weak_shell) = active_shell {
        cx.defer(move |cx| {
            let _ = weak_shell.update(cx, |shell, cx| {
                shell.sync_theme_mode_from_global(mode, cx);
            });
        });
    }
}

/// Toggles `background_host_mode` from the secondary Settings window (`V4-22`/`V4-23`).
pub fn set_background_host_mode_from_settings(enabled: bool, cx: &mut App) {
    if !cx.has_global::<AppHostState>() {
        return;
    }
    clear_cli_lifecycle_override(cx);
    let (core, active_shell) = {
        let host = cx.global::<AppHostState>();
        (host.core_handle.clone(), host.active_shell.clone())
    };
    if let Some(core) = core {
        let _ = core.try_send(UiCommand::SetBackgroundHostMode { enabled });
        return;
    }
    if let Some(weak_shell) = active_shell {
        cx.defer(move |cx| {
            let _ = weak_shell.update(cx, |shell, cx| {
                shell.apply_background_host_mode_local(enabled, cx);
            });
            push_settings_event(SettingsEvent::BackgroundHostModeChanged { enabled }, cx);
        });
    } else {
        sync_app_background_host_mode(cx, enabled);
        push_settings_event(SettingsEvent::BackgroundHostModeChanged { enabled }, cx);
    }
}

/// Dispatches a `UiCommand` on behalf of the secondary Settings window using the single shared
/// `CoreHandle` (`AppHostState`). Returns `false` when running in zero-process demo/replay mode.
pub fn dispatch_settings_command(cmd: UiCommand, cx: &mut App) -> bool {
    if !cx.has_global::<AppHostState>() {
        return false;
    }
    let Some(core) = cx.global::<AppHostState>().core_handle.clone() else {
        return false;
    };
    core.try_send(cmd).is_ok()
}

/// Notifies the main window (`WorkbenchShell`) in its own window context to cleanly exit any active
/// remote view and evict host caches when the Settings window unpairs `peer_id` (`V4-24`).
pub fn notify_main_window_peer_unpaired(peer_id: String, cx: &mut App) {
    if !cx.has_global::<AppHostState>() {
        return;
    }
    let (main_handle, active_shell) = {
        let host = cx.global::<AppHostState>();
        (host.main_window, host.active_shell.clone())
    };
    if let (Some(handle), Some(weak_shell)) = (main_handle, active_shell) {
        cx.defer(move |cx| {
            let _ = handle.update(cx, |_, window, cx| {
                let _ = weak_shell.update(cx, |shell, cx| {
                    shell.on_peer_unpaired_cleanup(&peer_id, window, cx);
                });
            });
        });
    }
}

/// Opens, focuses, or switches the singleton non-modal Settings window (`V4-22`, P0 Red Line 5).
///
/// Coalesces rapid repeated invocations (`opening_settings`) so 20 consecutive triggers produce
/// at most 1 secondary window positioned at the last requested [`SettingsSection`].
pub fn open_or_focus_settings(section: Option<SettingsSection>, cx: &mut App) {
    if !cx.has_global::<AppHostState>() {
        return;
    }

    let (action, existing_handle, existing_view) = {
        let host = cx.global_mut::<AppHostState>();
        let action = plan_settings_open(
            host.settings_window.is_some(),
            &mut host.opening_settings,
            &mut host.last_settings_section,
            section,
        );
        (action, host.settings_window, host.settings_view.clone())
    };

    let target_section = match action {
        SettingsOpenAction::CoalescedInFlight(_) => return,
        SettingsOpenAction::FocusAndSwitch(target) => {
            if let Some(handle) = existing_handle {
                let focus_ok = handle.update(cx, |_, window, cx| {
                    if let Some(ref weak_view) = existing_view {
                        let _ = weak_view.update(cx, |view, cx| {
                            view.select_section(target, window, cx);
                        });
                    }
                    window.activate_window();
                    cx.activate(true);
                });
                if focus_ok.is_ok() {
                    return;
                }
            }
            let host = cx.global_mut::<AppHostState>();
            host.settings_window = None;
            host.settings_view = None;
            if host.opening_settings {
                return;
            }
            host.opening_settings = true;
            target
        }
        SettingsOpenAction::SpawnWindow(target) => target,
    };

    // Never synchronously call `active_shell.read(cx)` here: callers inside a `WorkbenchShell`
    // listener already hold a lease on `WorkbenchShell` and would trigger `double_lease_panic`.
    // Start with the lightweight global theme snapshot, then hydrate full store state after `await`.
    let initial_snapshot = SettingsSnapshot::from_theme(current_theme_mode(cx));

    let options = build_settings_window_options(target_section.label(), cx);
    cx.spawn(async move |cx| {
        cx.update(|cx| {
            if !cx.has_global::<AppHostState>() {
                return;
            }
            let main_window = cx.global::<AppHostState>().main_window;
            let captured = main_window.and_then(|handle| {
                handle
                    .update(cx, |_, window, cx| window.focused(cx).map(|h| h.downgrade()))
                    .ok()
                    .flatten()
            });
            cx.global_mut::<AppHostState>().saved_main_focus = captured;
        });
        let opened = cx
            .open_window(options, move |window, cx| {
                let view = cx.new(|cx| {
                    SettingsWindow::new(target_section, initial_snapshot, window, cx)
                });
                if cx.has_global::<AppHostState>() {
                    cx.global_mut::<AppHostState>().settings_view = Some(view.downgrade());
                }
                cx.new(|cx| Root::new(view, window, cx))
            })
            .await;

        cx.update(|cx| {
            if !cx.has_global::<AppHostState>() {
                return;
            }
            let (final_section, main_alive, active_shell, weak_view, project_harnesses) = {
                let host = cx.global_mut::<AppHostState>();
                host.opening_settings = false;
                let alive = host.main_window.is_some() && !host.explicit_exit_requested;
                (
                    host.last_settings_section,
                    alive,
                    host.active_shell.clone(),
                    host.settings_view.clone(),
                    host.project_default_harnesses.clone(),
                )
            };
            let latest_snapshot = active_shell
                .and_then(|weak| weak.upgrade())
                .map(|shell| {
                    let mut snap = shell.read(cx).build_settings_snapshot(cx);
                    snap.project_default_harnesses = project_harnesses;
                    snap
                });

            if let Ok(window_handle) = opened {
                if !main_alive {
                    cx.global_mut::<AppHostState>().settings_view = None;
                    cx.defer(move |cx| {
                        let _ = window_handle.update(cx, |_, window, _| {
                            window.remove_window();
                        });
                    });
                    return;
                }
                cx.global_mut::<AppHostState>().settings_window = Some(window_handle);
                let _ = window_handle.update(cx, |_, window, cx| {
                    if let Some(ref weak_view) = weak_view {
                        let _ = weak_view.update(cx, |view, cx| {
                            if let Some(snap) = latest_snapshot {
                                view.replace_snapshot(snap, window, cx);
                            }
                            view.select_section(final_section, window, cx);
                        });
                    }
                    window.activate_window();
                    cx.activate(true);
                });
            } else {
                cx.global_mut::<AppHostState>().settings_view = None;
            }
        });
    })
    .detach();
}

/// Convenience entry point opening or focusing the Settings window directly at `section`.
pub fn open_settings_section(section: SettingsSection, cx: &mut App) {
    open_or_focus_settings(Some(section), cx);
}

/// Requests an explicit full exit (from system tray 「彻底退出」 or in-window exit action).
///
/// Defers cross-window draft flushing and window teardown via `cx.defer` so invoking this from
/// inside an active entity listener (`WorkbenchShell::request_explicit_quit`) never triggers
/// `double_lease_panic("update", "WorkbenchShell")`.
pub fn request_explicit_app_exit(cx: &mut App) {
    if !cx.has_global::<AppHostState>() {
        cx.quit();
        return;
    }
    {
        let host = cx.global_mut::<AppHostState>();
        if host.explicit_exit_requested {
            return;
        }
        host.explicit_exit_requested = true;
    }
    cx.defer(execute_explicit_app_exit);
}

fn execute_explicit_app_exit(cx: &mut App) {
    if !cx.has_global::<AppHostState>() {
        cx.quit();
        return;
    }
    flush_main_window_pending_draft(cx);
    let (decision, open_window, open_settings) = {
        let host = cx.global_mut::<AppHostState>();
        let decision = host.close_policy.decide(CloseRequest::ExplicitExit);
        host.explicit_exit_requested = true;
        host.opening_settings = false;
        host.active_shell = None;
        host.settings_view = None;
        (
            decision,
            host.main_window.take(),
            host.settings_window.take(),
        )
    };
    debug_assert_eq!(decision, CloseDecision::ShutdownAndExit);

    cx.set_quit_mode(QuitMode::LastWindowClosed);
    shutdown_host_resources(cx);

    if let Some(settings_handle) = open_settings {
        let _ = settings_handle.update(cx, |_, window, _| {
            window.remove_window();
        });
    }
    if let Some(handle) = open_window {
        let _ = handle.update(cx, |_, window, _| {
            window.remove_window();
        });
    }
    cx.quit();
}

fn restore_main_window_focus(
    main_window: Option<WindowHandle<Root>>,
    active_shell: Option<WeakEntity<WorkbenchShell>>,
    saved_focus: Option<WeakFocusHandle>,
    cx: &mut App,
) {
    let Some(handle) = main_window else {
        return;
    };
    let fallback_focus = active_shell
        .and_then(|weak| weak.upgrade())
        .map(|shell| shell.read(cx).preferred_restore_focus_handle(cx));
    let target_focus = saved_focus
        .and_then(|weak| weak.upgrade())
        .or(fallback_focus);
    let _ = handle.update(cx, |_, window, cx| {
        window.activate_window();
        cx.activate(true);
        if let Some(ref focus) = target_focus {
            window.focus(focus, cx);
        }
    });
}

/// Evaluates `WindowClosePolicy` when the user closes the main window (`on_window_should_close`).
fn handle_main_window_should_close(cx: &mut App) -> bool {
    if !cx.has_global::<AppHostState>() {
        return true;
    }
    flush_main_window_pending_draft(cx);

    let (explicit_exit, decision) = {
        let host = cx.global::<AppHostState>();
        (
            host.explicit_exit_requested,
            host.close_policy.decide(CloseRequest::WindowClose),
        )
    };
    if explicit_exit {
        close_open_settings_window_deferred(cx);
        return true;
    }

    match decision {
        CloseDecision::ShutdownAndExit => {
            // Default DesktopCoupled mode: close settings window & tear down immediately with zero orphan processes.
            close_open_settings_window_deferred(cx);
            cx.set_quit_mode(QuitMode::LastWindowClosed);
            shutdown_host_resources(cx);
            cx.quit();
            true
        }
        CloseDecision::HideToTray => {
            // BackgroundHost mode: close only the GUI windows; CoreRuntime, Watch, Named Pipe &
            // tray icon stay alive until reopened or explicitly exited from tray.
            let tray_ready = {
                let host = cx.global_mut::<AppHostState>();
                host.tray.sync(true, true).is_ok()
            };
            if tray_ready {
                cx.set_quit_mode(QuitMode::Explicit);
                close_open_settings_window_deferred(cx);
                true
            } else {
                // Safety fallback: never hide into an unreachable headless state without a tray icon.
                close_open_settings_window_deferred(cx);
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
            let (pending_ws, active_shell, bg_enabled) = {
                let host = cx.global_mut::<AppHostState>();
                host.opening_window = false;
                (
                    host.pending_new_thread_workspace_id.take(),
                    host.active_shell.clone(),
                    host.close_policy.is_background_host_mode(),
                )
            };
            if let Ok(window_handle) = opened {
                {
                    let host = cx.global_mut::<AppHostState>();
                    host.main_window = Some(window_handle);
                    if bg_enabled {
                        let _ = host.tray.sync(true, false);
                    }
                }
                if let (Some(ws_id), Some(weak_shell)) = (pending_ws, active_shell) {
                    let _ = window_handle.update(cx, |_, window, cx| {
                        let _ = weak_shell.update(cx, |shell, cx| {
                            shell.start_new_thread(Some(ws_id), window, cx);
                        });
                        window.activate_window();
                    });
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
    // `SB_PARENT_PID` / `WORKBENCH_PARENT_PID` kernel-handle coupling so killing a supervising parent exits immediately.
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
        cx.observe_keystrokes(|event, window, _cx| {
            if is_fullscreen_shortcut(&event.keystroke.key, &event.keystroke.modifiers) {
                window.toggle_fullscreen();
            }
        })
        .detach();
        let fonts = FontConfig::detect(cx);
        cx.set_global(GpuiTheme::new(effective_theme, fonts));
        init_theme_preference(effective_theme, theme_pref_path.clone(), cx);
        if config.theme_explicit {
            apply_theme_mode_ephemeral(effective_theme, cx);
        } else {
            apply_theme_mode(effective_theme, cx);
        }

        let project_harness_pref_path = resolved_db_path
            .as_deref()
            .map(workspace_harness_prefs_path_for_db);
        let project_default_harnesses =
            load_project_default_harnesses(project_harness_pref_path.as_deref());

        settings::updater::init_app_updater(cx);
        let preferences = crate::theme::current_ui_preferences(cx);
        if preferences.auto_check_updates {
            cx.spawn(async move |cx| {
                cx.background_executor()
                    .timer(std::time::Duration::from_secs(5))
                    .await;
                cx.update(|cx| {
                    if cx.global::<GpuiTheme>().auto_check_updates {
                        settings::updater::trigger_update_check(true, cx);
                    }
                });
            })
            .detach();
        }

        let watchdog_config = preferences.watchdog_config();
        let initial_bili_config = preferences.bili_config;
        let core_handle = resolved_db_path.map(|db_path| {
            let runtime_cfg = CoreRuntimeConfig::default()
                .with_codex_auto(automation.codex_path.clone())
                .with_pi_auto(automation.pi_path.clone())
                .with_agy_auto(automation.agy_path.clone())
                .with_bili_config(initial_bili_config)
                .with_watchdog_config(watchdog_config.clone());
            let core = Arc::new(CoreRuntime::spawn_file(db_path, runtime_cfg));
            let _ = core.try_send(UiCommand::SetWatchdogConfig {
                config: watchdog_config,
            });
            core
        });

        let (tray_tx, tray_rx) = flume::bounded::<TrayCommand>(TRAY_COMMAND_CHANNEL_CAPACITY);
        let close_policy = WindowClosePolicy::new(if cfg!(windows) {
            config.lifecycle_mode
        } else {
            LifecycleMode::DesktopCoupled
        });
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
            settings_window: None,
            opening_settings: false,
            settings_view: None,
            saved_main_focus: None,
            last_settings_section: SettingsSection::default(),
            last_active_thread_id: None,
            pending_new_thread_workspace_id: None,
            project_harness_pref_path,
            project_default_harnesses,
            explicit_exit_requested: false,
            shutdown_completed: false,
        });

        // Always withdraw tray icon and tear down CoreRuntime on any application quit path.
        cx.on_app_quit(|cx| {
            shutdown_host_resources(cx);
            async {}
        })
        .detach();

        // Track dual-window closure strictly by WindowId (`V4-23`, P0 Red Line 6).
        cx.on_window_closed(|cx, closed_id| {
            if !cx.has_global::<AppHostState>() {
                return;
            }
            let (plan, main_matches, settings_matches) = {
                let host = cx.global::<AppHostState>();
                let is_main = host.main_window.is_some_and(|w| w.window_id() == closed_id);
                let is_settings = host.settings_window.is_some_and(|w| w.window_id() == closed_id);
                let main_slot = host.main_window.map(|_| 1u64);
                let settings_slot = host.settings_window.map(|_| 2u64);
                let closed_slot = if is_settings {
                    2u64
                } else if is_main {
                    1u64
                } else {
                    0u64
                };
                (
                    plan_dual_window_close(
                        main_slot,
                        settings_slot,
                        closed_slot,
                        host.close_policy.is_background_host_mode(),
                        host.explicit_exit_requested,
                    ),
                    is_main,
                    is_settings,
                )
            };

            match plan.target {
                DualWindowCloseTarget::SettingsWindow if settings_matches => {
                    let (main_handle, active_shell, saved_focus, explicit_exit) = {
                        let host = cx.global_mut::<AppHostState>();
                        host.settings_window = None;
                        host.settings_view = None;
                        host.opening_settings = false;
                        (
                            host.main_window,
                            host.active_shell.clone(),
                            host.saved_main_focus.take(),
                            host.explicit_exit_requested,
                        )
                    };
                    if !explicit_exit && main_handle.is_some() {
                        cx.defer(move |cx| {
                            restore_main_window_focus(main_handle, active_shell, saved_focus, cx);
                        });
                    }
                }
                DualWindowCloseTarget::MainWindow if main_matches => {
                    if plan.flush_main_draft {
                        flush_main_window_pending_draft(cx);
                    }
                    let settings_to_close = {
                        let host = cx.global_mut::<AppHostState>();
                        host.main_window = None;
                        host.active_shell = None;
                        host.opening_settings = false;
                        host.settings_view = None;
                        host.settings_window.take()
                    };
                    if plan.update_tray_hidden {
                        let host = cx.global_mut::<AppHostState>();
                        let _ = host.tray.sync(true, true);
                    }
                    if plan.close_settings_window
                        && let Some(settings_handle) = settings_to_close
                    {
                        cx.defer(move |cx| {
                            let _ = settings_handle.update(cx, |_, window, _| {
                                window.remove_window();
                            });
                        });
                    }
                    if plan.quit_app {
                        cx.set_quit_mode(QuitMode::LastWindowClosed);
                        shutdown_host_resources(cx);
                        cx.quit();
                    }
                }
                DualWindowCloseTarget::SettingsWindow
                | DualWindowCloseTarget::MainWindow
                | DualWindowCloseTarget::Unknown => {}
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
    fn wo_072_macos_data_dir_preserves_legacy_install_until_native_dir_exists() {
        let home = std::env::temp_dir().join(format!(
            "wo072-home-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let native = home.join("Library/Application Support/gpui-harness-workbench");
        let legacy = home.join(".local/share/gpui-harness-workbench");
        assert_eq!(macos_data_dir(&home), native);
        std::fs::create_dir_all(&legacy).unwrap();
        std::fs::create_dir_all(native.parent().unwrap()).unwrap();
        assert_eq!(macos_data_dir(&home), legacy);
        std::fs::create_dir(&native).unwrap();
        assert_eq!(macos_data_dir(&home), native);
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn wo_072_fullscreen_shortcut_requires_exact_platform_modifiers() {
        let plain = gpui::Modifiers::default();
        let ctrl_cmd = gpui::Modifiers {
            control: true,
            platform: true,
            ..Default::default()
        };
        assert_eq!(
            is_fullscreen_shortcut("F11", &plain),
            !cfg!(target_os = "macos")
        );
        assert_eq!(
            is_fullscreen_shortcut("f", &ctrl_cmd),
            cfg!(target_os = "macos")
        );
        assert!(!is_fullscreen_shortcut("f", &plain));
        assert!(!is_fullscreen_shortcut("f11", &ctrl_cmd));
        assert!(!is_fullscreen_shortcut(
            "f",
            &gpui::Modifiers {
                shift: true,
                ..ctrl_cmd
            }
        ));
    }

    #[test]
    fn wo_072_shortcut_labels_follow_platform() {
        let expected = if cfg!(target_os = "macos") {
            "⌘+Shift+M"
        } else {
            "Ctrl+Shift+M"
        };
        assert_eq!(shortcut_label("Ctrl+Shift+M"), expected);
        assert_eq!(shortcut_label("Esc"), "Esc");
    }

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
    fn cli_db_path_defaults_to_user_data_and_preserves_scenario_replay_mode() {
        // Default launch (no --scenario, no --db-path) resolves to the per-user SQLite DB.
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
