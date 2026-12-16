//! GPUI visual tokens derived from `workbench_core::theme` (Oryn v0.2.7 D-draft).

use gpui::{
    App, BoxShadow, Font, FontFallbacks, FontFeatures, FontStyle, FontWeight, Global,
    HighlightStyle, Hsla, Pixels, SharedString, StyleRefinement, Styled as _, point, px, rems, rgb,
};
use gpui_component::text::TextViewStyle;
use workbench_core::theme::{
    ColorPalette, MONO_FONT_STACK, RadiusScale, ThemeMode, ToolCategory, TypographyScale,
    UI_FONT_STACK,
};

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

    pub brand: Hsla,
    pub brand_fg: Hsla,
    pub accent_soft: Hsla,
    pub accent_ink: Hsla,

    pub good: Hsla,
    pub good_ink: Hsla,
    pub caution: Hsla,
    pub caution_ink: Hsla,
    pub bad: Hsla,

    pub r_xs: Pixels,
    pub r_sm: Pixels,
    pub r_md: Pixels,
    pub r_lg: Pixels,
    pub r_xl: Pixels,
    pub r_2xl: Pixels,

    pub sh_xs: Vec<BoxShadow>,
    pub sh_sm: Vec<BoxShadow>,
    pub sh_md: Vec<BoxShadow>,

    pub typo: TypographyScale,
    pub fonts: FontConfig,
}

impl Global for GpuiTheme {}

