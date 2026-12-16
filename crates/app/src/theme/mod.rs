//! GPUI visual tokens derived from `workbench_core::theme` (`shadcn/ui` Zinc Dark & Light).

use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};

use gpui::{
    App, BoxShadow, Font, FontFallbacks, FontFeatures, FontStyle, FontWeight, Global,
    HighlightStyle, Hsla, Pixels, SharedString, StyleRefinement, Styled as _, point, px, rems, rgb,
};
use gpui_component::highlighter::HighlightTheme;
use gpui_component::text::{TextViewMotion, TextViewStyle};
use workbench_core::theme::{
    ArchitecturalRadii, ColorPalette, MONO_FONT_STACK, SignalPriority, ThemeMode, ToolCategory,
    TypographyScale, UI_FONT_STACK,
};

pub const THEME_PREFERENCE_FILE: &str = "theme-preference.txt";

/// DirectWrite OpenType `tnum` (tabular lining figures) feature set preventing horizontal jitter
/// on live counters, elapsed timers, context percentages, memory metrics, and diff stats (`V4-05`).
pub fn tabular_nums_features() -> FontFeatures {
    static TNUM: LazyLock<Arc<Vec<(String, u32)>>> =
        LazyLock::new(|| Arc::new(vec![("tnum".into(), 1)]));
    FontFeatures(TNUM.clone())
}

/// Resolved `(dot/accent, accessible_ink, soft_bg, border)` colors for one [`SignalPriority`].
#[derive(Debug, Clone, Copy)]
pub struct SignalColors {
    pub dot: Hsla,
    pub ink: Hsla,
    pub bg: Hsla,
    pub border: Hsla,
}

/// Resolved font family names and fallback stacks queried from DirectWrite at startup.
#[derive(Debug, Clone)]
pub struct FontConfig {
    pub ui_font: Font,
    pub mono_font: Font,
}

impl FontConfig {
    /// Picks the first installed font from each preferred stack and attaches the rest as fallbacks.
    pub fn detect(cx: &App) -> Self {
        let installed = cx.text_system().all_font_names();
        let (ui_family, ui_fallbacks) = resolve_stack(UI_FONT_STACK, &installed, "Segoe UI");
        let (mono_family, mono_fallbacks) = resolve_stack(MONO_FONT_STACK, &installed, "Consolas");
        Self {
            ui_font: Font {
                family: ui_family,
                features: FontFeatures::default(),
                fallbacks: Some(ui_fallbacks),
                weight: FontWeight::NORMAL,
                style: FontStyle::Normal,
            },
            mono_font: Font {
                family: mono_family,
                features: FontFeatures::default(),
                fallbacks: Some(mono_fallbacks),
                weight: FontWeight::NORMAL,
                style: FontStyle::Normal,
            },
        }
    }
}

fn resolve_stack(
    preferred: &[&str],
    installed: &[String],
    default_family: &str,
) -> (SharedString, FontFallbacks) {
    let mut matched: Vec<String> = preferred
        .iter()
        .filter(|name| installed.iter().any(|avail| avail.eq_ignore_ascii_case(name)))
        .map(|name| (*name).to_string())
        .collect();

    if matched.is_empty() {
        matched.push(default_family.to_string());
    }

    let primary = SharedString::from(matched[0].clone());
    let fallbacks = FontFallbacks::from_fonts(matched[1..].to_vec());
    (primary, fallbacks)
}

/// Ready-to-use GPUI color, shadow, radius, and typography tokens for the active theme mode.
#[derive(Debug, Clone)]
pub struct GpuiTheme {
    pub mode: ThemeMode,
    pub palette: ColorPalette,

    pub bg: Hsla,
    pub panel: Hsla,
    pub raised: Hsla,
    pub floating: Hsla,
    pub inset: Hsla,
    pub hover: Hsla,
    pub active: Hsla,
    pub line: Hsla,
    pub line_strong: Hsla,

    pub text: Hsla,
    pub text_muted: Hsla,
    pub text_faint: Hsla,
    pub text_ghost: Hsla,

    pub ink: Hsla,
    pub ink_fg: Hsla,

    /// Low-contrast neutral accent surface (inline code / hover rows — never electric cyan).
    pub accent: Hsla,
    pub accent_fg: Hsla,

    pub brand: Hsla,
    #[allow(dead_code)]
    pub brand_fg: Hsla,
    pub accent_soft: Hsla,
    pub accent_ink: Hsla,

    pub good: Hsla,
    pub good_ink: Hsla,
    pub caution: Hsla,
    #[allow(dead_code)]
    pub caution_ink: Hsla,
    pub bad: Hsla,
    #[allow(dead_code)]
    pub bad_ink: Hsla,

