//! Workbench v4 material, contrast and type tokens (GPUI-free).

/// Default cold blue-gray neutral tint hue in OKLCH degrees (`--tint-h`).
pub const TINT_HUE_DEG: u16 = 235;
/// Default teal accent hue in OKLCH degrees (`--accent-h`).
pub const ACCENT_HUE_DEG: u16 = 205;
/// Envelope scale factor converting Oryn `superellipse(1.6)` radii to standard GPUI circular radii.
pub const RADIUS_FALLBACK_SCALE: f32 = 0.70;

/// Unified 5-level visual priority for semantic status indicators (`V4-06`).
///
/// Ordered strictly from highest urgency to lowest:
/// 1. `Error`: failed / disconnected / revoked (alert red)
/// 2. `Pending`: awaiting user approval / answer / warning (amber)
/// 3. `Running`: actively executing / streaming (indigo)
/// 4. `Success`: explicitly succeeded / completed (emerald)
/// 5. `Idle`: normal online / idle / inactive (neutral neutral gray)
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SignalPriority {
    Error = 1,
    Pending = 2,
    Running = 3,
    Success = 4,
    Idle = 5,
}

impl SignalPriority {
    /// Returns the higher-urgency priority between `self` and `other`.
    pub const fn highest(self, other: Self) -> Self {
        if (self as u8) <= (other as u8) {
            self
        } else {
            other
        }
    }

    /// Maps thread activity booleans to a single canonical 5-level visual priority.
    pub const fn from_thread_state(
        has_error: bool,
        has_pending: bool,
        is_running: bool,
        is_completed: bool,
    ) -> Self {
        if has_error {
            Self::Error
        } else if has_pending {
            Self::Pending
        } else if is_running {
            Self::Running
        } else if is_completed {
            Self::Success
        } else {
            Self::Idle
        }
    }
}

/// Active theme polarity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ThemeMode {
    #[default]
    Dark,
    Light,
}

impl ThemeMode {
    pub const fn toggle(self) -> Self {
        match self {
            Self::Dark => Self::Light,
            Self::Light => Self::Dark,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Dark => "深色",
            Self::Light => "浅色",
        }
    }

    pub fn from_cli_str(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "dark" => Some(Self::Dark),
            "light" => Some(Self::Light),
            _ => None,
        }
    }
}

/// Five low-chroma tool call categories in the D-draft specification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolCategory {
    Read,
    Edit,
    Exec,
    Web,
    Agent,
}

