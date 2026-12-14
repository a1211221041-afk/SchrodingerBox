//! Oryn v0.2.7 D-draft ("晴·手作") design token definitions (GPUI-free).
//!
//! Implements the teal default preset (`--tint-h = 235`, `--accent-h = 205`),
//! opaque four-layer no-blur material surfaces, 0.70 superellipse radius fallback,
//! and typography scale & font fallback chain.

/// Default cold blue-gray neutral tint hue in OKLCH degrees (`--tint-h`).
pub const TINT_HUE_DEG: u16 = 235;
/// Default teal accent hue in OKLCH degrees (`--accent-h`).
pub const ACCENT_HUE_DEG: u16 = 205;
/// Envelope scale factor converting Oryn `superellipse(1.6)` radii to standard GPUI circular radii.
pub const RADIUS_FALLBACK_SCALE: f32 = 0.70;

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

/// Complete sRGB color token palette (`0xRRGGBB`) for one polarity of the teal preset.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ColorPalette {
    /// L0 desktop canvas background (`--bg`).
    pub bg: u32,
    /// L1 paper sheet background (`--panel`).
    pub panel: u32,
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

    /// Primary neutral ink button background (`--ink`).
    pub ink: u32,
    /// Foreground text on `ink` button (`--ink-fg`).
    pub ink_fg: u32,

    /// Teal accent strictly for "needs you": send, focus, unread, pending approval (`--brand`).
    pub brand: u32,
    /// Foreground text on `brand` surface (`--brand-fg`).
    pub brand_fg: u32,
    /// Soft accent wash for active pills & approval highlights (`--accent-soft`).
    pub accent_soft: u32,
    /// Accent text tuned to >= 4.5:1 contrast (`--accent-ink`).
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
    /// Exact sRGB palette converted from Oryn v0.2.7 OKLCH tokens (light polarity).
    pub const LIGHT: Self = Self {
        bg: 0xebf1f5,
        panel: 0xfbfdfe,
        raised: 0xf3f6f9,
        inset: 0xeff3f6,
        hover: 0xe5eaee,
        active: 0xdbe2e7,
        line: 0xdbe1e4,
        line_strong: 0xc5ccd0,

        text: 0x121a1e,
        text_muted: 0x454f54,
        text_faint: 0x5a6266,
        text_ghost: 0x8d9397,

        ink: 0x182125,
        ink_fg: 0xf8fafc,

        brand: 0x007c89,
        brand_fg: 0xf5feff,
        accent_soft: 0xdfedf0,
        accent_ink: 0x006771,

        good: 0x168b49,
        good_ink: 0x1b7542,
        caution: 0xc48400,
        caution_ink: 0x896216,
        bad: 0xd02b31,

        cat_read: 0x316cb5,
        cat_edit: 0x9f6700,
        cat_exec: 0x168b49,
        cat_web: 0x7358b3,
        cat_agent: 0x007c89,
    };

    /// Exact sRGB palette converted from Oryn v0.2.7 OKLCH tokens (dark polarity).
    pub const DARK: Self = Self {
        bg: 0x080d10,
        panel: 0x10161a,
        raised: 0x161d21,
        inset: 0x0a0f12,
        hover: 0x1c2429,
        active: 0x242d32,
        line: 0x232a2e,
        line_strong: 0x363e44,

        text: 0xe7ecef,
        text_muted: 0xa4acb1,
        text_faint: 0x828a8f,
        text_ghost: 0x52595e,

        ink: 0xe4e9eb,
        ink_fg: 0x0c1316,

        brand: 0x57cbd7,
        brand_fg: 0x111718,
        accent_soft: 0x1d3237,
        accent_ink: 0x57cbd7,

        good: 0x5bcc80,
        good_ink: 0x5bcc80,
        caution: 0xf1ba4b,
        caution_ink: 0xf1ba4b,
        bad: 0xfa6863,

        cat_read: 0x8cbaf7,
        cat_edit: 0xedbb64,
        cat_exec: 0x5bcc80,
        cat_web: 0xbca9f7,
        cat_agent: 0x6bc8d3,
    };

    pub const fn for_mode(mode: ThemeMode) -> Self {
        match mode {
            ThemeMode::Dark => Self::DARK,
            ThemeMode::Light => Self::LIGHT,
        }
    }

    /// Opaque L2 floating overlay surface (no-blur fallback): `panel` in light, `raised` in dark.
    pub const fn floating_surface(self, mode: ThemeMode) -> u32 {
        match mode {
            ThemeMode::Light => self.panel,
            ThemeMode::Dark => self.raised,
        }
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
        caption_size: 11.0,
        caption_line_height: 16.0,
        ui_sm_size: 12.0,
        ui_sm_line_height: 18.0,
        ui_size: 13.0,
        ui_line_height: 20.0,
        prose_size: 14.5,
        prose_line_height_ratio: 1.7,
        code_size: 12.5,
        code_line_height: 19.0,
    };

    pub const fn prose_line_height_dip(self) -> f32 {
        self.prose_size * self.prose_line_height_ratio
    }
}