    pub signal_running: Hsla,
    pub signal_running_ink: Hsla,
    pub signal_pending: Hsla,
    pub signal_pending_ink: Hsla,
    pub signal_error: Hsla,
    pub signal_error_ink: Hsla,
    pub signal_success: Hsla,
    pub signal_success_ink: Hsla,
    pub signal_idle: Hsla,
    pub signal_idle_ink: Hsla,

    /// Architectural precision radii (`12 / 10 / 6 / 4 DIP`, `V4-05`).
    pub r_shell: Pixels,
    pub r_dock: Pixels,
    pub r_control: Pixels,
    pub r_chip: Pixels,

    #[allow(dead_code)]
    pub r_xs: Pixels,
    #[allow(dead_code)]
    pub r_sm: Pixels,
    pub r_md: Pixels,
    pub r_lg: Pixels,
    #[allow(dead_code)]
    pub r_xl: Pixels,
    #[allow(dead_code)]
    pub r_2xl: Pixels,

    #[allow(dead_code)]
    pub sh_xs: Vec<BoxShadow>,
    #[allow(dead_code)]
    pub sh_sm: Vec<BoxShadow>,
    #[allow(dead_code)]
    pub sh_md: Vec<BoxShadow>,
    /// Restrained drop shadow (+ Dark mode top 1px `white 7%` inner bevel) for floating popovers/menus.
    pub sh_floating: Vec<BoxShadow>,
    /// Restrained drop shadow (+ Dark mode top 1px `white 7%` inner bevel) for composer dock & modals.
    pub sh_dock: Vec<BoxShadow>,

    pub typo: TypographyScale,
    pub fonts: FontConfig,
}

impl Global for GpuiTheme {}

impl GpuiTheme {
    pub fn new(mode: ThemeMode, fonts: FontConfig) -> Self {
        let p = ColorPalette::for_mode(mode);
        let r = ArchitecturalRadii::DEFAULT;
        let floating = Hsla::from(rgb(p.floating_surface(mode)));
        let black = Hsla::from(rgb(0x000000));
        let white = Hsla::from(rgb(0xffffff));

        // Hierarchy noise reduction (`V4-05`): primary sheets & cards use 1px hairline borders
        // (`sh_xs` / `sh_sm` cleared); only floating layers/popovers/composer keep restrained shadows
        // plus a crisp top 1px `white 7%` inner highlight bevel in Dark mode.
        let sh_floating = match mode {
            ThemeMode::Light => vec![BoxShadow {
                color: black.opacity(0.08),
                offset: point(px(0.), px(4.)),
                blur_radius: px(12.),
                spread_radius: px(-2.),
                inset: false,
            }],
            ThemeMode::Dark => vec![
                BoxShadow {
                    color: black.opacity(0.36),
                    offset: point(px(0.), px(6.)),
                    blur_radius: px(14.),
                    spread_radius: px(-2.),
                    inset: false,
                },
                BoxShadow {
                    color: white.opacity(0.07),
                    offset: point(px(0.), px(2.)),
                    blur_radius: px(0.),
                    spread_radius: px(0.),
                    inset: true,
                },
            ],
        };
        let sh_dock = sh_floating.clone();
        let sh_md = sh_floating.clone();
        let sh_xs = Vec::new();
        let sh_sm = Vec::new();

        Self {
            mode,
            palette: p,
            bg: Hsla::from(rgb(p.bg)),
            panel: Hsla::from(rgb(p.panel)),
            raised: Hsla::from(rgb(p.raised)),
            floating,
            inset: Hsla::from(rgb(p.inset)),
            hover: Hsla::from(rgb(p.hover)),
            active: Hsla::from(rgb(p.active)),
            line: Hsla::from(rgb(p.line)),
            line_strong: Hsla::from(rgb(p.line_strong)),
            text: Hsla::from(rgb(p.text)),
            text_muted: Hsla::from(rgb(p.text_muted)),
            text_faint: Hsla::from(rgb(p.text_faint)),
            text_ghost: Hsla::from(rgb(p.text_ghost)),
            ink: Hsla::from(rgb(p.ink)),
            ink_fg: Hsla::from(rgb(p.ink_fg)),
            accent: Hsla::from(rgb(p.accent)),
            accent_fg: Hsla::from(rgb(p.accent_fg)),
            brand: Hsla::from(rgb(p.brand)),
            brand_fg: Hsla::from(rgb(p.brand_fg)),
            accent_soft: Hsla::from(rgb(p.accent_soft)),
            accent_ink: Hsla::from(rgb(p.accent_ink)),
            good: Hsla::from(rgb(p.good)),
            good_ink: Hsla::from(rgb(p.good_ink)),
            caution: Hsla::from(rgb(p.caution)),
            caution_ink: Hsla::from(rgb(p.caution_ink)),
            bad: Hsla::from(rgb(p.bad)),
            bad_ink: Hsla::from(rgb(p.bad_ink)),
            signal_running: Hsla::from(rgb(p.signal_running)),
            signal_running_ink: Hsla::from(rgb(p.signal_running_ink)),
            signal_pending: Hsla::from(rgb(p.signal_pending)),
            signal_pending_ink: Hsla::from(rgb(p.signal_pending_ink)),
            signal_error: Hsla::from(rgb(p.signal_error)),
            signal_error_ink: Hsla::from(rgb(p.signal_error_ink)),
            signal_success: Hsla::from(rgb(p.signal_success)),
            signal_success_ink: Hsla::from(rgb(p.signal_success_ink)),
            signal_idle: Hsla::from(rgb(p.signal_idle)),
            signal_idle_ink: Hsla::from(rgb(p.signal_idle_ink)),
            r_shell: px(r.shell),
            r_dock: px(r.dock),
            r_control: px(r.control),
            r_chip: px(r.chip),
            r_xs: px(r.chip),
            r_sm: px(r.control),
            r_md: px(r.control),
            r_lg: px(r.shell),
            r_xl: px(r.shell),
            r_2xl: px(r.shell),
            sh_xs,
            sh_sm,
            sh_md,
            sh_floating,
            sh_dock,
            typo: TypographyScale::DEFAULT,
            fonts,
        }
    }