/// Complete sRGB color token palette (`0xRRGGBB`) for one polarity of the workbench.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ColorPalette {
    /// Opaque fallback for the navigation shell (`--bg`).
    pub bg: u32,
    /// L1 paper sheet background (`--panel`).
    pub panel: u32,
    pub shell_tint: u32,
    pub floating: u32,
    pub beacon: u32,
    pub brand_hover: u32,
    pub brand_press: u32,
    /// Raised card & dark floating overlay background (`--raised`).
    pub raised: u32,
    /// Recessed code/output/diff well (`--inset`).
    pub inset: u32,
    /// Interactive hover surface (`--hover`).
    pub hover: u32,
    /// Pressed / selected neutral surface (`--active`).
    pub active: u32,
    /// 1px hairline border (`--line`).
    pub line: u32,
    /// Strong divider (`--line-strong`).
    pub line_strong: u32,

    /// Primary body text (`--text`).
    pub text: u32,
    /// Secondary muted text (`--text-muted`).
    pub text_muted: u32,
    /// Faint text maintaining >= 4.5:1 contrast (`--text-faint`).
    pub text_faint: u32,
    /// Decorative / disabled ink, never for body text (`--text-ghost`).
    pub text_ghost: u32,

    /// Primary neutral ink button background (`--ink` / neutral primary).
    pub ink: u32,
    /// Foreground text on `ink` button (`--ink-fg`).
    pub ink_fg: u32,

    /// Low-contrast neutral accent fill (`--accent`, e.g. inline code & hover rows — never cyan).
    pub accent: u32,
    /// Foreground text on `accent` surface (`--accent-fg`).
    pub accent_fg: u32,

    /// Primary semantic signal/focus color (`--brand`).
    pub brand: u32,
    /// Foreground text on `brand` surface (`--brand-fg`).
    pub brand_fg: u32,
    /// Soft neutral wash for active pills & subtle selections (`--accent-soft`).
    pub accent_soft: u32,
    /// Interactive/link ink tuned to >= 4.5:1 contrast (`--accent-ink`).
    pub accent_ink: u32,

    /// Success / diff addition (`--good`).
    pub good: u32,
    /// Success ink tuned for text contrast (`--good-ink`).
    pub good_ink: u32,
    /// Warning (`--caution`).
    pub caution: u32,
    /// Warning ink tuned for text contrast (`--caution-ink`).
    pub caution_ink: u32,
    /// Error / diff deletion / close button hover (`--bad`).
    pub bad: u32,
    /// Error ink tuned for >= 4.5:1 text contrast (`--bad-ink`).
    pub bad_ink: u32,

    /// Signal: running / active execution (indigo).
    pub signal_running: u32,
    /// Signal ink: running / active execution (>= 4.5:1 text contrast).
    pub signal_running_ink: u32,
    /// Signal: pending user approval (amber).
    pub signal_pending: u32,
    /// Signal ink: pending user approval (>= 4.5:1 text contrast).
    pub signal_pending_ink: u32,
    /// Signal: failed / disconnected (alert red).
    pub signal_error: u32,
    /// Signal ink: failed / disconnected (>= 4.5:1 text contrast).
    pub signal_error_ink: u32,
    /// Signal: succeeded / completed (emerald).
    pub signal_success: u32,
    /// Signal ink: succeeded / completed (>= 4.5:1 text contrast).
    pub signal_success_ink: u32,
    /// Signal: neutral online / idle (neutral gray).
    pub signal_idle: u32,
    /// Signal ink: neutral online / idle (>= 4.5:1 text contrast).
    pub signal_idle_ink: u32,

    /// Tool category: read (`--cat-read`).
    pub cat_read: u32,
    /// Tool category: edit (`--cat-edit`).
    pub cat_edit: u32,
    /// Tool category: command exec (`--cat-exec`).
    pub cat_exec: u32,
    /// Tool category: web search (`--cat-web`).
    pub cat_web: u32,
    /// Tool category: subagent (`--cat-agent`).
    pub cat_agent: u32,
}

impl ColorPalette {
    pub const LIGHT: Self = Self {
        bg: 0xf1efea,
        panel: 0xfbfaf7,
        shell_tint: 0xf4f2ed,
        floating: 0xffffff,
        beacon: 0xe9e1d5,
        brand_hover: 0x4a60e0,
        brand_press: 0x3446b8,
        raised: 0xffffff,
        inset: 0xf4f3ef,
        hover: 0xf7f6f2,
        active: 0xe9ecf8,
        line: 0x181612,
        line_strong: 0x181612,
        text: 0x1d1e21,
        text_muted: 0x4a4d55,
        text_faint: 0x686c75,
        text_ghost: 0x898b91,
        ink: 0x24252a,
        ink_fg: 0xffffff,
        accent: 0xf4f3ef,
        accent_fg: 0x1d1e21,
        brand: 0x3f55d4,
        brand_fg: 0xffffff,
        accent_soft: 0xe9ecf8,
        accent_ink: 0x3f55d4,
        good: 0x1b7347,
        caution: 0x935600,
        bad: 0xb42318,
        good_ink: 0x1b7347,
        bad_ink: 0xb42318,
        caution_ink: 0x935600,
        signal_running: 0x3f55d4,
        signal_running_ink: 0x3f55d4,
        signal_pending: 0x935600,
        signal_pending_ink: 0x935600,
        signal_error: 0xb42318,
        signal_error_ink: 0xb42318,
        signal_success: 0x1b7347,
        signal_success_ink: 0x1b7347,
        signal_idle: 0x4a4d55,
        signal_idle_ink: 0x4a4d55,

        cat_read: 0x2563eb,
        cat_edit: 0xb45309,
        cat_exec: 0x047857,
        cat_web: 0x6d28d9,
        cat_agent: 0x0e7490,
    };