impl GpuiTheme {
    pub fn new(mode: ThemeMode, fonts: FontConfig) -> Self {
        let p = ColorPalette::for_mode(mode);
        let r = RadiusScale::ORYN_GPUI_FALLBACK;
        let floating = Hsla::from(rgb(p.floating_surface(mode)));
        let black = Hsla::from(rgb(0x000000));

        let (sh_xs, sh_sm, sh_md) = match mode {
            ThemeMode::Light => (
                vec![BoxShadow {
                    color: black.opacity(0.05),
                    offset: point(px(0.), px(1.)),
                    blur_radius: px(2.),
                    spread_radius: px(0.),
                    inset: false,
                }],
                vec![BoxShadow {
                    color: black.opacity(0.05),
                    offset: point(px(0.), px(1.)),
                    blur_radius: px(4.),
                    spread_radius: px(0.),
                    inset: false,
                }],
                vec![BoxShadow {
                    color: black.opacity(0.08),
                    offset: point(px(0.), px(6.)),
                    blur_radius: px(18.),
                    spread_radius: px(-2.),
                    inset: false,
                }],
            ),
            ThemeMode::Dark => (
                vec![BoxShadow {
                    color: black.opacity(0.24),
                    offset: point(px(0.), px(1.)),
                    blur_radius: px(3.),
                    spread_radius: px(0.),
                    inset: false,
                }],
                vec![BoxShadow {
                    color: black.opacity(0.32),
                    offset: point(px(0.), px(2.)),
                    blur_radius: px(8.),
                    spread_radius: px(0.),
                    inset: false,
                }],
                vec![BoxShadow {
                    color: black.opacity(0.46),
                    offset: point(px(0.), px(8.)),
                    blur_radius: px(22.),
                    spread_radius: px(-2.),
                    inset: false,
                }],
            ),
        };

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
            brand: Hsla::from(rgb(p.brand)),
            brand_fg: Hsla::from(rgb(p.brand_fg)),
            accent_soft: Hsla::from(rgb(p.accent_soft)),
            accent_ink: Hsla::from(rgb(p.accent_ink)),
            good: Hsla::from(rgb(p.good)),
            good_ink: Hsla::from(rgb(p.good_ink)),
            caution: Hsla::from(rgb(p.caution)),
            caution_ink: Hsla::from(rgb(p.caution_ink)),
            bad: Hsla::from(rgb(p.bad)),
            r_xs: px(r.xs),
            r_sm: px(r.sm),
            r_md: px(r.md),
            r_lg: px(r.lg),
            r_xl: px(r.xl),
            r_2xl: px(r.xxl),
            sh_xs,
            sh_sm,
            sh_md,
            typo: TypographyScale::DEFAULT,
            fonts,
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
    pub fn agy_mode_badge_colors(&self, mode_id: &str, open: bool) -> (Hsla, Hsla, Hsla) {
        let normalized = mode_id.trim().to_ascii_lowercase();
        let (soft_alpha, border_alpha) = match self.mode {
            ThemeMode::Light => (0.14, 0.45),
            ThemeMode::Dark => (0.20, 0.52),
        };
        match normalized.as_str() {
            "auto" => (
                self.caution
                    .opacity(if open { soft_alpha + 0.06 } else { soft_alpha }),
                self.caution.opacity(if open { 0.72 } else { border_alpha }),
                self.caution_ink,
            ),
            "accept-edits" | "accept_edits" | "acceptedits" => (
                self.good
                    .opacity(if open { soft_alpha + 0.06 } else { soft_alpha }),
                self.good.opacity(if open { 0.68 } else { border_alpha }),
                self.good_ink,
            ),
            "plan" => (
                self.accent_soft,
                self.brand.opacity(if open { 0.68 } else { 0.42 }),
                self.accent_ink,
            ),
            _ => {
                if open {
                    (self.accent_soft, self.brand.opacity(0.55), self.accent_ink)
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

    /// Builds a consistent Oryn-themed [`TextViewStyle`] for transcript Markdown messages.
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
                color: Some(self.accent_ink),
                background_color: Some(self.inset),
                ..Default::default()
            });
        style.highlight_theme = match self.mode {
            ThemeMode::Dark => gpui_component::highlighter::HighlightTheme::default_dark(),
            ThemeMode::Light => gpui_component::highlighter::HighlightTheme::default_light(),
        };
        style.is_dark = self.mode == ThemeMode::Dark;
        style
    }

    /// Builds a compact Oryn-themed [`TextViewStyle`] for read-only right-panel code previews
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
            .code_block(code_block);
        style.highlight_theme = match self.mode {
            ThemeMode::Dark => gpui_component::highlighter::HighlightTheme::default_dark(),
            ThemeMode::Light => gpui_component::highlighter::HighlightTheme::default_light(),
        };
        style.is_dark = self.mode == ThemeMode::Dark;
        style
    }
}

/// Synchronizes the global `GpuiTheme` and `gpui_component::Theme` polarity.
pub fn apply_theme_mode(mode: ThemeMode, cx: &mut App) {
    let fonts = cx
        .try_global::<GpuiTheme>()
        .map(|t| t.fonts.clone())
        .unwrap_or_else(|| FontConfig::detect(cx));
    let gpui_theme = GpuiTheme::new(mode, fonts);
    let fg = gpui_theme.text;
    let muted_fg = gpui_theme.text_faint;
    let muted_bg = gpui_theme.inset;
    let border = gpui_theme.line;
    let accent = gpui_theme.accent_soft;
    let link = gpui_theme.accent_ink;
    let brand = gpui_theme.brand;
    let selection = match mode {
        ThemeMode::Light => gpui_theme.brand.opacity(0.22),
        ThemeMode::Dark => gpui_theme.brand.opacity(0.32),
    };
    let ui_font_family = gpui_theme.fonts.ui_font.family.clone();
    let mono_font_family = gpui_theme.fonts.mono_font.family.clone();
    let mono_font_size = px(gpui_theme.typo.code_size);
    cx.set_global(gpui_theme);

    let component_mode = match mode {
        ThemeMode::Dark => gpui_component::ThemeMode::Dark,
        ThemeMode::Light => gpui_component::ThemeMode::Light,
    };
    gpui_component::Theme::change(component_mode, None, cx);

    let comp = gpui_component::Theme::global_mut(cx);
    comp.colors.foreground = fg;
    comp.colors.muted_foreground = muted_fg;
    comp.colors.muted = muted_bg;
    comp.colors.border = border;
    comp.colors.accent = accent;
    comp.colors.link = link;
    comp.colors.link_hover = brand;
    comp.colors.caret = brand;
    comp.colors.ring = brand;
    comp.colors.selection = selection;
    comp.font_family = ui_font_family;
    comp.mono_font_family = mono_font_family;
    comp.mono_font_size = mono_font_size;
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
}