    /// DirectWrite `tnum` OpenType feature set for numeric stability (`V4-05`).
    pub fn tabular_nums(&self) -> FontFeatures {
        tabular_nums_features()
    }

    /// Maps a 5-level [`SignalPriority`] to consistent `(dot, ink, bg, border)` tokens (`V4-06`).
    pub fn signal(&self, priority: SignalPriority) -> SignalColors {
        let (soft_alpha, border_alpha) = match self.mode {
            ThemeMode::Light => (0.12, 0.42),
            ThemeMode::Dark => (0.16, 0.48),
        };
        match priority {
            SignalPriority::Error => SignalColors {
                dot: self.signal_error,
                ink: self.signal_error_ink,
                bg: self.signal_error.opacity(soft_alpha),
                border: self.signal_error.opacity(border_alpha),
            },
            SignalPriority::Pending => SignalColors {
                dot: self.signal_pending,
                ink: self.signal_pending_ink,
                bg: self.signal_pending.opacity(soft_alpha),
                border: self.signal_pending.opacity(border_alpha),
            },
            SignalPriority::Running => SignalColors {
                dot: self.signal_running,
                ink: self.signal_running_ink,
                bg: self.signal_running.opacity(soft_alpha),
                border: self.signal_running.opacity(border_alpha),
            },
            SignalPriority::Success => SignalColors {
                dot: self.signal_success,
                ink: self.signal_success_ink,
                bg: self.signal_success.opacity(soft_alpha),
                border: self.signal_success.opacity(border_alpha),
            },
            SignalPriority::Idle => SignalColors {
                dot: self.signal_idle,
                ink: self.text_muted,
                bg: self.inset,
                border: self.line,
            },
        }
    }

    pub fn category_color(&self, category: ToolCategory) -> Hsla {
        Hsla::from(rgb(self.palette.category_color(category)))
    }

    pub fn category_tile_bg(&self, category: ToolCategory) -> Hsla {
        let alpha = match self.mode {
            ThemeMode::Light => 0.12,
            ThemeMode::Dark => 0.16,
        };
        self.category_color(category).opacity(alpha)
    }

    /// Semantic `(background, border, foreground)` capsule colors for `agy` ACP execution modes (`V3-09`).
    /// Keeps routine modes neutral grayscale (`V4-06`), reserving amber warning only for `auto`.
    pub fn agy_mode_badge_colors(&self, mode_id: &str, open: bool) -> (Hsla, Hsla, Hsla) {
        let normalized = mode_id.trim().to_ascii_lowercase();
        let (soft_alpha, border_alpha) = match self.mode {
            ThemeMode::Light => (0.14, 0.45),
            ThemeMode::Dark => (0.18, 0.50),
        };
        match normalized.as_str() {
            "auto" => (
                self.signal_pending
                    .opacity(if open { soft_alpha + 0.06 } else { soft_alpha }),
                self.signal_pending
                    .opacity(if open { 0.72 } else { border_alpha }),
                self.signal_pending_ink,
            ),
            _ => {
                if open {
                    (self.active, self.line_strong, self.text)
                } else {
                    (self.inset, self.line, self.text_muted)
                }
            }
        }
    }