    pub const DARK: Self = Self {
        bg: 0x0e1015,
        panel: 0x131417,
        shell_tint: 0x0b0d12,
        floating: 0x1e1f25,
        beacon: 0x352d25,
        brand_hover: 0x9baeff,
        brand_press: 0x7a8ff5,
        raised: 0x1b1c20,
        inset: 0x0f1013,
        hover: 0x212228,
        active: 0x262832,
        line: 0xffffff,
        line_strong: 0xffffff,
        text: 0xededea,
        text_muted: 0xb4b6bc,
        text_faint: 0x8b8e96,
        text_ghost: 0x686b73,
        ink: 0xe6e7ec,
        ink_fg: 0x131417,
        accent: 0x1b1c20,
        accent_fg: 0xededea,
        brand: 0x8ea2ff,
        brand_fg: 0x0d1030,
        accent_soft: 0x262832,
        accent_ink: 0x8ea2ff,
        good: 0x79d3a6,
        caution: 0xf0b762,
        bad: 0xff8f87,
        good_ink: 0x79d3a6,
        bad_ink: 0xff8f87,
        caution_ink: 0xf0b762,
        signal_running: 0x8ea2ff,
        signal_running_ink: 0x8ea2ff,
        signal_pending: 0xf0b762,
        signal_pending_ink: 0xf0b762,
        signal_error: 0xff8f87,
        signal_error_ink: 0xff8f87,
        signal_success: 0x79d3a6,
        signal_success_ink: 0x79d3a6,
        signal_idle: 0xb4b6bc,
        signal_idle_ink: 0xb4b6bc,

        cat_read: 0x60a5fa,
        cat_edit: 0xfbbf24,
        cat_exec: 0x34d399,
        cat_web: 0xa78bfa,
        cat_agent: 0x22d3ee,
    };

    pub const fn for_mode(mode: ThemeMode) -> Self {
        match mode {
            ThemeMode::Dark => Self::DARK,
            ThemeMode::Light => Self::LIGHT,
        }
    }

    /// Opaque floating surface when backdrop filters are off.
    pub const fn floating_surface(self, _mode: ThemeMode) -> u32 {
        self.floating
    }

    pub const fn category_color(self, category: ToolCategory) -> u32 {
        match category {
            ToolCategory::Read => self.cat_read,
            ToolCategory::Edit => self.cat_edit,
            ToolCategory::Exec => self.cat_exec,
            ToolCategory::Web => self.cat_web,
            ToolCategory::Agent => self.cat_agent,
        }
    }

    /// Resolves `(dot_or_fill_rgb, accessible_ink_rgb)` for a 5-level [`SignalPriority`].
    pub const fn signal_pair(self, priority: SignalPriority) -> (u32, u32) {
        match priority {
            SignalPriority::Error => (self.signal_error, self.signal_error_ink),
            SignalPriority::Pending => (self.signal_pending, self.signal_pending_ink),
            SignalPriority::Running => (self.signal_running, self.signal_running_ink),
            SignalPriority::Success => (self.signal_success, self.signal_success_ink),
            SignalPriority::Idle => (self.signal_idle, self.signal_idle_ink),
        }
    }

    /// Picks whichever of `0x09090b` (near-black) or `0xffffff` (pure white) yields higher
    /// WCAG 2.1 contrast against `bg_rgb` (used for `gpui_component` semantic `*_foreground`).
    pub fn on_signal_fg(self, bg_rgb: u32) -> u32 {
        const DARK_INK: u32 = 0x09090b;
        const LIGHT_INK: u32 = 0xffffff;
        if contrast_ratio(DARK_INK, bg_rgb) >= contrast_ratio(LIGHT_INK, bg_rgb) {
            DARK_INK
        } else {
            LIGHT_INK
        }
    }
}

/// Architectural precision corner radius ladder (`12 / 16 / 6 / 4 DIP`, `V4-05`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ArchitecturalRadii {
    /// `12 DIP`: primary columns, cards, and floating popovers (`r_shell`).
    pub shell: f32,
    /// `16 DIP`: composer dock and modal dialogs (`r_dock`).
    pub dock: f32,
    /// `6 DIP`: buttons, text inputs, menu items, and tree rows (`r_control`).
    pub control: f32,
    /// `4 DIP`: badges, tags, status pills, and mini icon buttons (`r_chip`).
    pub chip: f32,
}

impl ArchitecturalRadii {
    pub const DEFAULT: Self = Self {
        shell: 12.0,
        dock: 16.0,
        control: 6.0,
        chip: 4.0,
    };
}

/// Converts an Oryn `superellipse(1.6)` radius into its GPUI circular fallback radius (`* 0.70`, rounded).
pub fn fallback_radius(oryn_radius_dip: f32) -> f32 {
    (oryn_radius_dip * RADIUS_FALLBACK_SCALE).round()
}

