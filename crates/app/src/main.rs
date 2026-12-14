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

use gpui::AppContext as _;
use gpui_component::Root;
use gpui_kit_assets::icon_assets;

use crate::layout::WorkbenchShell;
use crate::theme::{FontConfig, GpuiTheme, apply_theme_mode};
use crate::window::{LaunchConfig, build_window_options};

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

    let app = gpui_platform::application().with_assets(WorkbenchIcons);
    app.run(move |cx| {
        gpui_component::init(cx);
        let fonts = FontConfig::detect(cx);
        cx.set_global(GpuiTheme::new(config.theme, fonts));
        apply_theme_mode(config.theme, cx);

        let options = build_window_options(&config, cx);
        let launch_cfg = config.clone();
        cx.spawn(async move |cx| {
            cx.open_window(options, move |window, cx| {
                let shell = cx.new(|cx| WorkbenchShell::new(&launch_cfg, window, cx));
                cx.new(|cx| Root::new(shell, window, cx))
            })
            .await
            .expect("failed to open Harness Workbench window");
        })
        .detach();

        cx.activate(true);
    });
}