    pub fn close_hover_bg(&self) -> Hsla {
        self.bad.opacity(0.14)
    }

    /// Persistent soft highlight tint for unsent draft annotations (`V3-11`).
    pub fn annotation_draft_highlight(&self) -> Hsla {
        match self.mode {
            ThemeMode::Light => self.caution.opacity(0.24),
            ThemeMode::Dark => self.caution.opacity(0.28),
        }
    }

    /// Persistent subtle highlight tint for already-submitted annotations in the active thread.
    pub fn annotation_submitted_highlight(&self) -> Hsla {
        match self.mode {
            ThemeMode::Light => self.brand.opacity(0.15),
            ThemeMode::Dark => self.brand.opacity(0.22),
        }
    }

    /// Emphasized highlight tint when jumping to an annotation via an inline `[#N]` anchor.
    pub fn annotation_focused_highlight(&self) -> Hsla {
        match self.mode {
            ThemeMode::Light => self.brand.opacity(0.32),
            ThemeMode::Dark => self.brand.opacity(0.40),
        }
    }

    /// High-visibility highlight tint for full-text search matches in sidebar snippets and transcript (`V3-16`).
    pub fn search_match_highlight(&self) -> Hsla {
        match self.mode {
            ThemeMode::Light => self.caution.opacity(0.34),
            ThemeMode::Dark => self.caution.opacity(0.42),
        }
    }

    /// Accent border color emphasizing a transcript message jumped to from full-text search (`V3-16`).
    pub fn search_match_border(&self) -> Hsla {
        match self.mode {
            ThemeMode::Light => self.caution.opacity(0.70),
            ThemeMode::Dark => self.caution.opacity(0.75),
        }
    }

    /// Returns the zero-motion policy for `TextView` (word-by-word stream fade explicitly disabled).
    #[allow(dead_code)]
    pub fn text_view_motion(&self) -> TextViewMotion {
        TextViewMotion::default()
    }

    /// Builds a consistent Zinc-themed [`TextViewStyle`] for transcript Markdown messages.
    pub fn markdown_text_view_style(&self) -> TextViewStyle {
        let mut code_block = StyleRefinement::default()
            .bg(self.inset)
            .border_1()
            .border_color(self.line)
            .p(px(12.))
            .text_size(px(self.typo.code_size));
        code_block.corner_radii.top_left = Some(self.r_lg.into());
        code_block.corner_radii.top_right = Some(self.r_lg.into());
        code_block.corner_radii.bottom_left = Some(self.r_lg.into());
        code_block.corner_radii.bottom_right = Some(self.r_lg.into());

        let mut table = StyleRefinement::default();
        table.overflow.x = Some(gpui::Overflow::Scroll);

        let mut style = TextViewStyle::default()
            .paragraph_gap(rems(0.65))
            .code_block(code_block)
            .table(table)
            .inline_code(HighlightStyle {
                color: Some(self.accent_fg),
                background_color: Some(self.accent),
                ..Default::default()
            });
        style.highlight_theme = match self.mode {
            ThemeMode::Dark => HighlightTheme::default_dark(),
            ThemeMode::Light => HighlightTheme::default_light(),
        };
        style.is_dark = self.mode == ThemeMode::Dark;
        style
    }

    /// Builds a compact Zinc-themed [`TextViewStyle`] for read-only right-panel code previews
    /// highlighted by `gpui-component`'s lightweight `syntect` backend (`V3-17`).
    pub fn code_preview_text_view_style(&self) -> TextViewStyle {
        let mut code_block = StyleRefinement::default()
            .bg(self.inset)
            .p(px(10.))
            .text_size(px(12.0));
        code_block.corner_radii.top_left = Some(self.r_md.into());
        code_block.corner_radii.top_right = Some(self.r_md.into());
        code_block.corner_radii.bottom_left = Some(self.r_md.into());
        code_block.corner_radii.bottom_right = Some(self.r_md.into());

        let mut style = TextViewStyle::default()
            .paragraph_gap(rems(0.25))
            .code_block(code_block)
            .inline_code(HighlightStyle {
                color: Some(self.accent_fg),
                background_color: Some(self.accent),
                ..Default::default()
            });
        style.highlight_theme = match self.mode {
            ThemeMode::Dark => HighlightTheme::default_dark(),
            ThemeMode::Light => HighlightTheme::default_light(),
        };
        style.is_dark = self.mode == ThemeMode::Dark;
        style
    }
}

