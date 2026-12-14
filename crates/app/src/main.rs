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

use gpui::AppContext as _;
use gpui_component::Root;
use gpui_kit_assets::icon_assets;
use workbench_core::process::{
    LifecycleMode, ParentWatchTarget, arm_parent_exit_watchdog_from_env, spawn_parent_exit_watchdog,
};
use workbench_core::replay::{
    DEFAULT_BENCH_TOKEN_COUNT, DEFAULT_REPLAY_TOKENS_PER_SEC, DEFAULT_STRESS_ITEMS_PER_THREAD,
    DEFAULT_STRESS_THREAD_COUNT, ReplayScenario, generate_stress_sqlite_db,
};

use crate::layout::WorkbenchShell;
use crate::theme::{FontConfig, GpuiTheme, apply_theme_mode};
use crate::window::{LaunchConfig, build_window_options};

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

fn main() {
    let config = LaunchConfig::from_env_and_args();
    let automation = AutomationConfig::from_args();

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
        cx.set_global(GpuiTheme::new(config.theme, fonts));
        apply_theme_mode(config.theme, cx);

        let options = build_window_options(&config, cx);
        let launch_cfg = config.clone();
        let automation_cfg = automation.clone();
        cx.spawn(async move |cx| {
            cx.open_window(options, move |window, cx| {
                let shell =
                    cx.new(|cx| WorkbenchShell::new(&launch_cfg, &automation_cfg, window, cx));
                cx.new(|cx| Root::new(shell, window, cx))
            })
            .await
            .expect("failed to open Harness Workbench window");
        })
        .detach();

        cx.activate(true);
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
