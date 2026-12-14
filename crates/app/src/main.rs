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
use workbench_core::replay::{
    DEFAULT_BENCH_TOKEN_COUNT, DEFAULT_REPLAY_TOKENS_PER_SEC, ReplayScenario,
};

use crate::layout::WorkbenchShell;
use crate::theme::{FontConfig, GpuiTheme, apply_theme_mode};
use crate::window::{LaunchConfig, build_window_options};

/// CLI options controlling deterministic M0 replay scenarios, live streaming, and automated
/// real-process memory / 60 token/s telemetry collection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutomationConfig {
    pub scenario: ReplayScenario,
    pub replay_stream: bool,
    pub sample_memory_out: Option<PathBuf>,
    pub replay_bench_out: Option<PathBuf>,
    pub settle_ms: u64,
    pub bench_tokens: usize,
    pub bench_tokens_per_sec: u32,
}

impl Default for AutomationConfig {
    fn default() -> Self {
        Self {
            scenario: ReplayScenario::DefaultWorkbench,
            replay_stream: false,
            sample_memory_out: None,
            replay_bench_out: None,
            settle_ms: 1500,
            bench_tokens: DEFAULT_BENCH_TOKEN_COUNT,
            bench_tokens_per_sec: DEFAULT_REPLAY_TOKENS_PER_SEC,
        }
    }
}

impl AutomationConfig {
    pub fn from_args() -> Self {
        let args: Vec<String> = std::env::args().skip(1).collect();
        Self::parse_args(&args)
    }

    pub fn parse_args(args: &[String]) -> Self {
        let mut cfg = Self::default();
        let mut i = 0;
        while i < args.len() {
            match args[i].as_str() {
                "--scenario" => {
                    if let Some(val) = args.get(i + 1) {
                        if let Some(scenario) = ReplayScenario::from_cli_str(val) {
                            cfg.scenario = scenario;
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
                "--settle-ms" => {
                    if let Some(val) = args.get(i + 1) {
                        if let Ok(ms) = val.parse::<u64>() {
                            cfg.settle_ms = ms.clamp(100, 30_000);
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
    }
}