/// Shared global theme preference state (`App` global) so the main window, secondary windows,
/// and system-tray window reconstruction always read and persist one authoritative [`ThemeMode`].
#[derive(Debug, Clone)]
pub struct ThemePreferenceState {
    pub mode: ThemeMode,
    pub persistence_path: Option<PathBuf>,
    last_persisted: Option<ThemeMode>,
}

impl Global for ThemePreferenceState {}

/// Resolves the theme preference file path adjacent to the active SQLite database path.
pub fn theme_preference_path_for_db(db_path: &Path) -> PathBuf {
    match db_path.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir.join(THEME_PREFERENCE_FILE),
        _ => PathBuf::from(THEME_PREFERENCE_FILE),
    }
}

/// Reads the persisted [`ThemeMode`] from disk, returning `None` when missing or unreadable.
pub fn load_persisted_theme_mode(path: Option<&Path>) -> Option<ThemeMode> {
    let path = path?;
    let raw = std::fs::read_to_string(path).ok()?;
    ThemeMode::from_cli_str(&raw)
}

/// Persists `mode` synchronously to `path` via write-and-rename (creating parent dirs if needed).
pub fn persist_theme_mode_to_path(path: &Path, mode: ThemeMode) -> std::io::Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    let payload = match mode {
        ThemeMode::Dark => "dark\n",
        ThemeMode::Light => "light\n",
    };
    let tmp_path = path.with_extension("tmp");
    if std::fs::write(&tmp_path, payload).is_ok()
        && std::fs::rename(&tmp_path, path).is_ok()
    {
        return Ok(());
    }
    let _ = std::fs::remove_file(&tmp_path);
    std::fs::write(path, payload)
}

/// Initializes the global [`ThemePreferenceState`] at startup without rewriting an unchanged file.
pub fn init_theme_preference(
    initial_mode: ThemeMode,
    persistence_path: Option<PathBuf>,
    cx: &mut App,
) {
    let loaded = load_persisted_theme_mode(persistence_path.as_deref());
    cx.set_global(ThemePreferenceState {
        mode: initial_mode,
        persistence_path,
        last_persisted: loaded.or(Some(initial_mode)),
    });
}

/// Returns the authoritative global [`ThemeMode`] shared across all open and reopened windows.
pub fn current_theme_mode(cx: &App) -> ThemeMode {
    cx.try_global::<ThemePreferenceState>()
        .map(|s| s.mode)
        .or_else(|| cx.try_global::<GpuiTheme>().map(|t| t.mode))
        .unwrap_or(ThemeMode::Dark)
}

/// Updates the shared theme preference, persists it synchronously, and refreshes all windows.
pub fn set_theme_mode(mode: ThemeMode, cx: &mut App) {
    apply_theme_mode(mode, cx);
}

/// Toggles the shared theme preference, persists it synchronously, and returns the new mode.
pub fn toggle_theme_mode(cx: &mut App) -> ThemeMode {
    let next = current_theme_mode(cx).toggle();
    set_theme_mode(next, cx);
    next
}

pub(crate) fn apply_theme_preference_update(
    state: &mut ThemePreferenceState,
    mode: ThemeMode,
    persist: bool,
) {
    state.mode = mode;
    if persist
        && state.last_persisted != Some(mode)
        && let Some(path) = state.persistence_path.clone()
        && persist_theme_mode_to_path(&path, mode).is_ok()
    {
        state.last_persisted = Some(mode);
    }
}

fn sync_shared_theme_preference(mode: ThemeMode, persist: bool, cx: &mut App) {
    if !cx.has_global::<ThemePreferenceState>() {
        cx.set_global(ThemePreferenceState {
            mode,
            persistence_path: None,
            last_persisted: None,
        });
        return;
    }
    let state = cx.global_mut::<ThemePreferenceState>();
    apply_theme_preference_update(state, mode, persist);
}

/// Applies `mode` in-memory without overwriting the persisted disk preference (used when `--theme`
/// is passed explicitly on the CLI so a one-off launch override never clobbers user preference).
pub fn apply_theme_mode_ephemeral(mode: ThemeMode, cx: &mut App) {
    apply_theme_mode_inner(mode, false, cx);
}

/// Synchronizes `GpuiTheme`, `ThemePreferenceState`, `gpui_component::Theme` (`colors` + `tokens`),
/// `gpui_base::Theme` (`Input/Textarea`, scrollbar, popover, resize handles), and v3 `TextView` defaults.
pub fn apply_theme_mode(mode: ThemeMode, cx: &mut App) {
    apply_theme_mode_inner(mode, true, cx);
}