/// Preferred UI sans-serif font stack (Latin Mona Sans first, Windows CJK system fallback).
pub const UI_FONT_STACK: &[&str] = &[
    "Mona Sans",
    "Segoe UI Variable Text",
    "Segoe UI",
    "Microsoft YaHei UI",
    "Noto Sans SC",
];

/// Preferred monospace font stack for code, commands, and diff wells.
pub const MONO_FONT_STACK: &[&str] = &[
    "JetBrains Mono",
    "JetBrainsMono NF",
    "Cascadia Mono",
    "Consolas",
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
    fn light_and_dark_palettes_match_oryn_baseline_hex_values() {
        assert_eq!(TINT_HUE_DEG, 235);
        assert_eq!(ACCENT_HUE_DEG, 205);

        let light = ColorPalette::for_mode(ThemeMode::Light);
        assert_eq!(light.bg, 0xebf1f5);
        assert_eq!(light.panel, 0xfbfdfe);
        assert_eq!(light.brand, 0x007c89);
        assert_eq!(light.floating_surface(ThemeMode::Light), light.panel);

        let dark = ColorPalette::for_mode(ThemeMode::Dark);
        assert_eq!(dark.bg, 0x080d10);
        assert_eq!(dark.panel, 0x10161a);
        assert_eq!(dark.brand, 0x57cbd7);
        assert_eq!(dark.floating_surface(ThemeMode::Dark), dark.raised);
    }

    #[test]
    fn text_and_accent_inks_meet_wcag_aa_contrast_on_paper() {
        for mode in [ThemeMode::Light, ThemeMode::Dark] {
            let p = ColorPalette::for_mode(mode);
            assert!(
                contrast_ratio(p.text, p.panel) >= 12.0,
                "{mode:?} primary text contrast too low"
            );
            assert!(
                contrast_ratio(p.text_muted, p.panel) >= 6.0,
                "{mode:?} muted text contrast too low"
            );
            assert!(
                contrast_ratio(p.text_faint, p.panel) >= 4.5,
                "{mode:?} faint text contrast must be >= 4.5:1"
            );
            assert!(
                contrast_ratio(p.accent_ink, p.panel) >= 4.5,
                "{mode:?} accent_ink contrast must be >= 4.5:1"
            );
            assert!(
                contrast_ratio(p.good_ink, p.panel) >= 4.5,
                "{mode:?} good_ink contrast must be >= 4.5:1"
            );
            assert!(
                contrast_ratio(p.brand_fg, p.brand) >= 4.5,
                "{mode:?} brand button foreground contrast must be >= 4.5:1"
            );
        }
    }

    #[test]
    fn typography_prose_line_height_matches_spec() {
        let typo = TypographyScale::DEFAULT;
        assert_eq!(typo.caption_size, 11.0);
        assert_eq!(typo.ui_size, 13.0);
        assert_eq!(typo.prose_size, 14.5);
        assert!((typo.prose_line_height_dip() - 24.65).abs() < 0.01);
        assert_eq!(UI_FONT_STACK[0], "Mona Sans");
        assert!(UI_FONT_STACK.contains(&"Microsoft YaHei UI"));
        assert!(MONO_FONT_STACK.contains(&"Consolas"));
    }
}