/// GPUI circular radius scale (DIP) derived via the 0.70 envelope fallback.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RadiusScale {
    /// `r-xs`: 6 -> 4 DIP (kbd, inline code, badges, checkboxes).
    pub xs: f32,
    /// `r-sm`: 9 -> 6 DIP (tree rows, chips, count pills).
    pub sm: f32,
    /// `r-md`: 12 -> 8 DIP (buttons, inputs, tab slider, window controls).
    pub md: f32,
    /// `r-lg`: 18 -> 13 DIP (tool cards, code blocks, bubbles, panel cards).
    pub lg: f32,
    /// `r-xl` (`sheet-r`): 32 -> 22 DIP (thread sheet, right panel sheet, floating dock).
    pub xl: f32,
    /// `r-2xl` (`side-r`): 36 -> 25 DIP (left sidebar container, home centered card).
    pub xxl: f32,
}

impl RadiusScale {
    pub const ORYN_GPUI_FALLBACK: Self = Self {
        xs: 4.0,
        sm: 6.0,
        md: 8.0,
        lg: 13.0,
        xl: 22.0,
        xxl: 25.0,
    };
}

/// Only opaque paper may use 12 DIP metadata. Keep prose and input at 15 DIP.
pub const METADATA_DIP: f32 = 12.0;
pub const MIN_CAPTION_DIP: f32 = 13.0;
pub const MIN_CARD_TITLE_DIP: f32 = 14.0;
pub const MIN_CODE_DIP: f32 = 13.0;
pub const MIN_FONT_SIZE_DIP: f32 = 15.0;

/// Typography size & line-height scale (DIP).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TypographyScale {
    pub caption_size: f32,
    pub caption_line_height: f32,
    pub ui_sm_size: f32,
    pub ui_sm_line_height: f32,
    pub ui_size: f32,
    pub ui_line_height: f32,
    pub prose_size: f32,
    pub prose_line_height_ratio: f32,
    pub code_size: f32,
    pub code_line_height: f32,
}

impl TypographyScale {
    pub const DEFAULT: Self = Self {
        caption_size: MIN_CAPTION_DIP,
        caption_line_height: 20.0,
        ui_sm_size: MIN_CARD_TITLE_DIP,
        ui_sm_line_height: 20.0,
        ui_size: MIN_FONT_SIZE_DIP,
        ui_line_height: 22.0,
        prose_size: MIN_FONT_SIZE_DIP,
        prose_line_height_ratio: 26.0 / 15.0,
        code_size: MIN_CODE_DIP,
        code_line_height: 20.0,
    };

    pub const fn clamp_min_font_size(size: f32) -> f32 {
        if size < MIN_FONT_SIZE_DIP {
            MIN_FONT_SIZE_DIP
        } else {
            size
        }
    }

    const fn clamp_line_height(line_height: f32, font_size: f32) -> f32 {
        if line_height < font_size {
            font_size
        } else {
            line_height
        }
    }

    pub const fn clamped(self) -> Self {
        let caption_size = self.caption_size.max(MIN_CAPTION_DIP);
        let ui_sm_size = self.ui_sm_size.max(MIN_CARD_TITLE_DIP);
        let ui_size = Self::clamp_min_font_size(self.ui_size);
        let prose_size = Self::clamp_min_font_size(self.prose_size);
        let code_size = self.code_size.max(MIN_CODE_DIP);
        Self {
            caption_size,
            caption_line_height: Self::clamp_line_height(self.caption_line_height, caption_size),
            ui_sm_size,
            ui_sm_line_height: Self::clamp_line_height(self.ui_sm_line_height, ui_sm_size),
            ui_size,
            ui_line_height: Self::clamp_line_height(self.ui_line_height, ui_size),
            prose_size,
            prose_line_height_ratio: self.prose_line_height_ratio,
            code_size,
            code_line_height: Self::clamp_line_height(self.code_line_height, code_size),
        }
    }

    pub const fn prose_line_height_dip(self) -> f32 {
        self.prose_size * self.prose_line_height_ratio
    }
}

/// Preferred UI sans-serif font stack with platform-specific CJK fallback.
#[cfg(target_os = "linux")]
pub const UI_FONT_STACK: &[&str] = &[
    "Inter",
    "Noto Sans CJK SC",
    "Ubuntu",
    "DejaVu Sans",
    "Noto Sans SC",
];

#[cfg(not(target_os = "linux"))]
pub const UI_FONT_STACK: &[&str] = &[
    "Segoe UI Variable Text",
    "Segoe UI",
    "Microsoft YaHei UI",
    "Noto Sans SC",
];