fn apply_theme_mode_inner(mode: ThemeMode, persist: bool, cx: &mut App) {
    sync_shared_theme_preference(mode, persist, cx);

    let fonts = cx
        .try_global::<GpuiTheme>()
        .map(|t| t.fonts.clone())
        .unwrap_or_else(|| FontConfig::detect(cx));
    let gpui_theme = GpuiTheme::new(mode, fonts);
    let selection = match mode {
        ThemeMode::Light => gpui_theme.brand.opacity(0.22),
        ThemeMode::Dark => gpui_theme.brand.opacity(0.32),
    };
    let overlay = Hsla::from(rgb(0x000000)).opacity(match mode {
        ThemeMode::Light => 0.12,
        ThemeMode::Dark => 0.45,
    });
    let highlight_theme = match mode {
        ThemeMode::Dark => HighlightTheme::default_dark(),
        ThemeMode::Light => HighlightTheme::default_light(),
    };
    let synced_theme = gpui_theme.clone();
    cx.set_global(gpui_theme);

    let component_mode = match mode {
        ThemeMode::Dark => gpui_component::ThemeMode::Dark,
        ThemeMode::Light => gpui_component::ThemeMode::Light,
    };
    // Strictly order `Theme::change` -> `Theme::update` so `tokens`, `gpui_base::Theme`,
    // `TextViewDefaults`, and all open windows stay synchronized without drift.
    gpui_component::Theme::change(component_mode, None, cx);
    gpui_component::Theme::update(cx, |comp| {
        comp.colors.background = synced_theme.bg;
        comp.colors.foreground = synced_theme.text;
        comp.colors.popover = synced_theme.floating;
        comp.colors.popover_foreground = synced_theme.text;
        comp.colors.overlay = overlay;
        comp.colors.border = synced_theme.line;
        comp.colors.input = synced_theme.line;
        comp.colors.muted = synced_theme.inset;
        comp.colors.muted_foreground = synced_theme.text_faint;
        comp.colors.accent = synced_theme.accent;
        comp.colors.accent_foreground = synced_theme.accent_fg;

        comp.colors.primary = synced_theme.ink;
        comp.colors.primary_foreground = synced_theme.ink_fg;
        comp.colors.primary_hover = synced_theme.ink.opacity(0.90);
        comp.colors.primary_active = synced_theme.ink.opacity(0.82);

        comp.colors.secondary = synced_theme.hover;
        comp.colors.secondary_foreground = synced_theme.text;
        comp.colors.secondary_hover = synced_theme.active;
        comp.colors.secondary_active = synced_theme.active;

        comp.colors.link = synced_theme.accent_ink;
        comp.colors.link_hover = synced_theme.brand;
        comp.colors.link_active = synced_theme.accent_ink;
        comp.colors.caret = synced_theme.brand;
        comp.colors.ring = synced_theme.brand;
        comp.colors.selection = selection;
        comp.colors.drag_border = synced_theme.brand;
        comp.colors.drop_target = synced_theme.brand.opacity(0.18);

        comp.colors.list = synced_theme.panel;
        comp.colors.list_hover = synced_theme.hover;
        comp.colors.list_active = synced_theme.active;
        comp.colors.list_active_border = synced_theme.line_strong;
        comp.colors.list_even = synced_theme.raised;
        comp.colors.list_head = synced_theme.inset;
        comp.colors.list_highlight_foreground = synced_theme.accent_ink;

        comp.colors.table = synced_theme.panel;
        comp.colors.table_head = synced_theme.inset;
        comp.colors.table_head_foreground = synced_theme.text_muted;
        comp.colors.table_hover = synced_theme.hover;
        comp.colors.table_even = synced_theme.raised;
        comp.colors.table_active = synced_theme.active;
        comp.colors.table_active_border = synced_theme.line_strong;
        comp.colors.table_row_border = synced_theme.line;

        comp.colors.tab = gpui::Hsla::transparent_black();
        comp.colors.tab_active = synced_theme.panel;
        comp.colors.tab_active_foreground = synced_theme.text;
        comp.colors.tab_bar = synced_theme.inset;
        comp.colors.tab_bar_segmented = synced_theme.inset;
        comp.colors.tab_foreground = synced_theme.text_muted;

        comp.colors.title_bar = synced_theme.bg;
        comp.colors.title_bar_border = synced_theme.line;
        comp.colors.status_bar = synced_theme.bg;
        comp.colors.status_bar_border = synced_theme.line;
        comp.colors.window_border = synced_theme.line;

        comp.colors.scrollbar = gpui::Hsla::transparent_black();
        comp.colors.scrollbar_thumb = synced_theme.text_ghost.opacity(0.55);
        comp.colors.scrollbar_thumb_hover = synced_theme.text_faint.opacity(0.75);

        comp.colors.danger = synced_theme.bad;
        comp.colors.danger_foreground =
            Hsla::from(rgb(synced_theme.palette.on_signal_fg(synced_theme.palette.bad)));
        comp.colors.success = synced_theme.good;
        comp.colors.success_foreground =
            Hsla::from(rgb(synced_theme.palette.on_signal_fg(synced_theme.palette.good)));
        comp.colors.warning = synced_theme.caution;
        comp.colors.warning_foreground = Hsla::from(rgb(synced_theme
            .palette
            .on_signal_fg(synced_theme.palette.caution)));
        comp.colors.info = synced_theme.signal_running;
        comp.colors.info_foreground = Hsla::from(rgb(synced_theme
            .palette
            .on_signal_fg(synced_theme.palette.signal_running)));

        comp.font_family = synced_theme.fonts.ui_font.family.clone();
        comp.mono_font_family = synced_theme.fonts.mono_font.family.clone();
        comp.mono_font_size = px(synced_theme.typo.code_size);
        comp.radius = synced_theme.r_control;
        comp.radius_lg = synced_theme.r_shell;
        comp.highlight_theme = highlight_theme;
    });
    cx.refresh_windows();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_stack_picks_first_available_and_falls_back_cleanly() {
        let installed = vec![
            "Segoe UI".to_string(),
            "Microsoft YaHei UI".to_string(),
            "Consolas".to_string(),
        ];
        let (primary, _) = resolve_stack(UI_FONT_STACK, &installed, "Segoe UI");
        assert_eq!(primary.as_ref(), "Segoe UI");

        let (mono, _) = resolve_stack(MONO_FONT_STACK, &installed, "Consolas");
        assert_eq!(mono.as_ref(), "Consolas");

        let (fallback_only, _) = resolve_stack(UI_FONT_STACK, &[], "Segoe UI");
        assert_eq!(fallback_only.as_ref(), "Segoe UI");
    }

    #[test]
    fn gpui_theme_exposes_zinc_tokens_neutral_inline_code_and_zero_stream_fade() {
        use std::time::Duration;

        let fonts = FontConfig {
            ui_font: Font {
                family: SharedString::from("Segoe UI"),
                features: FontFeatures::default(),
                fallbacks: Some(FontFallbacks::default()),
                weight: FontWeight::NORMAL,
                style: FontStyle::Normal,
            },
            mono_font: Font {
                family: SharedString::from("Consolas"),
                features: FontFeatures::default(),
                fallbacks: Some(FontFallbacks::default()),
                weight: FontWeight::NORMAL,
                style: FontStyle::Normal,
            },
        };

        for mode in [ThemeMode::Dark, ThemeMode::Light] {
            let theme = GpuiTheme::new(mode, fonts.clone());
            assert_eq!(theme.mode, mode);
            assert_ne!(theme.accent, theme.signal_running);
            assert_eq!(theme.bad_ink, Hsla::from(rgb(theme.palette.bad_ink)));
            assert_eq!(theme.signal_idle, Hsla::from(rgb(theme.palette.signal_idle)));
            assert_eq!(theme.text_view_motion().stream_fade(), Duration::ZERO);
            assert_eq!(
                theme.text_view_motion().stream_fade_stagger(),
                Duration::ZERO
            );

            let md_style = theme.markdown_text_view_style();
            assert_eq!(md_style.inline_code.background_color, Some(theme.accent));
            assert_eq!(md_style.inline_code.color, Some(theme.accent_fg));
            assert_eq!(md_style.is_dark, mode == ThemeMode::Dark);

            let preview_style = theme.code_preview_text_view_style();
            assert_eq!(
                preview_style.inline_code.background_color,
                Some(theme.accent)
            );
            assert_eq!(preview_style.is_dark, mode == ThemeMode::Dark);
        }
    }

    #[test]
    fn theme_preference_persists_and_reloads_roundtrip() {
        let unique = format!(
            "wishing-machine-theme-pref-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        );
        let temp_dir = std::env::temp_dir().join(unique);
        let db_path = temp_dir.join("workbench.db");
        let pref_path = theme_preference_path_for_db(&db_path);
        assert!(pref_path.ends_with(THEME_PREFERENCE_FILE));
        assert_eq!(load_persisted_theme_mode(Some(&pref_path)), None);

        persist_theme_mode_to_path(&pref_path, ThemeMode::Light).expect("persist light");
        assert_eq!(
            load_persisted_theme_mode(Some(&pref_path)),
            Some(ThemeMode::Light)
        );

        persist_theme_mode_to_path(&pref_path, ThemeMode::Dark).expect("persist dark");
        assert_eq!(
            load_persisted_theme_mode(Some(&pref_path)),
            Some(ThemeMode::Dark)
        );

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn ephemeral_cli_theme_override_does_not_overwrite_persisted_preference() {
        let unique = format!(
            "wishing-machine-theme-ephemeral-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        );
        let temp_dir = std::env::temp_dir().join(unique);
        let pref_path = temp_dir.join(THEME_PREFERENCE_FILE);
        persist_theme_mode_to_path(&pref_path, ThemeMode::Dark).expect("seed dark preference");

        let mut state = ThemePreferenceState {
            mode: ThemeMode::Light,
            persistence_path: Some(pref_path.clone()),
            last_persisted: load_persisted_theme_mode(Some(&pref_path)),
        };

        // Simulating `--theme light` at startup (`persist = false`): in-memory mode becomes Light,
        // while the persisted file on disk stays Dark.
        apply_theme_preference_update(&mut state, ThemeMode::Light, false);
        assert_eq!(state.mode, ThemeMode::Light);
        assert_eq!(
            load_persisted_theme_mode(Some(&pref_path)),
            Some(ThemeMode::Dark)
        );

        // Runtime user toggle (`persist = true`) updates disk preference.
        apply_theme_preference_update(&mut state, ThemeMode::Light, true);
        assert_eq!(
            load_persisted_theme_mode(Some(&pref_path)),
            Some(ThemeMode::Light)
        );

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn v4_05_and_v4_06_theme_radii_bevel_tnum_signals_and_component_fg_contrast() {
        use workbench_core::theme::contrast_ratio;

        let fonts = FontConfig {
            ui_font: Font {
                family: SharedString::from("Segoe UI"),
                features: FontFeatures::default(),
                fallbacks: Some(FontFallbacks::default()),
                weight: FontWeight::NORMAL,
                style: FontStyle::Normal,
            },
            mono_font: Font {
                family: SharedString::from("Consolas"),
                features: FontFeatures::default(),
                fallbacks: Some(FontFallbacks::default()),
                weight: FontWeight::NORMAL,
                style: FontStyle::Normal,
            },
        };

        let dark = GpuiTheme::new(ThemeMode::Dark, fonts.clone());
        let light = GpuiTheme::new(ThemeMode::Light, fonts);

        // 1. Architectural radius ladder 12 / 10 / 6 / 4 DIP
        for theme in [&dark, &light] {
            assert_eq!(theme.r_shell, px(12.0));
            assert_eq!(theme.r_dock, px(10.0));
            assert_eq!(theme.r_control, px(6.0));
            assert_eq!(theme.r_chip, px(4.0));
            assert!(theme.sh_xs.is_empty());
            assert!(theme.sh_sm.is_empty());
            assert_eq!(
                theme.tabular_nums().tag_value_list(),
                &[("tnum".to_string(), 1u32)]
            );
            assert_eq!(
                theme.signal(SignalPriority::Error).dot,
                theme.signal_error
            );
            assert_eq!(
                theme.signal(SignalPriority::Pending).dot,
                theme.signal_pending
            );
            assert_eq!(
                theme.signal(SignalPriority::Running).dot,
                theme.signal_running
            );
            assert_eq!(
                theme.signal(SignalPriority::Success).dot,
                theme.signal_success
            );
            assert_eq!(theme.signal(SignalPriority::Idle).dot, theme.signal_idle);
        }

        // 2. Dark floating & dock containers carry 1px top white 6-8% inset highlight; light does not.
        assert!(dark.sh_dock.iter().any(|s| s.inset && (s.color.a - 0.07).abs() < 0.015));
        assert!(dark.sh_floating.iter().any(|s| s.inset && (s.color.a - 0.07).abs() < 0.015));
        assert!(light.sh_dock.iter().all(|s| !s.inset));
        assert!(light.sh_floating.iter().all(|s| !s.inset));

        // 3. gpui_component semantic foregrounds meet WCAG AA (>= 4.5:1) in both Light & Dark.
        for mode in [ThemeMode::Light, ThemeMode::Dark] {
            let p = ColorPalette::for_mode(mode);
            assert!(contrast_ratio(p.on_signal_fg(p.bad), p.bad) >= 4.5);
            assert!(contrast_ratio(p.on_signal_fg(p.good), p.good) >= 4.5);
            assert!(contrast_ratio(p.on_signal_fg(p.caution), p.caution) >= 4.5);
            assert!(contrast_ratio(p.on_signal_fg(p.signal_running), p.signal_running) >= 4.5);
        }
    }
}