/// Preferred monospace font stack for code, commands, and diff wells.
#[cfg(target_os = "linux")]
pub const MONO_FONT_STACK: &[&str] = &[
    "JetBrains Mono",
    "Noto Sans Mono",
    "DejaVu Sans Mono",
    "Noto Sans CJK SC",
];

#[cfg(not(target_os = "linux"))]
pub const MONO_FONT_STACK: &[&str] = &[
    "Cascadia Mono",
    "Consolas",
    "JetBrains Mono",
    "JetBrainsMono NF",
];

/// Computes WCAG 2.1 relative luminance for an sRGB `0xRRGGBB` hex color.
pub fn relative_luminance(rgb: u32) -> f64 {
    fn channel(byte: u32) -> f64 {
        let s = (byte as f64) / 255.0;
        if s <= 0.04045 {
            s / 12.92
        } else {
            ((s + 0.055) / 1.055).powf(2.4)
        }
    }
    let r = channel((rgb >> 16) & 0xff);
    let g = channel((rgb >> 8) & 0xff);
    let b = channel(rgb & 0xff);
    0.2126 * r + 0.7152 * g + 0.0722 * b
}

/// Computes WCAG 2.1 contrast ratio between two `0xRRGGBB` sRGB colors.
pub fn contrast_ratio(a: u32, b: u32) -> f64 {
    let la = relative_luminance(a);
    let lb = relative_luminance(b);
    let (hi, lo) = if la >= lb { (la, lb) } else { (lb, la) };
    (hi + 0.05) / (lo + 0.05)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fallback_radius_matches_oryn_0_70_table() {
        let scale = RadiusScale::ORYN_GPUI_FALLBACK;
        assert_eq!(fallback_radius(6.0), scale.xs);
        assert_eq!(fallback_radius(9.0), scale.sm);
        assert_eq!(fallback_radius(12.0), scale.md);
        assert_eq!(fallback_radius(18.0), scale.lg);
        assert_eq!(fallback_radius(32.0), scale.xl);
        assert_eq!(fallback_radius(36.0), scale.xxl);
    }

    #[test]
    fn theme_mode_toggle_and_cli_parsing() {
        assert_eq!(ThemeMode::Dark.toggle(), ThemeMode::Light);
        assert_eq!(ThemeMode::Light.toggle(), ThemeMode::Dark);
        assert_eq!(ThemeMode::from_cli_str("dark"), Some(ThemeMode::Dark));
        assert_eq!(ThemeMode::from_cli_str("LIGHT"), Some(ThemeMode::Light));
        assert_eq!(ThemeMode::from_cli_str("sepia"), None);
    }

    #[test]
    fn wo_036_material_surfaces_and_dual_focus_meet_contrast_targets() {
        assert_eq!(ColorPalette::DARK.shell_tint, 0x0b0d12);
        assert_eq!(ColorPalette::LIGHT.shell_tint, 0xf4f2ed);
        for p in [ColorPalette::DARK, ColorPalette::LIGHT] {
            assert!(relative_luminance(p.bg) < relative_luminance(p.panel));
            assert!(relative_luminance(p.shell_tint) < relative_luminance(p.panel));
        }
        for (p, surfaces, accents) in [
            (
                ColorPalette::DARK,
                [0x0e1015, 0x131417, 0x1b1c20, 0x1e1f25, 0x0f1013],
                [0x8ea2ff, 0xf0b762],
            ),
            (
                ColorPalette::LIGHT,
                [0xf1efea, 0xfbfaf7, 0xffffff, 0xffffff, 0xf4f3ef],
                [0x3f55d4, 0x935600],
            ),
        ] {
            assert_eq!([p.bg, p.panel, p.raised, p.floating, p.inset], surfaces);
            assert_eq!([p.brand, p.signal_pending], accents);
            assert!(contrast_ratio(p.text_muted, p.active) >= 4.5);
            assert!(contrast_ratio(p.signal_pending, p.beacon) >= 4.5);
            assert!(contrast_ratio(p.text, p.beacon) >= 4.5);
            assert!(contrast_ratio(p.text_faint, p.inset) >= 4.5);
            assert_eq!(p.signal_error, p.bad);
            assert_eq!(p.signal_success, p.good);
        }
    }

    #[test]
    fn text_and_signal_inks_meet_wcag_aa_contrast_across_surfaces() {
        for mode in [ThemeMode::Light, ThemeMode::Dark] {
            let p = ColorPalette::for_mode(mode);
            let surfaces = [
                ("panel", p.panel),
                ("raised", p.raised),
                ("floating", p.floating_surface(mode)),
                ("bg", p.bg),
                ("accent", p.accent),
            ];
            for (surface_name, surface) in surfaces {
                assert!(
                    contrast_ratio(p.text, surface) >= 12.0,
                    "{mode:?} primary text on {surface_name} contrast too low: {:.2}",
                    contrast_ratio(p.text, surface)
                );
                assert!(
                    contrast_ratio(p.text_muted, surface) >= 5.5,
                    "{mode:?} muted text on {surface_name} contrast too low: {:.2}",
                    contrast_ratio(p.text_muted, surface)
                );
                assert!(
                    contrast_ratio(p.text_faint, surface) >= 4.5,
                    "{mode:?} faint text on {surface_name} contrast must be >= 4.5:1 (got {:.2})",
                    contrast_ratio(p.text_faint, surface)
                );
                assert!(
                    contrast_ratio(p.accent_ink, surface) >= 4.5,
                    "{mode:?} accent_ink on {surface_name} contrast must be >= 4.5:1 (got {:.2})",
                    contrast_ratio(p.accent_ink, surface)
                );
                assert!(
                    contrast_ratio(p.good_ink, surface) >= 4.5,
                    "{mode:?} good_ink on {surface_name} contrast must be >= 4.5:1 (got {:.2})",
                    contrast_ratio(p.good_ink, surface)
                );
                assert!(
                    contrast_ratio(p.caution_ink, surface) >= 4.5,
                    "{mode:?} caution_ink on {surface_name} contrast must be >= 4.5:1 (got {:.2})",
                    contrast_ratio(p.caution_ink, surface)
                );
                assert!(
                    contrast_ratio(p.bad_ink, surface) >= 4.5,
                    "{mode:?} bad_ink on {surface_name} contrast must be >= 4.5:1 (got {:.2})",
                    contrast_ratio(p.bad_ink, surface)
                );
                assert!(
                    contrast_ratio(p.signal_running_ink, surface) >= 4.5,
                    "{mode:?} signal_running_ink on {surface_name} contrast must be >= 4.5:1 (got {:.2})",
                    contrast_ratio(p.signal_running_ink, surface)
                );
                assert!(
                    contrast_ratio(p.signal_idle_ink, surface) >= 4.5,
                    "{mode:?} signal_idle_ink on {surface_name} contrast must be >= 4.5:1 (got {:.2})",
                    contrast_ratio(p.signal_idle_ink, surface)
                );
            }
            assert!(
                contrast_ratio(p.ink_fg, p.ink) >= 12.0,
                "{mode:?} inverted ink button contrast too low: {:.2}",
                contrast_ratio(p.ink_fg, p.ink)
            );
            assert!(
                contrast_ratio(p.accent_fg, p.accent) >= 12.0,
                "{mode:?} accent_fg on accent contrast too low: {:.2}",
                contrast_ratio(p.accent_fg, p.accent)
            );
            assert!(
                contrast_ratio(p.brand_fg, p.brand) >= 4.5,
                "{mode:?} brand button foreground contrast must be >= 4.5:1 (got {:.2})",
                contrast_ratio(p.brand_fg, p.brand)
            );
        }
    }

    #[test]
    fn typography_prose_line_height_matches_spec() {
        let typo = TypographyScale::DEFAULT;
        assert!(typo.caption_size >= MIN_CAPTION_DIP);
        assert!(typo.ui_sm_size >= MIN_CARD_TITLE_DIP);
        assert!(typo.ui_size >= MIN_FONT_SIZE_DIP);
        assert!(typo.prose_size >= MIN_FONT_SIZE_DIP);
        assert!(typo.code_size >= MIN_CODE_DIP);
        assert_eq!(typo.caption_size, 13.0);
        assert_eq!(typo.ui_sm_size, 14.0);
        assert_eq!(typo.ui_size, 15.0);
        assert_eq!(typo.prose_size, 15.0);
        assert_eq!(typo.code_size, 13.0);
        assert!((typo.prose_line_height_dip() - 26.0).abs() < 0.01);
        assert!(typo.caption_line_height > typo.caption_size);
        assert!(typo.ui_sm_line_height > typo.ui_sm_size);
        assert!(typo.ui_line_height > typo.ui_size);
        assert!(typo.code_line_height > typo.code_size);
        #[cfg(target_os = "linux")]
        {
            assert_eq!(UI_FONT_STACK[0], "Inter");
            assert!(UI_FONT_STACK.contains(&"Noto Sans CJK SC"));
            assert!(MONO_FONT_STACK.contains(&"Noto Sans Mono"));
        }
        #[cfg(not(target_os = "linux"))]
        {
            assert_eq!(UI_FONT_STACK[0], "Segoe UI Variable Text");
            assert!(UI_FONT_STACK.contains(&"Microsoft YaHei UI"));
            assert!(MONO_FONT_STACK.contains(&"Consolas"));
        }
    }

    #[test]
    fn wo_003_typography_scale_enforces_role_floors_and_clamping() {
        assert_eq!(MIN_FONT_SIZE_DIP, 15.0);
        assert_eq!(TypographyScale::clamp_min_font_size(9.5), 15.0);
        assert_eq!(TypographyScale::clamp_min_font_size(14.9), 15.0);
        assert_eq!(TypographyScale::clamp_min_font_size(15.0), 15.0);
        assert_eq!(TypographyScale::clamp_min_font_size(18.5), 18.5);

        let undersized = TypographyScale {
            caption_size: 10.0,
            caption_line_height: 21.0,
            ui_sm_size: 11.5,
            ui_sm_line_height: 22.0,
            ui_size: 13.0,
            ui_line_height: 23.0,
            prose_size: 14.5,
            prose_line_height_ratio: 1.7,
            code_size: 12.0,
            code_line_height: 22.5,
        };
        let clamped = undersized.clamped();
        assert_eq!(clamped.caption_size, MIN_CAPTION_DIP);
        assert_eq!(clamped.ui_sm_size, MIN_CARD_TITLE_DIP);
        assert_eq!(clamped.ui_size, 15.0);
        assert_eq!(clamped.prose_size, 15.0);
        assert_eq!(clamped.code_size, MIN_CODE_DIP);
    }

    #[test]
    fn architectural_radii_follow_12_16_6_4_ladder() {
        let r = ArchitecturalRadii::DEFAULT;
        assert_eq!(r.shell, 12.0);
        assert_eq!(r.dock, 16.0);
        assert_eq!(r.control, 6.0);
        assert_eq!(r.chip, 4.0);
    }

    #[test]
    fn signal_priority_ordering_and_foreground_wcag_aa_contrast() {
        assert!(SignalPriority::Error < SignalPriority::Pending);
        assert!(SignalPriority::Pending < SignalPriority::Running);
        assert!(SignalPriority::Running < SignalPriority::Success);
        assert!(SignalPriority::Success < SignalPriority::Idle);
        assert_eq!(
            SignalPriority::highest(SignalPriority::Idle, SignalPriority::Pending),
            SignalPriority::Pending
        );
        assert_eq!(
            SignalPriority::from_thread_state(false, true, true, true),
            SignalPriority::Pending
        );
        assert_eq!(
            SignalPriority::from_thread_state(false, false, false, false),
            SignalPriority::Idle
        );

        for mode in [ThemeMode::Light, ThemeMode::Dark] {
            let p = ColorPalette::for_mode(mode);
            assert_eq!(p.signal_pair(SignalPriority::Error), (p.signal_error, p.signal_error_ink));
            assert_eq!(
                p.signal_pair(SignalPriority::Pending),
                (p.signal_pending, p.signal_pending_ink)
            );
            assert_eq!(
                p.signal_pair(SignalPriority::Running),
                (p.signal_running, p.signal_running_ink)
            );
            assert_eq!(
                p.signal_pair(SignalPriority::Success),
                (p.signal_success, p.signal_success_ink)
            );
            assert_eq!(p.signal_pair(SignalPriority::Idle), (p.signal_idle, p.signal_idle_ink));

            for (name, bg) in [
                ("bad", p.bad),
                ("good", p.good),
                ("caution", p.caution),
                ("signal_running", p.signal_running),
            ] {
                let fg = p.on_signal_fg(bg);
                let ratio = contrast_ratio(fg, bg);
                assert!(
                    ratio >= 4.5,
                    "{mode:?} on_signal_fg for {name} ({bg:#08x} -> {fg:#08x}) contrast {ratio:.2} < 4.5"
                );
            }
        }
    }
}
