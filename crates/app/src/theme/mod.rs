//! GPUI visual tokens derived from `workbench_core::theme` (`v4` Obsidian & Porcelain).

pub mod motion;

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use gpui::{
    App, BoxShadow, FocusHandle, Font, FontFallbacks, FontFeatures, FontStyle, FontWeight, Global,
    HighlightStyle, Hsla, InteractiveElement, IntoElement, MouseButton, ParentElement, Pixels,
    SharedString, StatefulInteractiveElement, StyleRefinement, Styled, div, point,
    prelude::FluentBuilder as _, px, rems, rgb, svg,
};
use gpui_base::{
    ReduceMotionPreference, apply_system_reduce_motion, set_reduce_motion_preference,
};
use gpui_component::highlighter::HighlightTheme;
use gpui_component::text::{TextViewMotion, TextViewStyle};
use gpui_kit_assets::IconName;
use workbench_core::command::{WatchdogConfig, WatchdogJudgeConfig};
use workbench_core::layout::{
    normalize_main_content_desired_width, normalize_sidebar_desired_width,
};
use workbench_core::model::{
    AGY_MODE_ACCEPT_EDITS, AGY_MODE_DANGEROUSLY_SKIP_PERMISSIONS, AGY_MODE_DEFAULT, AGY_MODE_PLAN,
    AgyModeOption, BiliConfig, BiliRunMode, CODEX_MODE_ASK, CODEX_MODE_AUTO,
    CODEX_MODE_FULL_ACCESS, DEFAULT_BILI_EXTERNAL_ENDPOINT, HarnessDefaultConfig, HarnessKind,
    ThinkingLevel, ThreadReference, is_codex_full_access_mode, normalize_codex_permission_mode,
};
use workbench_core::theme::{
    ArchitecturalRadii, ColorPalette, MIN_CARD_TITLE_DIP, MIN_CODE_DIP, MIN_FONT_SIZE_DIP,
    MONO_FONT_STACK, SignalPriority, ThemeMode, ToolCategory, TypographyScale, UI_FONT_STACK,
};

pub const THEME_PREFERENCE_FILE: &str = "theme-preference.txt";
pub const UI_PREFERENCES_FILE: &str = "ui-preferences.conf";
/// Duration for inline checkmark confirmation on copy/save buttons (`V4-08`: 1.5s auto-restore).
pub const INLINE_CHECK_DURATION: Duration = Duration::from_millis(1500);
/// Default non-blocking Toast lifetime (`V4-08`).
pub const TOAST_DEFAULT_DURATION: Duration = Duration::from_millis(2600);
/// Default top offset (px) for floating Toast pills in windows without a session tab strip (`WO-110`).
pub const TOAST_TOP_OFFSET_DEFAULT_PX: f32 = 56.0;
/// Top offset (px) for floating Toast pills below the main shell topbar and session tab strip (`WO-110`).
pub const TOAST_TOP_OFFSET_BELOW_TABS_PX: f32 = 92.0;
/// Minimum hit size (height/width) for destructive or high-risk actions (`V4-08`: >= 28 DIP).
pub const MIN_DANGEROUS_HIT_SIZE: f32 = 28.0;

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
    // Fixed v4 chrome sizes keep the engine mark, group labels and keycaps
    // aligned with their slots independently of the reading density.
    const ENGINE_BADGE_DIP: f32 = 10.0;
    const MICRO_LABEL_DIP: f32 = 11.0;

    pub fn engine_badge(&self) -> Pixels {
        px(Self::ENGINE_BADGE_DIP)
    }

    pub fn micro_label(&self) -> Pixels {
        px(Self::MICRO_LABEL_DIP)
    }

    pub fn meta(&self) -> Pixels {
        px(workbench_core::theme::METADATA_DIP)
    }

    pub fn caption(&self) -> Pixels {
        px(TypographyScale::DEFAULT.caption_size)
    }

    pub fn ui_sm(&self) -> Pixels {
        px(TypographyScale::DEFAULT.ui_sm_size)
    }

    /// Picks the first installed font from each preferred stack and attaches the rest as fallbacks.
    pub fn detect(cx: &App) -> Self {
        let installed = cx.text_system().all_font_names();
        let (ui, mono) = if cfg!(target_os = "linux") {
            ("DejaVu Sans", "DejaVu Sans Mono")
        } else if cfg!(target_os = "macos") {
            ("PingFang SC", "Menlo")
        } else {
            ("Segoe UI", "Consolas")
        };
        let (ui_family, ui_fallbacks) = resolve_stack(UI_FONT_STACK, &installed, ui);
        let (mono_family, mono_fallbacks) = resolve_stack(MONO_FONT_STACK, &installed, mono);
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
                features: FontFeatures(Arc::new(vec![("liga".into(), 0), ("calt".into(), 0)])),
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

/// Valid numeric input bounds for custom prose and code font sizes (`WO-118`).
pub const PROSE_FONT_SIZE_MIN_PX: f32 = MIN_FONT_SIZE_DIP;
pub const PROSE_FONT_SIZE_MAX_PX: f32 = 24.0;
pub const CODE_FONT_SIZE_MIN_PX: f32 = MIN_CODE_DIP;
pub const CODE_FONT_SIZE_MAX_PX: f32 = 22.0;

/// Parses and validates a direct numeric font size input string within `[min_px, max_px]` (`WO-118`).
///
/// Accepts optional trailing `px`, snaps valid finite values to `0.5 px` increments, and rejects
/// empty, non-numeric, non-finite, or out-of-range inputs with a clear user-facing message.
pub fn parse_font_size_input(raw: &str, min_px: f32, max_px: f32) -> Result<f32, String> {
    let trimmed = raw
        .trim()
        .trim_end_matches("px")
        .trim_end_matches("PX")
        .trim();
    if trimmed.is_empty() {
        return Err(format!("请输入 {min_px:.0}–{max_px:.0} 之间的数字"));
    }
    let val = trimmed
        .parse::<f32>()
        .ok()
        .filter(|v| v.is_finite())
        .ok_or_else(|| format!("无效数字「{trimmed}」，请输入 {min_px:.0}–{max_px:.0}"))?;
    let snapped = (val * 2.0).round() / 2.0;
    if snapped < min_px || snapped > max_px {
        return Err(format!("合法区间为 {min_px:.0}–{max_px:.0} px"));
    }
    Ok(snapped)
}

/// Formats a font size in pixels without redundant `.0` for whole numbers (`16` / `17.5`).
pub fn format_font_size_px(px_val: f32) -> String {
    let rounded = (px_val * 2.0).round() / 2.0;
    if (rounded.fract()).abs() < 0.01 {
        format!("{:.0}", rounded)
    } else {
        format!("{:.1}", rounded)
    }
}

/// Default approval / execution mode for newly created sessions across engines (`WO-118`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DefaultApprovalMode {
    /// Ask on edits & commands (`codex-ask` / `agy: default`).
    #[default]
    OnRequest,
    /// Auto-approve safe workspace edits/actions (`codex-auto` / `agy: accept-edits`).
    AutoWorkspace,
    /// Plan / read-only first (`codex-ask` / `agy: plan`).
    PlanOnly,
    /// Dangerous full-auto: skips ALL permission & sandbox confirmations
    /// (`codex-full-access` / `agy: dangerously-skip-permissions`).
    FullAutoDangerous,
}

impl DefaultApprovalMode {
    pub const ALL: [Self; 4] = [
        Self::OnRequest,
        Self::AutoWorkspace,
        Self::PlanOnly,
        Self::FullAutoDangerous,
    ];

    pub const fn key(self) -> &'static str {
        match self {
            Self::OnRequest => "on_request",
            Self::AutoWorkspace => "auto_workspace",
            Self::PlanOnly => "plan_only",
            Self::FullAutoDangerous => "dangerously_skip_permissions",
        }
    }

    pub fn from_key(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "on_request" | "on-request" | "ask" | "default" => Some(Self::OnRequest),
            "auto_workspace" | "auto-workspace" | "accept-edits" | "codex-auto" => {
                Some(Self::AutoWorkspace)
            }
            "plan_only" | "plan-only" | "plan" | "read-only" => Some(Self::PlanOnly),
            "dangerously_skip_permissions"
            | "dangerously-skip-permissions"
            | "full_auto_dangerous"
            | "full-auto-dangerous"
            | "codex-full-access" => Some(Self::FullAutoDangerous),
            _ => None,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::OnRequest => "按需审批（推荐）",
            Self::AutoWorkspace => "工作区自动",
            Self::PlanOnly => "计划优先",
            Self::FullAutoDangerous => "完全自动（危险）",
        }
    }

    pub const fn desc(self) -> &'static str {
        match self {
            Self::OnRequest => "默认安全档位：编辑与命令按权限策略请求确认（Codex: Ask / agy: default）",
            Self::AutoWorkspace => "工作区内安全修改自动放行（Codex: Auto / agy: accept-edits）",
            Self::PlanOnly => "先只读分析或制定计划后再执行（Codex: Ask / agy: plan）",
            Self::FullAutoDangerous => {
                "跳过所有权限与沙箱确认，直接执行命令与修改（agy: dangerously-skip-permissions / Codex: codex-full-access）"
            }
        }
    }

    pub const fn is_dangerous(self) -> bool {
        matches!(self, Self::FullAutoDangerous)
    }

    pub const fn codex_mode_id(self) -> &'static str {
        match self {
            Self::OnRequest | Self::PlanOnly => CODEX_MODE_ASK,
            Self::AutoWorkspace => CODEX_MODE_AUTO,
            Self::FullAutoDangerous => CODEX_MODE_FULL_ACCESS,
        }
    }

    pub const fn agy_mode_id(self) -> &'static str {
        match self {
            Self::OnRequest => AGY_MODE_DEFAULT,
            Self::AutoWorkspace => AGY_MODE_ACCEPT_EDITS,
            Self::PlanOnly => AGY_MODE_PLAN,
            Self::FullAutoDangerous => AGY_MODE_DANGEROUSLY_SKIP_PERMISSIONS,
        }
    }

    pub const fn mode_id_for_harness(self, harness: HarnessKind) -> Option<&'static str> {
        match harness {
            HarnessKind::Codex => Some(self.codex_mode_id()),
            HarnessKind::Agy => Some(self.agy_mode_id()),
            HarnessKind::Pi => None,
        }
    }
}

/// Preferred prose font size preset (`V4-27`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ProseFontSize {
    Small,
    #[default]
    Standard,
    Large,
    ExtraLarge,
}

impl ProseFontSize {
    pub const ALL: [Self; 4] = [Self::Small, Self::Standard, Self::Large, Self::ExtraLarge];

    pub const fn key(self) -> &'static str {
        match self {
            Self::Small => "small",
            Self::Standard => "standard",
            Self::Large => "large",
            Self::ExtraLarge => "xlarge",
        }
    }

    /// Parses persisted keys; numeric pixel strings are retained strictly for legacy config compatibility
    /// while named keys (`small` / `standard` / `large` / `xlarge`) remain authoritative.
    pub fn from_key(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "small" | "13.5" | "15" | "15.0" => Some(Self::Small),
            "standard" | "14.5" => Some(Self::Standard),
            "large" | "16" | "16.0" => Some(Self::Large),
            "xlarge" | "17.5" | "19" | "19.0" => Some(Self::ExtraLarge),
            _ => None,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Small => "紧凑 15.0",
            Self::Standard => "标准 15.0",
            Self::Large => "舒适 17.5",
            Self::ExtraLarge => "大号 19.0",
        }
    }

    pub const fn px_size(self) -> f32 {
        match self {
            Self::Small | Self::Standard => 15.0,
            Self::Large => 17.5,
            Self::ExtraLarge => 19.0,
        }
    }
}

/// Preferred monospace code font size preset (`V4-27`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CodeFontSize {
    Small,
    #[default]
    Standard,
    Large,
    ExtraLarge,
}

impl CodeFontSize {
    pub const ALL: [Self; 4] = [Self::Small, Self::Standard, Self::Large, Self::ExtraLarge];

    pub const fn key(self) -> &'static str {
        match self {
            Self::Small => "small",
            Self::Standard => "standard",
            Self::Large => "large",
            Self::ExtraLarge => "xlarge",
        }
    }

    /// Parses persisted keys; numeric pixel strings are retained strictly for legacy config compatibility
    /// while named keys (`small` / `standard` / `large` / `xlarge`) remain authoritative.
    pub fn from_key(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "small" | "11.5" => Some(Self::Small),
            "standard" | "12.5" | "15.5" => Some(Self::Standard),
            "large" | "13.5" | "16.5" => Some(Self::Large),
            "xlarge" | "15" | "15.0" | "18" | "18.0" => Some(Self::ExtraLarge),
            _ => None,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Small => "紧凑 13.0 px",
            Self::Standard => "标准 13.0 px",
            Self::Large => "16.5 px",
            Self::ExtraLarge => "18.0 px",
        }
    }

    pub const fn px_size(self) -> f32 {
        match self {
            Self::Small | Self::Standard => 13.0,
            Self::Large => 16.5,
            Self::ExtraLarge => 18.0,
        }
    }

    pub const fn line_height(self) -> f32 {
        match self {
            Self::Small => 19.0,
            Self::Standard => 20.0,
            Self::Large => 25.0,
            Self::ExtraLarge => 27.0,
        }
    }
}

/// Interface spacing & chrome typography density preset (`V4-27`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum UiDensity {
    Compact,
    #[default]
    Standard,
    Comfortable,
}

impl UiDensity {
    pub const ALL: [Self; 3] = [Self::Compact, Self::Standard, Self::Comfortable];

    pub const fn key(self) -> &'static str {
        match self {
            Self::Compact => "compact",
            Self::Standard => "standard",
            Self::Comfortable => "comfortable",
        }
    }

    pub fn from_key(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "compact" => Some(Self::Compact),
            "standard" => Some(Self::Standard),
            "comfortable" => Some(Self::Comfortable),
            _ => None,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Compact => "紧凑",
            Self::Standard => "标准",
            Self::Comfortable => "舒适",
        }
    }

    #[allow(dead_code)]
    pub const fn desc(self) -> &'static str {
        match self {
            Self::Compact => "更密信息密度与较紧凑留白",
            Self::Standard => "默认均衡视觉节奏",
            Self::Comfortable => "更宽松行距与控件间距",
        }
    }

    pub const fn scale(self) -> f32 {
        match self {
            Self::Compact => 0.85,
            Self::Standard => 1.0,
            Self::Comfortable => 1.15,
        }
    }

    pub const fn card_pad(self) -> f32 {
        match self {
            Self::Compact => 11.0,
            Self::Standard => 14.0,
            Self::Comfortable => 18.0,
        }
    }

    pub const fn row_gap(self) -> f32 {
        match self {
            Self::Compact => 8.0,
            Self::Standard => 10.0,
            Self::Comfortable => 13.0,
        }
    }

    pub const fn control_height(self) -> f32 {
        match self {
            Self::Compact => 28.0,
            Self::Standard => 32.0,
            Self::Comfortable => 36.0,
        }
    }

    pub const fn typography_scale(
        self,
        prose: ProseFontSize,
        code: CodeFontSize,
    ) -> TypographyScale {
        let (caption_size, caption_line_height, ui_sm_size, ui_sm_line_height, ui_size, ui_line_height) =
            match self {
                Self::Compact => (13.0, 18.0, 14.0, 19.0, 15.0, 20.0),
                Self::Standard => (13.0, 20.0, 14.0, 20.0, 15.0, 22.0),
                Self::Comfortable => (15.5, 22.0, 16.0, 23.5, 16.5, 24.5),
            };
        TypographyScale {
            caption_size,
            caption_line_height,
            ui_sm_size,
            ui_sm_line_height,
            ui_size,
            ui_line_height,
            prose_size: prose.px_size(),
            prose_line_height_ratio: match prose {
                ProseFontSize::Small => 24.0 / 15.0,
                _ => TypographyScale::DEFAULT.prose_line_height_ratio,
            },
            code_size: code.px_size(),
            code_line_height: code.line_height(),
        }
        .clamped()
    }

    pub fn typography_scale_with_custom(
        self,
        prose: ProseFontSize,
        code: CodeFontSize,
        custom_prose_x10: Option<u16>,
        custom_code_x10: Option<u16>,
    ) -> TypographyScale {
        let mut scale = self.typography_scale(prose, code);
        if let Some(x10) = custom_prose_x10 {
            let px_val = (f32::from(x10) / 10.0).clamp(PROSE_FONT_SIZE_MIN_PX, PROSE_FONT_SIZE_MAX_PX);
            scale.prose_size = px_val;
            scale.prose_line_height_ratio = TypographyScale::DEFAULT.prose_line_height_ratio;
        }
        if let Some(x10) = custom_code_x10 {
            let px_val = (f32::from(x10) / 10.0).clamp(CODE_FONT_SIZE_MIN_PX, CODE_FONT_SIZE_MAX_PX);
            scale.code_size = px_val;
            scale.code_line_height = (px_val * 1.5).round().max(px_val + 4.0);
        }
        scale.clamped()
    }
}

/// Reduced-motion policy synchronized with `gpui_base::ReduceMotionPreference` (`V4-27`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MotionPreference {
    #[default]
    System,
    Reduce,
    Allow,
}

impl MotionPreference {
    pub const ALL: [Self; 3] = [Self::System, Self::Reduce, Self::Allow];

    pub const fn key(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::Reduce => "reduce",
            Self::Allow => "allow",
        }
    }

    pub fn from_key(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "system" => Some(Self::System),
            "reduce" | "reduced" => Some(Self::Reduce),
            "allow" | "full" => Some(Self::Allow),
            _ => None,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::System => "跟随系统",
            Self::Reduce => "减弱动态",
            Self::Allow => "完整动态",
        }
    }

    pub const fn to_gpui_base(self) -> ReduceMotionPreference {
        match self {
            Self::System => ReduceMotionPreference::System,
            Self::Reduce => ReduceMotionPreference::Reduce,
            Self::Allow => ReduceMotionPreference::Allow,
        }
    }
}

/// New-session default model selection strategy (`WO-001`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum NewSessionModelPolicy {
    #[default]
    FollowLast,
    Manual,
}

impl NewSessionModelPolicy {
    pub const ALL: [Self; 2] = [Self::FollowLast, Self::Manual];

    pub const fn key(self) -> &'static str {
        match self {
            Self::FollowLast => "follow_last",
            Self::Manual => "manual",
        }
    }

    pub fn from_key(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "follow_last" | "follow-last" | "last" => Some(Self::FollowLast),
            "manual" => Some(Self::Manual),
            _ => None,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::FollowLast => "跟随上一次",
            Self::Manual => "手动指定",
        }
    }

    pub const fn desc(self) -> &'static str {
        match self {
            Self::FollowLast => "新建会话或切换引擎时，自动沿用该引擎上一次选用/发起会话的模型",
            Self::Manual => "新建会话或切换引擎时，优先选中为该引擎手动指定的默认模型",
        }
    }
}

/// Builds the stable `UiPreferences` key for a local thread (`WO-018`).
pub fn local_thread_pref_key(thread_id: &str) -> String {
    format!("local:{}", sanitize_single_line(thread_id))
}

/// Builds the stable `UiPreferences` key for a remote peer thread (`WO-018`).
pub fn remote_thread_pref_key(host_id: &str, thread_id: &str) -> String {
    format!(
        "remote:{}:{}",
        sanitize_single_line(host_id),
        sanitize_single_line(thread_id)
    )
}

/// Builds the stable `UiPreferences` key for a local or remote [`ThreadReference`] (`WO-018`).
pub fn thread_reference_pref_key(reference: &ThreadReference) -> String {
    if reference.is_remote()
        && let Some(host_id) = reference
            .host_id
            .as_deref()
            .map(str::trim)
            .filter(|h| !h.is_empty())
    {
        remote_thread_pref_key(host_id, &reference.thread_id)
    } else {
        local_thread_pref_key(&reference.thread_id)
    }
}

/// Maximum number of persisted top session tabs (`WO-026`).
pub const MAX_SESSION_TABS: usize = 64;

/// Where active top-level sessions are primarily presented (`WO-026`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SessionNavMode {
    #[default]
    Sidebar,
    Tabs,
}

impl SessionNavMode {
    pub const ALL: [Self; 2] = [Self::Sidebar, Self::Tabs];

    pub const fn key(self) -> &'static str {
        match self {
            Self::Sidebar => "sidebar",
            Self::Tabs => "tabs",
        }
    }

    pub fn from_key(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "sidebar" => Some(Self::Sidebar),
            "tabs" => Some(Self::Tabs),
            _ => None,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Sidebar => "左侧栏",
            Self::Tabs => "顶部标签页",
        }
    }

    #[allow(dead_code)]
    pub const fn desc(self) -> &'static str {
        match self {
            Self::Sidebar => "在左侧树状侧栏中管理所有工作区与活跃会话",
            Self::Tabs => "活跃会话固定在主区域顶部按活跃时间降序排列，侧栏自动收成快捷栏",
        }
    }
}

/// Outcome of the most recent completed/failed turn stored for sidebar/tab unread badges (`WO-029`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnOutcome {
    Done,
    Failed,
}

impl TurnOutcome {
    pub const fn key(self) -> &'static str {
        match self {
            Self::Done => "done",
            Self::Failed => "failed",
        }
    }

    pub fn from_key(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "failed" => Self::Failed,
            _ => Self::Done,
        }
    }
}

/// Shared UI & engine preferences persisted alongside `theme-preference.txt` (`V4-27`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UiPreferences {
    pub prose_size: ProseFontSize,
    pub code_size: CodeFontSize,
    /// Optional custom numeric prose font size in tenths of a px (`150..=240`, `WO-118`).
    pub prose_size_px_x10: Option<u16>,
    /// Optional custom numeric code font size in tenths of a px (`130..=220`, `WO-118`).
    pub code_size_px_x10: Option<u16>,
    pub density: UiDensity,
    pub motion: MotionPreference,
    pub humorous_process_copy: bool,
    pub auto_check_updates: bool,
    pub watchdog_timeout_secs: Option<u64>,
    pub watchdog_judge_harness: Option<String>,
    pub watchdog_judge_model: Option<String>,
    pub watchdog_auto_wake_parent: bool,
    pub default_harness: HarnessKind,
    /// Default approval / execution mode applied to newly created sessions (`WO-118`).
    pub default_approval_mode: DefaultApprovalMode,
    pub codex_path: Option<String>,
    pub pi_path: Option<String>,
    pub agy_path: Option<String>,
    pub new_session_model_policy: NewSessionModelPolicy,
    pub manual_default_models: BTreeMap<HarnessKind, String>,
    pub last_used_models: BTreeMap<HarnessKind, String>,
    pub default_thinking_levels: BTreeMap<HarnessKind, ThinkingLevel>,
    pub last_new_session_modes: BTreeMap<HarnessKind, String>,
    /// Optional user-preferred centered main conversation width in DIP (`None` = default `720`).
    pub main_content_width: Option<u32>,
    /// Optional user-preferred left sidebar width in DIP (`None` = responsive default).
    pub sidebar_width: Option<u32>,
    /// Stable keys (`local:<id>` / `remote:<host_id>:<id>`) of sidebar pinned sessions (`WO-018`).
    pub pinned_threads: BTreeSet<String>,
    /// Stable keys (`local:<id>` / `remote:<host_id>:<id>`) of child sessions detached from parent trees (`WO-018`).
    pub detached_threads: BTreeSet<String>,
    /// Local workspace IDs removed/hidden from the sidebar workspace list without deleting SQLite history (`WO-018`).
    pub hidden_workspaces: BTreeSet<String>,
    /// Stable keys (`local:<id>` / `remote:<host_id>:<id>`) of sessions with unread turn results (`WO-029`).
    pub unread_threads: BTreeMap<String, TurnOutcome>,
    /// Active session navigation mode (`Sidebar` vs `Tabs`, `WO-026`).
    pub session_nav_mode: SessionNavMode,
    /// Deduplicated top-level session keys kept in the top session tab strip (`WO-026`, cap 64).
    pub session_tabs: Vec<String>,
    /// Active top-level tab key restored across restarts (`WO-026`).
    pub session_tab_active: Option<String>,
    /// Persisted `billion-context` (`bili`) context-offload configuration (`WO-022`).
    /// Defaults to `enabled = false`, `Managed`, `Pi = true`, `Agy = false`, `Codex = false`.
    pub bili_config: BiliConfig,
}

impl Default for UiPreferences {
    fn default() -> Self {
        Self {
            prose_size: ProseFontSize::Standard,
            code_size: CodeFontSize::Standard,
            prose_size_px_x10: None,
            code_size_px_x10: None,
            density: UiDensity::Standard,
            motion: MotionPreference::System,
            humorous_process_copy: true,
            auto_check_updates: true,
            watchdog_timeout_secs: Some(300),
            watchdog_judge_harness: None,
            watchdog_judge_model: None,
            watchdog_auto_wake_parent: true,
            default_harness: HarnessKind::Codex,
            default_approval_mode: DefaultApprovalMode::OnRequest,
            codex_path: None,
            pi_path: None,
            agy_path: None,
            new_session_model_policy: NewSessionModelPolicy::FollowLast,
            manual_default_models: BTreeMap::new(),
            last_used_models: BTreeMap::new(),
            default_thinking_levels: BTreeMap::new(),
            last_new_session_modes: BTreeMap::new(),
            main_content_width: None,
            sidebar_width: None,
            pinned_threads: BTreeSet::new(),
            detached_threads: BTreeSet::new(),
            hidden_workspaces: BTreeSet::new(),
            unread_threads: BTreeMap::new(),
            session_nav_mode: SessionNavMode::Sidebar,
            session_tabs: Vec::new(),
            session_tab_active: None,
            bili_config: BiliConfig::default(),
        }
    }
}

impl UiPreferences {
    pub fn watchdog_config(&self) -> WatchdogConfig {
        WatchdogConfig {
            timeout_secs: self.watchdog_timeout_secs,
            judge: self
                .watchdog_judge_harness
                .as_deref()
                .and_then(HarnessKind::from_code)
                .map(|harness| WatchdogJudgeConfig {
                    harness,
                    model_id: self.watchdog_judge_model.clone(),
                }),
            auto_wake_parent: self.watchdog_auto_wake_parent,
            ..WatchdogConfig::default()
        }
    }

    pub fn custom_binary_path(&self, harness: HarnessKind) -> Option<&str> {
        match harness {
            HarnessKind::Codex => self.codex_path.as_deref(),
            HarnessKind::Pi => self.pi_path.as_deref(),
            HarnessKind::Agy => self.agy_path.as_deref(),
        }
    }

    pub fn set_custom_binary_path(&mut self, harness: HarnessKind, path: Option<String>) {
        let cleaned = path
            .map(|p| p.trim().to_string())
            .filter(|p| !p.is_empty());
        match harness {
            HarnessKind::Codex => self.codex_path = cleaned,
            HarnessKind::Pi => self.pi_path = cleaned,
            HarnessKind::Agy => self.agy_path = cleaned,
        }
    }

    pub fn manual_default_model(&self, harness: HarnessKind) -> Option<&str> {
        self.manual_default_models
            .get(&harness)
            .map(String::as_str)
            .filter(|s| !s.trim().is_empty())
    }

    pub fn set_manual_default_model(&mut self, harness: HarnessKind, model_id: Option<String>) {
        let cleaned = model_id
            .map(|m| sanitize_single_line(&m))
            .filter(|m| !m.is_empty());
        match cleaned {
            Some(id) => {
                self.manual_default_models.insert(harness, id);
            }
            None => {
                self.manual_default_models.remove(&harness);
            }
        }
    }

    pub fn last_used_model(&self, harness: HarnessKind) -> Option<&str> {
        self.last_used_models
            .get(&harness)
            .map(String::as_str)
            .filter(|s| !s.trim().is_empty())
    }

    pub fn set_last_used_model(&mut self, harness: HarnessKind, model_id: Option<String>) -> bool {
        let cleaned = model_id
            .map(|m| sanitize_single_line(&m))
            .filter(|m| !m.is_empty());
        match cleaned {
            Some(id) => {
                if self.last_used_models.get(&harness).map(String::as_str) == Some(id.as_str()) {
                    false
                } else {
                    self.last_used_models.insert(harness, id);
                    true
                }
            }
            None => self.last_used_models.remove(&harness).is_some(),
        }
    }

    /// Resolves the desired new-session default model ID for `harness` under the active policy.
    pub fn desired_new_session_model(&self, harness: HarnessKind) -> Option<&str> {
        match self.new_session_model_policy {
            NewSessionModelPolicy::FollowLast => self.last_used_model(harness),
            NewSessionModelPolicy::Manual => self.manual_default_model(harness),
        }
    }

    pub fn default_thinking_level(&self, harness: HarnessKind) -> Option<ThinkingLevel> {
        self.default_thinking_levels.get(&harness).copied()
    }

    pub fn set_default_thinking_level(
        &mut self,
        harness: HarnessKind,
        level: Option<ThinkingLevel>,
    ) -> bool {
        match level {
            Some(lvl) => {
                if self.default_thinking_levels.get(&harness).copied() == Some(lvl) {
                    false
                } else {
                    self.default_thinking_levels.insert(harness, lvl);
                    true
                }
            }
            None => self.default_thinking_levels.remove(&harness).is_some(),
        }
    }

    /// Resolves the desired default thinking level for `harness` (`WO-012`).
    pub fn desired_new_session_thinking(&self, harness: HarnessKind) -> Option<ThinkingLevel> {
        self.default_thinking_level(harness)
    }

    /// Returns the last persisted safe new-session permission/execution mode for `harness` (`WO-017`).
    ///
    /// Security invariant: for `Agy`, defensively blocks `auto` (and aliases) even if manually
    /// injected in memory or config files.
    pub fn last_new_session_mode(&self, harness: HarnessKind) -> Option<&str> {
        self.last_new_session_modes
            .get(&harness)
            .map(String::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .filter(|s| match harness {
                HarnessKind::Agy => AgyModeOption::is_safe_initial_mode_id(s),
                HarnessKind::Codex | HarnessKind::Pi => true,
            })
    }

    /// Records or clears the last new-session permission/execution mode for `harness` (`WO-017`).
    ///
    /// Rejects unsafe initial modes (such as `agy`'s `auto`) without modifying existing entries.
    pub fn set_last_new_session_mode(
        &mut self,
        harness: HarnessKind,
        mode_id: Option<String>,
    ) -> bool {
        let Some(raw) = mode_id else {
            return self.last_new_session_modes.remove(&harness).is_some();
        };
        let cleaned = sanitize_single_line(&raw);
        if cleaned.is_empty() {
            return self.last_new_session_modes.remove(&harness).is_some();
        }
        let Some(sanitized) = sanitize_new_session_mode(harness, &cleaned) else {
            return false;
        };
        if self
            .last_new_session_modes
            .get(&harness)
            .map(String::as_str)
            == Some(sanitized.as_str())
        {
            false
        } else {
            self.last_new_session_modes.insert(harness, sanitized);
            true
        }
    }

    /// Resolves the active prose font size in px (`custom` override if set, else preset) (`WO-118`).
    pub fn effective_prose_size_px(&self) -> f32 {
        self.prose_size_px_x10
            .map(|v| (f32::from(v) / 10.0).clamp(PROSE_FONT_SIZE_MIN_PX, PROSE_FONT_SIZE_MAX_PX))
            .unwrap_or_else(|| self.prose_size.px_size())
    }

    /// Resolves the active code font size in px (`custom` override if set, else preset) (`WO-118`).
    pub fn effective_code_size_px(&self) -> f32 {
        self.code_size_px_x10
            .map(|v| (f32::from(v) / 10.0).clamp(CODE_FONT_SIZE_MIN_PX, CODE_FONT_SIZE_MAX_PX))
            .unwrap_or_else(|| self.code_size.px_size())
    }

    /// Applies a validated custom numeric prose font size in px (`WO-118`).
    pub fn set_prose_size_px(&mut self, px_val: f32) -> bool {
        if !px_val.is_finite() {
            return false;
        }
        let snapped = ((px_val * 2.0).round() / 2.0).clamp(PROSE_FONT_SIZE_MIN_PX, PROSE_FONT_SIZE_MAX_PX);
        let x10 = (snapped * 10.0).round() as u16;
        if self.prose_size_px_x10 == Some(x10) {
            return false;
        }
        self.prose_size_px_x10 = Some(x10);
        true
    }

    /// Applies a validated custom numeric code font size in px (`WO-118`).
    pub fn set_code_size_px(&mut self, px_val: f32) -> bool {
        if !px_val.is_finite() {
            return false;
        }
        let snapped = ((px_val * 2.0).round() / 2.0).clamp(CODE_FONT_SIZE_MIN_PX, CODE_FONT_SIZE_MAX_PX);
        let x10 = (snapped * 10.0).round() as u16;
        if self.code_size_px_x10 == Some(x10) {
            return false;
        }
        self.code_size_px_x10 = Some(x10);
        true
    }

    /// Updates the default approval mode and synchronizes per-harness initial modes for Codex & agy (`WO-118`).
    pub fn set_default_approval_mode(&mut self, mode: DefaultApprovalMode) -> bool {
        let mut changed = self.default_approval_mode != mode;
        self.default_approval_mode = mode;
        if self.set_last_new_session_mode(HarnessKind::Codex, Some(mode.codex_mode_id().to_string())) {
            changed = true;
        }
        if self.set_last_new_session_mode(HarnessKind::Agy, Some(mode.agy_mode_id().to_string())) {
            changed = true;
        }
        changed
    }

    /// Resolves the desired initial permission/execution mode for a new session on `harness` (`WO-017`, `WO-118`).
    pub fn desired_new_session_mode(&self, harness: HarnessKind) -> Option<&str> {
        self.last_new_session_mode(harness).or_else(|| {
            if self.default_approval_mode != DefaultApprovalMode::OnRequest {
                self.default_approval_mode.mode_id_for_harness(harness)
            } else {
                None
            }
        })
    }

    /// Returns the normalized user-preferred centered conversation width in DIP (`None` = default).
    pub fn main_content_width_dip(&self) -> Option<f32> {
        self.main_content_width
            .and_then(|w| normalize_main_content_desired_width(Some(w as f32)))
    }

    /// Sets or clears (`None`) the user-preferred centered conversation width in DIP.
    pub fn set_main_content_width_dip(&mut self, width: Option<f32>) -> bool {
        let normalized = normalize_main_content_desired_width(width).map(|w| w.round() as u32);
        if self.main_content_width == normalized {
            false
        } else {
            self.main_content_width = normalized;
            true
        }
    }

    /// Returns the normalized user-preferred left sidebar width in DIP (`None` = default).
    pub fn sidebar_width_dip(&self) -> Option<f32> {
        self.sidebar_width
            .and_then(|w| normalize_sidebar_desired_width(Some(w as f32)))
    }

    /// Sets or clears (`None`) the user-preferred left sidebar width in DIP.
    pub fn set_sidebar_width_dip(&mut self, width: Option<f32>) -> bool {
        let normalized = normalize_sidebar_desired_width(width).map(|w| w.round() as u32);
        if self.sidebar_width == normalized {
            false
        } else {
            self.sidebar_width = normalized;
            true
        }
    }

    /// Returns all local thread IDs currently pinned in `pinned_threads` (stripping `local:` prefix, `WO-018`).
    pub fn pinned_local_thread_ids(&self) -> Vec<String> {
        self.pinned_threads
            .iter()
            .filter_map(|key| key.strip_prefix("local:"))
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(str::to_string)
            .collect()
    }

    /// Returns all local thread IDs persisted in `session_tabs` (stripping `local:` prefix, `WO-026` / `R-031`).
    pub fn session_tab_local_thread_ids(&self) -> Vec<String> {
        let mut out = Vec::new();
        let mut seen = BTreeSet::new();
        for key in &self.session_tabs {
            if let Some(id) = key.strip_prefix("local:").map(str::trim)
                && !id.is_empty()
                && seen.insert(id.to_string())
            {
                out.push(id.to_string());
            }
        }
        out
    }

    /// Returns the deduplicated union of local thread IDs to hydrate via `HydratePinnedThreads`
    /// on startup / resync (`session_tabs` first so all `<= 64` tabs stay well within the SQLite
    /// hydration cap, followed by `pinned_threads`, `WO-018` / `WO-026` / `R-031`).
    pub fn startup_hydrate_local_thread_ids(&self) -> Vec<String> {
        let mut out = Vec::new();
        let mut seen = BTreeSet::new();
        for id in self
            .session_tab_local_thread_ids()
            .into_iter()
            .chain(self.pinned_local_thread_ids())
        {
            if seen.insert(id.clone()) {
                out.push(id);
            }
        }
        out
    }

    /// Returns all remote `(host_id, thread_id)` keys currently pinned in `pinned_threads` (`WO-018`).
    pub fn pinned_remote_thread_keys(&self) -> BTreeSet<(String, String)> {
        self.pinned_threads
            .iter()
            .filter_map(|key| {
                let rest = key.strip_prefix("remote:")?;
                let (host_id, thread_id) = rest.split_once(':')?;
                let host_id = host_id.trim();
                let thread_id = thread_id.trim();
                (!host_id.is_empty() && !thread_id.is_empty())
                    .then(|| (host_id.to_string(), thread_id.to_string()))
            })
            .collect()
    }

    /// Returns `true` if the session key (`local:<id>` / `remote:<host_id>:<id>`) is pinned (`WO-018`).
    #[allow(dead_code)]
    pub fn is_thread_pinned(&self, key: &str) -> bool {
        self.pinned_threads.contains(key)
    }

    /// Sets pinned state for a session key, returning `true` when modified (`WO-018`).
    pub fn set_thread_pinned(&mut self, key: String, pinned: bool) -> bool {
        let cleaned = sanitize_single_line(&key);
        if cleaned.is_empty() {
            return false;
        }
        if pinned {
            self.pinned_threads.insert(cleaned)
        } else {
            self.pinned_threads.remove(&cleaned)
        }
    }

    /// Toggles pinned state for a session key, returning the new pinned state (`WO-018`).
    pub fn toggle_thread_pinned(&mut self, key: String) -> bool {
        let cleaned = sanitize_single_line(&key);
        if cleaned.is_empty() {
            return false;
        }
        if self.pinned_threads.remove(&cleaned) {
            false
        } else {
            self.pinned_threads.insert(cleaned);
            true
        }
    }

    /// Returns `true` if the child session key is detached from its parent tree (`WO-018`).
    #[allow(dead_code)]
    pub fn is_thread_detached(&self, key: &str) -> bool {
        self.detached_threads.contains(key)
    }

    /// Sets detached state for a child session key, returning `true` when modified (`WO-018`).
    pub fn set_thread_detached(&mut self, key: String, detached: bool) -> bool {
        let cleaned = sanitize_single_line(&key);
        if cleaned.is_empty() {
            return false;
        }
        if detached {
            self.detached_threads.insert(cleaned)
        } else {
            self.detached_threads.remove(&cleaned)
        }
    }

    /// Toggles detached state for a child session key, returning the new detached state (`WO-018`).
    pub fn toggle_thread_detached(&mut self, key: String) -> bool {
        let cleaned = sanitize_single_line(&key);
        if cleaned.is_empty() {
            return false;
        }
        if self.detached_threads.remove(&cleaned) {
            false
        } else {
            self.detached_threads.insert(cleaned);
            true
        }
    }

    /// Returns `true` if a local workspace ID is hidden from the sidebar list (`WO-018`).
    pub fn is_workspace_hidden(&self, workspace_id: &str) -> bool {
        self.hidden_workspaces.contains(workspace_id)
    }

    /// Marks or clears a local workspace ID as hidden from the sidebar list (`WO-018`).
    pub fn set_workspace_hidden(&mut self, workspace_id: String, hidden: bool) -> bool {
        let cleaned = sanitize_single_line(&workspace_id);
        if cleaned.is_empty() {
            return false;
        }
        if hidden {
            self.hidden_workspaces.insert(cleaned)
        } else {
            self.hidden_workspaces.remove(&cleaned)
        }
    }

    /// Returns the persisted unread turn outcome for `key`, if any (`WO-029`).
    pub fn thread_unread(&self, key: &str) -> Option<TurnOutcome> {
        self.unread_threads.get(key).copied()
    }

    /// Marks `key` as having an unread turn result (`WO-029`), returning `true` when modified.
    pub fn set_thread_unread(&mut self, key: String, outcome: TurnOutcome) -> bool {
        let cleaned = sanitize_single_line(&key);
        if cleaned.is_empty() {
            return false;
        }
        if self.unread_threads.get(&cleaned).copied() == Some(outcome) {
            false
        } else {
            self.unread_threads.insert(cleaned, outcome);
            true
        }
    }

    /// Clears the unread mark for `key` (`WO-029`), returning `true` when modified.
    pub fn clear_thread_unread(&mut self, key: &str) -> bool {
        self.unread_threads.remove(key).is_some()
    }

    /// Clears unread marks for a batch of keys (`WO-029`), returning how many were removed.
    pub fn clear_threads_unread(&mut self, keys: &[String]) -> usize {
        let mut removed = 0;
        for key in keys {
            if self.unread_threads.remove(key).is_some() {
                removed += 1;
            }
        }
        removed
    }

    /// Clears all unread marks matching `prefix` (e.g. `remote:<host_id>:` on peer removal, `WO-029`).
    pub fn clear_unread_prefix(&mut self, prefix: &str) -> usize {
        let before = self.unread_threads.len();
        self.unread_threads.retain(|k, _| !k.starts_with(prefix));
        before.saturating_sub(self.unread_threads.len())
    }

    /// Updates the session navigation mode (`Sidebar` vs `Tabs`, `WO-026`), returning `true` when changed.
    pub fn set_session_nav_mode(&mut self, mode: SessionNavMode) -> bool {
        if self.session_nav_mode == mode {
            false
        } else {
            self.session_nav_mode = mode;
            true
        }
    }

    /// Adds a top-level session key to `session_tabs` if absent (`WO-026`), respecting `MAX_SESSION_TABS`.
    pub fn open_session_tab(&mut self, key: String, insert_after: Option<&str>) -> bool {
        let cleaned = sanitize_single_line(&key);
        if cleaned.is_empty() || self.session_tabs.iter().any(|k| k == &cleaned) {
            return false;
        }
        if self.session_tabs.len() >= MAX_SESSION_TABS {
            return false;
        }
        if let Some(after) = insert_after
            && let Some(pos) = self.session_tabs.iter().position(|k| k == after)
        {
            self.session_tabs.insert(pos + 1, cleaned);
        } else {
            self.session_tabs.push(cleaned);
        }
        true
    }

    /// Removes `key` from `session_tabs` and returns its prior index (`WO-026`).
    pub fn close_session_tab(&mut self, key: &str) -> Option<usize> {
        let pos = self.session_tabs.iter().position(|k| k == key)?;
        self.session_tabs.remove(pos);
        if self.session_tab_active.as_deref() == Some(key) {
            self.session_tab_active = None;
        }
        Some(pos)
    }

    /// Batch-removes `keys` from `session_tabs` (`WO-026`), returning `(key, prior_index)` entries removed.
    pub fn close_session_tabs(&mut self, keys: &[String]) -> Vec<(String, usize)> {
        let mut removed = Vec::new();
        for key in keys {
            if let Some(pos) = self.close_session_tab(key) {
                removed.push((key.clone(), pos));
            }
        }
        removed
    }

    /// Sets or clears the active top session tab key (only accepting keys present in `session_tabs`, `WO-026`).
    pub fn set_session_tab_active(&mut self, key: Option<String>) -> bool {
        let normalized = key
            .map(|k| sanitize_single_line(&k))
            .filter(|k| !k.is_empty() && self.session_tabs.iter().any(|existing| existing == k));
        if self.session_tab_active == normalized {
            false
        } else {
            self.session_tab_active = normalized;
            true
        }
    }

    /// Replaces `from` with `to` in `session_tabs`, deduplicating if `to` already exists (`WO-026`).
    pub fn replace_session_tab(&mut self, from: &str, to: String) -> bool {
        let clean_to = sanitize_single_line(&to);
        if clean_to.is_empty() || from == clean_to {
            return false;
        }
        let Some(from_idx) = self.session_tabs.iter().position(|k| k == from) else {
            return false;
        };
        if self.session_tabs.iter().any(|k| k == &clean_to) {
            self.session_tabs.remove(from_idx);
        } else {
            self.session_tabs[from_idx] = clean_to.clone();
        }
        if self.session_tab_active.as_deref() == Some(from) {
            self.session_tab_active = Some(clean_to);
        }
        true
    }

    /// Retains only tab keys matching `keep`, returning how many tabs were removed (`WO-026`).
    pub fn retain_session_tabs(&mut self, keep: impl Fn(&str) -> bool) -> usize {
        let before = self.session_tabs.len();
        self.session_tabs.retain(|k| keep(k));
        if let Some(ref active) = self.session_tab_active
            && !self.session_tabs.iter().any(|k| k == active)
        {
            self.session_tab_active = None;
        }
        before.saturating_sub(self.session_tabs.len())
    }

    /// Projects per-harness effective default model & thinking level for SQLite `app_preferences` sync (`WO-012`).
    pub fn to_core_harness_defaults(&self) -> BTreeMap<HarnessKind, HarnessDefaultConfig> {
        let mut out = BTreeMap::new();
        for harness in [HarnessKind::Codex, HarnessKind::Pi, HarnessKind::Agy] {
            let cfg = HarnessDefaultConfig {
                model_id: self.desired_new_session_model(harness).map(str::to_string),
                thinking_level: self.default_thinking_level(harness),
            }
            .normalized();
            if !cfg.is_empty() {
                out.insert(harness, cfg);
            }
        }
        out
    }

    /// Returns the persisted `billion-context` (`bili`) configuration (`WO-022`).
    #[allow(dead_code)]
    pub fn bili_config(&self) -> &BiliConfig {
        &self.bili_config
    }

    /// Replaces the `bili` configuration after normalization, returning `true` when modified (`WO-022`).
    #[allow(dead_code)]
    pub fn set_bili_config(&mut self, config: BiliConfig) -> bool {
        let normalized = config.normalized();
        if self.bili_config == normalized {
            false
        } else {
            self.bili_config = normalized;
            true
        }
    }

    /// Updates the global `bili` offload enabled switch, returning `true` when modified (`WO-022`).
    #[allow(dead_code)]
    pub fn set_bili_enabled(&mut self, enabled: bool) -> bool {
        if self.bili_config.enabled == enabled {
            false
        } else {
            self.bili_config.enabled = enabled;
            true
        }
    }

    /// Updates the `bili` run mode (`Managed` / `External`), returning `true` when modified (`WO-022`).
    #[allow(dead_code)]
    pub fn set_bili_mode(&mut self, mode: BiliRunMode) -> bool {
        let mut next = self.bili_config.clone();
        next.mode = mode;
        self.set_bili_config(next)
    }

    /// Updates the managed `bili` loopback port, returning `true` when modified (`WO-022`).
    #[allow(dead_code)]
    pub fn set_bili_managed_port(&mut self, port: u16) -> bool {
        let mut next = self.bili_config.clone();
        next.managed_port = port;
        self.set_bili_config(next)
    }

    /// Updates the custom `bili` binary path override, returning `true` when modified (`WO-022`).
    #[allow(dead_code)]
    pub fn set_bili_binary_override(&mut self, path: Option<PathBuf>) -> bool {
        let mut next = self.bili_config.clone();
        next.binary_override = path;
        self.set_bili_config(next)
    }

    /// Updates per-harness opt-in state for `bili`, returning `true` when modified (`WO-022`).
    #[allow(dead_code)]
    pub fn set_bili_harness_enabled(&mut self, harness: HarnessKind, enabled: bool) -> bool {
        if self.bili_config.is_harness_enabled(harness) == enabled
            && self.bili_config.harness_enabled.contains_key(&harness)
        {
            false
        } else {
            self.bili_config.set_harness_enabled(harness, enabled);
            true
        }
    }

    pub fn to_conf_string(&self) -> String {
        let bili = self.bili_config.clone().normalized();
        let bili_endpoint = match &bili.mode {
            BiliRunMode::Managed => "",
            BiliRunMode::External { endpoint } => endpoint.as_str(),
        };
        let bili_path = bili
            .binary_override
            .as_deref()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();
        let mut out = format!(
            concat!(
                "prose_size={}\n",
                "code_size={}\n",
                "density={}\n",
                "reduce_motion={}\n",
                "humorous_process_copy={}\n",
                "auto_check_updates={}\n",
                "watchdog_timeout_secs={}\n",
                "watchdog_judge_harness={}\n",
                "watchdog_judge_model={}\n",
                "watchdog_auto_wake_parent={}\n",
                "default_harness={}\n",
                "codex_path={}\n",
                "pi_path={}\n",
                "agy_path={}\n",
                "new_session_model_policy={}\n",
                "manual_model_codex={}\n",
                "manual_model_pi={}\n",
                "manual_model_agy={}\n",
                "last_model_codex={}\n",
                "last_model_pi={}\n",
                "last_model_agy={}\n",
                "default_thinking_codex={}\n",
                "default_thinking_pi={}\n",
                "default_thinking_agy={}\n",
                "last_new_session_mode_codex={}\n",
                "last_new_session_mode_pi={}\n",
                "last_new_session_mode_agy={}\n",
                "main_content_width={}\n",
                "sidebar_width={}\n",
                "bili_enabled={}\n",
                "bili_mode={}\n",
                "bili_managed_port={}\n",
                "bili_endpoint={}\n",
                "bili_path={}\n",
                "bili_pi={}\n",
                "bili_agy={}\n",
                "bili_codex={}\n"
            ),
            self.prose_size.key(),
            self.code_size.key(),
            self.density.key(),
            self.motion.key(),
            self.humorous_process_copy,
            self.auto_check_updates,
            self.watchdog_timeout_secs
                .map_or_else(|| "off".to_string(), |secs| secs.to_string()),
            sanitize_single_line(self.watchdog_judge_harness.as_deref().unwrap_or("")),
            sanitize_single_line(self.watchdog_judge_model.as_deref().unwrap_or("")),
            self.watchdog_auto_wake_parent,
            self.default_harness.code(),
            sanitize_single_line(self.codex_path.as_deref().unwrap_or("")),
            sanitize_single_line(self.pi_path.as_deref().unwrap_or("")),
            sanitize_single_line(self.agy_path.as_deref().unwrap_or("")),
            self.new_session_model_policy.key(),
            sanitize_single_line(self.manual_default_model(HarnessKind::Codex).unwrap_or("")),
            sanitize_single_line(self.manual_default_model(HarnessKind::Pi).unwrap_or("")),
            sanitize_single_line(self.manual_default_model(HarnessKind::Agy).unwrap_or("")),
            sanitize_single_line(self.last_used_model(HarnessKind::Codex).unwrap_or("")),
            sanitize_single_line(self.last_used_model(HarnessKind::Pi).unwrap_or("")),
            sanitize_single_line(self.last_used_model(HarnessKind::Agy).unwrap_or("")),
            self.default_thinking_level(HarnessKind::Codex)
                .map(ThinkingLevel::code)
                .unwrap_or(""),
            self.default_thinking_level(HarnessKind::Pi)
                .map(ThinkingLevel::code)
                .unwrap_or(""),
            self.default_thinking_level(HarnessKind::Agy)
                .map(ThinkingLevel::code)
                .unwrap_or(""),
            sanitize_single_line(self.last_new_session_mode(HarnessKind::Codex).unwrap_or("")),
            sanitize_single_line(self.last_new_session_mode(HarnessKind::Pi).unwrap_or("")),
            sanitize_single_line(self.last_new_session_mode(HarnessKind::Agy).unwrap_or("")),
            self.main_content_width
                .map(|w| w.to_string())
                .unwrap_or_default(),
            self.sidebar_width
                .map(|w| w.to_string())
                .unwrap_or_default(),
            bili.enabled,
            bili.mode.key(),
            bili.effective_managed_port(),
            sanitize_single_line(bili_endpoint),
            sanitize_single_line(&bili_path),
            bili.is_harness_enabled(HarnessKind::Pi),
            bili.is_harness_enabled(HarnessKind::Agy),
            bili.is_harness_enabled(HarnessKind::Codex),
        );
        for key in &self.pinned_threads {
            let clean = sanitize_single_line(key);
            if !clean.is_empty() {
                out.push_str("pinned_thread=");
                out.push_str(&clean);
                out.push('\n');
            }
        }
        for key in &self.detached_threads {
            let clean = sanitize_single_line(key);
            if !clean.is_empty() {
                out.push_str("detached_thread=");
                out.push_str(&clean);
                out.push('\n');
            }
        }
        for ws_id in &self.hidden_workspaces {
            let clean = sanitize_single_line(ws_id);
            if !clean.is_empty() {
                out.push_str("hidden_workspace=");
                out.push_str(&clean);
                out.push('\n');
            }
        }
        for (key, outcome) in &self.unread_threads {
            let clean = sanitize_single_line(key);
            if !clean.is_empty() {
                out.push_str("unread_thread=");
                out.push_str(&clean);
                out.push('|');
                out.push_str(outcome.key());
                out.push('\n');
            }
        }
        out.push_str("session_nav_mode=");
        out.push_str(self.session_nav_mode.key());
        out.push('\n');
        for key in &self.session_tabs {
            let clean = sanitize_single_line(key);
            if !clean.is_empty() {
                out.push_str("session_tab=");
                out.push_str(&clean);
                out.push('\n');
            }
        }
        if let Some(active) = self.session_tab_active.as_deref() {
            let clean = sanitize_single_line(active);
            if !clean.is_empty() && self.session_tabs.iter().any(|k| k == &clean) {
                out.push_str("session_tab_active=");
                out.push_str(&clean);
                out.push('\n');
            }
        }
        if let Some(x10) = self.prose_size_px_x10 {
            out.push_str(&format!("prose_size_px={}\n", format_font_size_px(f32::from(x10) / 10.0)));
        }
        if let Some(x10) = self.code_size_px_x10 {
            out.push_str(&format!("code_size_px={}\n", format_font_size_px(f32::from(x10) / 10.0)));
        }
        if self.default_approval_mode != DefaultApprovalMode::OnRequest {
            out.push_str("default_approval_mode=");
            out.push_str(self.default_approval_mode.key());
            out.push('\n');
        }
        out
    }

    pub fn from_conf_str(raw: &str) -> Self {
        let mut prefs = Self::default();
        let mut parsed_bili_mode: Option<String> = None;
        let mut parsed_bili_endpoint: Option<String> = None;
        let mut parsed_session_tab_active: Option<String> = None;
        for line in raw.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            let Some((key, val)) = trimmed.split_once('=') else {
                continue;
            };
            let key = key.trim();
            let val = val.trim();
            match key {
                "prose_size" => {
                    if let Some(v) = ProseFontSize::from_key(val) {
                        prefs.prose_size = v;
                    }
                }
                "code_size" => {
                    if let Some(v) = CodeFontSize::from_key(val) {
                        prefs.code_size = v;
                    }
                }
                "prose_size_px" => {
                    if let Ok(px_val) = parse_font_size_input(val, PROSE_FONT_SIZE_MIN_PX, PROSE_FONT_SIZE_MAX_PX) {
                        prefs.set_prose_size_px(px_val);
                    }
                }
                "code_size_px" => {
                    if let Ok(px_val) = parse_font_size_input(val, CODE_FONT_SIZE_MIN_PX, CODE_FONT_SIZE_MAX_PX) {
                        prefs.set_code_size_px(px_val);
                    }
                }
                "default_approval_mode" => {
                    if let Some(mode) = DefaultApprovalMode::from_key(val) {
                        prefs.default_approval_mode = mode;
                    }
                }
                "density" => {
                    if let Some(v) = UiDensity::from_key(val) {
                        prefs.density = v;
                    }
                }
                "reduce_motion" => {
                    if let Some(v) = MotionPreference::from_key(val) {
                        prefs.motion = v;
                    }
                }
                "humorous_process_copy" => {
                    if let Some(enabled) = parse_conf_bool(val) {
                        prefs.humorous_process_copy = enabled;
                    }
                }
                "auto_check_updates" => {
                    if let Some(enabled) = parse_conf_bool(val) {
                        prefs.auto_check_updates = enabled;
                    }
                }
                "watchdog_timeout_secs" => {
                    if val.eq_ignore_ascii_case("off") {
                        prefs.watchdog_timeout_secs = None;
                    } else if let Ok(secs) = val.parse::<u64>()
                        && secs > 0
                    {
                        prefs.watchdog_timeout_secs = Some(secs);
                    }
                }
                "watchdog_judge_harness" => {
                    prefs.watchdog_judge_harness = (!val.is_empty()).then(|| val.to_string());
                }
                "watchdog_judge_model" => {
                    prefs.watchdog_judge_model = (!val.is_empty()).then(|| val.to_string());
                }
                "watchdog_auto_wake_parent" => {
                    if let Some(enabled) = parse_conf_bool(val) {
                        prefs.watchdog_auto_wake_parent = enabled;
                    }
                }
                "default_harness" => {
                    if let Some(h) = HarnessKind::from_code(val) {
                        prefs.default_harness = h;
                    }
                }
                "codex_path" => {
                    prefs.codex_path = (!val.is_empty()).then(|| val.to_string());
                }
                "pi_path" => {
                    prefs.pi_path = (!val.is_empty()).then(|| val.to_string());
                }
                "agy_path" => {
                    prefs.agy_path = (!val.is_empty()).then(|| val.to_string());
                }
                "new_session_model_policy" => {
                    if let Some(policy) = NewSessionModelPolicy::from_key(val) {
                        prefs.new_session_model_policy = policy;
                    }
                }
                "manual_model_codex" => {
                    prefs.set_manual_default_model(HarnessKind::Codex, Some(val.to_string()));
                }
                "manual_model_pi" => {
                    prefs.set_manual_default_model(HarnessKind::Pi, Some(val.to_string()));
                }
                "manual_model_agy" => {
                    prefs.set_manual_default_model(HarnessKind::Agy, Some(val.to_string()));
                }
                "last_model_codex" => {
                    prefs.set_last_used_model(HarnessKind::Codex, Some(val.to_string()));
                }
                "last_model_pi" => {
                    prefs.set_last_used_model(HarnessKind::Pi, Some(val.to_string()));
                }
                "last_model_agy" => {
                    prefs.set_last_used_model(HarnessKind::Agy, Some(val.to_string()));
                }
                "default_thinking_codex" => {
                    prefs.set_default_thinking_level(
                        HarnessKind::Codex,
                        ThinkingLevel::from_code(val),
                    );
                }
                "default_thinking_pi" => {
                    prefs.set_default_thinking_level(
                        HarnessKind::Pi,
                        ThinkingLevel::from_code(val),
                    );
                }
                "default_thinking_agy" => {
                    prefs.set_default_thinking_level(
                        HarnessKind::Agy,
                        ThinkingLevel::from_code(val),
                    );
                }
                "last_new_session_mode_codex" => {
                    prefs.set_last_new_session_mode(HarnessKind::Codex, Some(val.to_string()));
                }
                "last_new_session_mode_pi" => {
                    prefs.set_last_new_session_mode(HarnessKind::Pi, Some(val.to_string()));
                }
                "last_new_session_mode_agy" => {
                    prefs.set_last_new_session_mode(HarnessKind::Agy, Some(val.to_string()));
                }
                "main_content_width" => {
                    if val.is_empty() {
                        prefs.main_content_width = None;
                    } else if let Ok(parsed) = val.parse::<f32>() {
                        prefs.set_main_content_width_dip(Some(parsed));
                    }
                }
                "sidebar_width" => {
                    if val.is_empty() {
                        prefs.sidebar_width = None;
                    } else if let Ok(parsed) = val.parse::<f32>() {
                        prefs.set_sidebar_width_dip(Some(parsed));
                    }
                }
                "pinned_thread" => {
                    prefs.set_thread_pinned(val.to_string(), true);
                }
                "detached_thread" => {
                    prefs.set_thread_detached(val.to_string(), true);
                }
                "hidden_workspace" => {
                    prefs.set_workspace_hidden(val.to_string(), true);
                }
                "unread_thread" => {
                    let (thread_key, outcome) = match val.rsplit_once('|') {
                        Some((k, out)) => (k, TurnOutcome::from_key(out)),
                        None => (val, TurnOutcome::Done),
                    };
                    prefs.set_thread_unread(thread_key.to_string(), outcome);
                }
                "session_nav_mode" => {
                    if let Some(mode) = SessionNavMode::from_key(val) {
                        prefs.session_nav_mode = mode;
                    }
                }
                "session_tab" => {
                    let _ = prefs.open_session_tab(val.to_string(), None);
                }
                "session_tab_active" => {
                    let clean = sanitize_single_line(val);
                    if !clean.is_empty() {
                        parsed_session_tab_active = Some(clean);
                    }
                }
                "bili_enabled" => {
                    if let Some(enabled) = parse_conf_bool(val) {
                        prefs.bili_config.enabled = enabled;
                    }
                }
                "bili_mode" => {
                    let clean = val.trim().to_ascii_lowercase();
                    if clean == "managed" || clean == "external" {
                        parsed_bili_mode = Some(clean);
                    }
                }
                "bili_managed_port" => {
                    if let Ok(port) = val.parse::<u16>()
                        && port > 0
                    {
                        prefs.bili_config.managed_port = port;
                    }
                }
                "bili_endpoint" => {
                    let clean = sanitize_single_line(val);
                    if !clean.is_empty() {
                        parsed_bili_endpoint = Some(clean);
                    }
                }
                "bili_path" => {
                    let clean = sanitize_single_line(val);
                    prefs.bili_config.binary_override = (!clean.is_empty()).then(|| PathBuf::from(clean));
                }
                "bili_pi" => {
                    if let Some(enabled) = parse_conf_bool(val) {
                        prefs.bili_config.set_harness_enabled(HarnessKind::Pi, enabled);
                    }
                }
                "bili_agy" => {
                    if let Some(enabled) = parse_conf_bool(val) {
                        prefs.bili_config.set_harness_enabled(HarnessKind::Agy, enabled);
                    }
                }
                "bili_codex" => {
                    if let Some(enabled) = parse_conf_bool(val) {
                        prefs
                            .bili_config
                            .set_harness_enabled(HarnessKind::Codex, enabled);
                    }
                }
                _ => {}
            }
        }
        if parsed_bili_mode.as_deref() == Some("external") {
            prefs.bili_config.mode = BiliRunMode::External {
                endpoint: parsed_bili_endpoint
                    .unwrap_or_else(|| DEFAULT_BILI_EXTERNAL_ENDPOINT.to_string()),
            };
        } else if parsed_bili_mode.as_deref() == Some("managed") {
            prefs.bili_config.mode = BiliRunMode::Managed;
        }
        prefs.bili_config = prefs.bili_config.normalized();
        if let Some(active) = parsed_session_tab_active {
            prefs.set_session_tab_active(Some(active));
        }
        prefs
    }
}

fn parse_conf_bool(raw: &str) -> Option<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" | "on" => Some(true),
        "false" | "0" | "no" | "off" => Some(false),
        _ => None,
    }
}

fn sanitize_single_line(raw: &str) -> String {
    raw.replace(['\r', '\n'], "").trim().to_string()
}

fn sanitize_new_session_mode(harness: HarnessKind, raw: &str) -> Option<String> {
    let cleaned = sanitize_single_line(raw);
    if cleaned.is_empty() {
        return None;
    }
    match harness {
        HarnessKind::Agy => {
            let normalized = AgyModeOption::normalize_mode_id(&cleaned);
            if !AgyModeOption::is_safe_initial_mode_id(&normalized) {
                return None;
            }
            if normalized.eq_ignore_ascii_case(AGY_MODE_DEFAULT) {
                Some(AGY_MODE_DEFAULT.to_string())
            } else if normalized.eq_ignore_ascii_case(AGY_MODE_ACCEPT_EDITS) {
                Some(AGY_MODE_ACCEPT_EDITS.to_string())
            } else if normalized.eq_ignore_ascii_case(AGY_MODE_PLAN) {
                Some(AGY_MODE_PLAN.to_string())
            } else {
                Some(normalized)
            }
        }
        HarnessKind::Codex | HarnessKind::Pi => Some(cleaned),
    }
}

/// Ready-to-use GPUI color, shadow, radius, and typography tokens for the active theme mode.
#[derive(Debug, Clone)]
pub struct GpuiTheme {
    tokens: Arc<ThemeTokens>,
    pub humorous_process_copy: bool,
    pub auto_check_updates: bool,
    // Most actions (including approvals) are neutral. Only the composer opts into indigo.
    pub ink: Hsla,
    pub ink_fg: Hsla,
}

impl std::ops::Deref for GpuiTheme {
    type Target = ThemeTokens;

    fn deref(&self) -> &Self::Target {
        &self.tokens
    }
}

#[derive(Debug)]
pub struct ThemeTokens {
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

    pub shell: Hsla,
    pub beacon: Hsla,
    pub line_subtle: Hsla,
    pub glass_edge: Hsla,
    pub scrim: Hsla,
    pub r_canvas: Pixels,
    #[allow(dead_code)]
    pub reading_width: Pixels,
    pub brand_hover: Hsla,
    pub brand_press: Hsla,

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

    /// Architectural precision radii (`12 / 16 / 6 / 4 DIP`, `V4-05`).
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
    /// e2 menus, e3 dock, e4 overlays. Highlights are separate 1 DIP edges.
    pub sh_floating: Vec<BoxShadow>,
    pub sh_dock: Vec<BoxShadow>,
    pub sh_overlay: Vec<BoxShadow>,
    pub sh_drawer: Vec<BoxShadow>,

    pub typo: TypographyScale,
    pub fonts: FontConfig,
    #[allow(dead_code)]
    pub density: UiDensity,
    #[allow(dead_code)]
    pub density_scale: f32,
    pub space_card_pad: Pixels,
    pub space_row_gap: Pixels,
    pub space_control_h: Pixels,
    pub reduce_motion: bool,
}

/// Wish Slip warm-charcoal / warm-paper background RGB constants (`WO-027`).
pub const WISH_SLIP_DARK_BG_RGB: u32 = 0x262321;
pub const WISH_SLIP_LIGHT_BG_RGB: u32 = 0xf6f1e7;

/// Derived palette for user message Wish Slip cards (`WO-027`).
#[derive(Debug, Clone, Copy)]
pub struct WishSlipColors {
    pub bg: Hsla,
    pub border: Hsla,
    pub border_hover: Hsla,
    pub border_focus: Hsla,
    pub ribbon: Hsla,
    pub ribbon_lit: Hsla,
    pub ribbon_ghost: Hsla,
    pub divider: Hsla,
    pub chip_bg: Hsla,
    pub chip_border: Hsla,
    pub chip_hover: Hsla,
}

impl Global for GpuiTheme {}

impl GpuiTheme {
    pub(crate) fn shell_background(&self) -> gpui::Background {
        if cfg!(target_os = "linux")
            && self.mode == ThemeMode::Dark
            && !crate::window::mica_enabled()
        {
            // Both stops are opaque, even on compositors without backdrop blur.
            gpui::linear_gradient(
                150.,
                gpui::linear_color_stop(self.panel, 0.),
                gpui::linear_color_stop(self.shell, 1.),
            )
        } else {
            self.shell.into()
        }
    }

    pub fn new(mode: ThemeMode, fonts: FontConfig) -> Self {
        Self::with_preferences(mode, fonts, &UiPreferences::default(), false)
    }

    pub fn with_preferences(
        mode: ThemeMode,
        fonts: FontConfig,
        prefs: &UiPreferences,
        reduce_motion: bool,
    ) -> Self {
        let p = ColorPalette::for_mode(mode);
        let r = ArchitecturalRadii::DEFAULT;
        let floating = Hsla::from(rgb(p.floating_surface(mode)));
        let dark = mode == ThemeMode::Dark;
        let choose = |d, l| if dark { d } else { l };
        let pigment = Hsla::from(rgb(if dark { 0 } else { 0x1f1a12 }));
        let shadow = |x, y, blur, spread, alpha| BoxShadow {
            color: pigment.opacity(alpha),
            offset: point(px(x), px(y)),
            blur_radius: px(blur),
            spread_radius: px(spread),
            inset: false,
        };
        let sh_xs = vec![shadow(0., 1., 2., 0., choose(0.28, 0.06))];
        let sh_sm = sh_xs.clone();
        let sh_floating = vec![
            shadow(0., 1., 1., 0., choose(0.30, 0.05)),
            shadow(0., 8., 24., choose(-6., -8.), choose(0.50, 0.14)),
        ];
        let sh_md = sh_floating.clone();
        let sh_dock = vec![
            shadow(0., 2., 4., 0., choose(0.30, 0.05)),
            shadow(0., 18., 40., choose(-10., -14.), choose(0.62, 0.20)),
        ];
        let sh_overlay = vec![
            shadow(0., 2., 6., 0., choose(0.35, 0.06)),
            shadow(0., 32., 80., choose(-16., -20.), choose(0.70, 0.26)),
        ];
        let sh_drawer = vec![shadow(-12., 0., 32., -16., choose(0.45, 0.12))];
        let tokens = ThemeTokens {
            mode,
            palette: p,
            bg: Hsla::from(rgb(p.bg)),
            panel: Hsla::from(rgb(p.panel)),
            raised: Hsla::from(rgb(p.raised)),
            floating,
            inset: Hsla::from(rgb(p.inset)),
            hover: Hsla::from(rgb(p.hover)),
            active: Hsla::from(rgb(p.active)),
            line: Hsla::from(rgb(p.line)).opacity(choose(0.08, 0.11)),
            line_strong: Hsla::from(rgb(p.line_strong)).opacity(choose(0.14, 0.20)),
            text: Hsla::from(rgb(p.text)),
            text_muted: Hsla::from(rgb(p.text_muted)),
            text_faint: Hsla::from(rgb(p.text_faint)),
            text_ghost: Hsla::from(rgb(p.text_ghost)),
            shell: if crate::window::mica_enabled() {
                Hsla::from(rgb(p.shell_tint)).opacity(choose(0.42, 0.45))
            } else if cfg!(target_os = "linux") && dark {
                Hsla::from(rgb(p.shell_tint))
            } else {
                Hsla::from(rgb(p.bg))
            },
            beacon: Hsla::from(rgb(p.beacon)),
            line_subtle: Hsla::from(rgb(p.line)).opacity(choose(0.05, 0.08)),
            // v7.2 1px top highlight line (`--shine`: subtle white in graphite dark, warm plaster highlight in light).
            glass_edge: Hsla::from(rgb(if dark { 0xffffff } else { 0xfcf9ef }))
                .opacity(choose(0.09, 0.72)),
            scrim: Hsla::from(rgb(if dark { 0x090a0c } else { 0x292722 }))
                .opacity(choose(0.45, 0.25)),
            r_canvas: px(10.),
            reading_width: px(workbench_core::layout::MAIN_CONTENT_DEFAULT_WIDTH),
            brand_hover: Hsla::from(rgb(p.brand_hover)),
            brand_press: Hsla::from(rgb(p.brand_press)),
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
            r_md: px(8.),
            r_lg: px(r.shell),
            r_xl: px(r.shell),
            r_2xl: px(r.shell),
            sh_xs,
            sh_sm,
            sh_md,
            sh_floating,
            sh_dock,
            sh_overlay,
            sh_drawer,
            typo: prefs.density.typography_scale_with_custom(
                prefs.prose_size,
                prefs.code_size,
                prefs.prose_size_px_x10,
                prefs.code_size_px_x10,
            ),
            fonts,
            density: prefs.density,
            density_scale: prefs.density.scale(),
            space_card_pad: px(prefs.density.card_pad()),
            space_row_gap: px(prefs.density.row_gap()),
            space_control_h: px(prefs.density.control_height()),
            reduce_motion,
        };
        Self {
            tokens: Arc::new(tokens),
            humorous_process_copy: prefs.humorous_process_copy,
            auto_check_updates: prefs.auto_check_updates,
            ink: Hsla::from(rgb(p.ink)),
            ink_fg: Hsla::from(rgb(p.ink_fg)),
        }
    }

    pub fn subtle_fill(&self) -> Hsla {
        self.line.alpha(if self.mode == ThemeMode::Dark {
            0.05
        } else {
            0.045
        })
    }
    pub fn ghost_hover(&self) -> Hsla {
        self.line.alpha(if self.mode == ThemeMode::Dark {
            0.07
        } else {
            0.06
        })
    }

    /// Translucent backdrop-blur surface for floating modals & runtime monitor overlays (`WO-048`),
    /// using warm matte plaster (`#F5F3EE`) in Light and matte graphite (`#242529`) in Dark.
    pub fn glass_overlay_bg(&self) -> Hsla {
        self.floating.opacity(match self.mode {
            ThemeMode::Dark => 0.88,
            ThemeMode::Light => 0.90,
        })
    }

    pub fn for_composer(&self) -> Self {
        Self {
            tokens: self.tokens.clone(),
            humorous_process_copy: self.humorous_process_copy,
            auto_check_updates: self.auto_check_updates,
            ink: self.brand,
            ink_fg: self.brand_fg,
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

    /// Semantic `(background, border, foreground)` capsule colors for `agy` ACP execution modes
    /// (`V3-09`, `WO-002`) and Codex 3-tier permission modes (`WO-088` / `WO-091`).
    /// Keeps routine modes (`default`, `codex-ask`, etc.) neutral grayscale (`V4-06`), reserving
    /// amber warning for `auto` / `codex-auto` and red error-signal warning for
    /// `--dangerously-skip-permissions` / `codex-full-access`.
    pub fn agy_mode_badge_colors(&self, mode_id: &str, open: bool) -> (Hsla, Hsla, Hsla) {
        let normalized = mode_id.trim().to_ascii_lowercase();
        let (soft_alpha, border_alpha) = match self.mode {
            ThemeMode::Light => (0.14, 0.45),
            ThemeMode::Dark => (0.18, 0.50),
        };
        if AgyModeOption::is_dangerously_skip_permissions_mode_id(&normalized)
            || is_codex_full_access_mode(&normalized)
        {
            return (
                self.signal_error
                    .opacity(if open { soft_alpha + 0.06 } else { soft_alpha }),
                self.signal_error
                    .opacity(if open { 0.72 } else { border_alpha }),
                self.signal_error_ink,
            );
        }
        if normalized == "auto"
            || normalize_codex_permission_mode(&normalized).as_deref() == Some(CODEX_MODE_AUTO)
        {
            return (
                self.signal_pending
                    .opacity(if open { soft_alpha + 0.06 } else { soft_alpha }),
                self.signal_pending
                    .opacity(if open { 0.72 } else { border_alpha }),
                self.signal_pending_ink,
            );
        }
        if open {
            (self.active, self.line_strong, self.text)
        } else {
            (self.inset, self.line, self.text_muted)
        }
    }

    pub fn close_hover_bg(&self) -> Hsla {
        self.bad.opacity(0.14)
    }

    pub fn focus_ring_color(&self) -> Hsla {
        self.brand
    }

    pub fn focus_ring_shadow(&self) -> BoxShadow {
        BoxShadow {
            color: self.focus_ring_color(),
            offset: point(px(0.), px(0.)),
            blur_radius: px(0.),
            spread_radius: px(2.),
            inset: false,
        }
    }

    /// Derived role colors for user message Wish Slip cards (`WO-027`).
    pub fn wish_slip_colors(&self) -> WishSlipColors {
        let dark = self.mode == ThemeMode::Dark;
        let b = self.brand;
        WishSlipColors {
            bg: Hsla::from(gpui::rgb(if dark {
                WISH_SLIP_DARK_BG_RGB
            } else {
                WISH_SLIP_LIGHT_BG_RGB
            })),
            border: b.opacity(0.16),
            border_hover: b.opacity(0.28),
            border_focus: b.opacity(0.60),
            ribbon: b.opacity(if dark { 0.50 } else { 0.42 }),
            ribbon_lit: b,
            ribbon_ghost: self.text_ghost,
            divider: b.opacity(if dark { 0.10 } else { 0.12 }),
            chip_bg: b.opacity(if dark { 0.06 } else { 0.05 }),
            chip_border: b.opacity(0.14),
            chip_hover: b.opacity(if dark { 0.10 } else { 0.08 }),
        }
    }

    /// Derived role color for assistant byline & necessary secondary copy (>=4.5:1 on panel) (`005` / A1).
    pub fn secondary_necessary_color(&self) -> Hsla {
        self.text_muted
    }

    /// Derived role color for genuinely disabled controls (distinct from active/selected) (`005` / A1).
    pub fn disabled_text_color(&self) -> Hsla {
        self.text_ghost
    }

    pub fn press_bg(&self) -> Hsla {
        self.active
    }

    /// Immediate next-frame press background for primary `theme.ink` buttons (`V4-08`).
    pub fn press_ink_bg(&self) -> Hsla {
        if self.ink == self.brand {
            self.brand_press
        } else {
            self.ink.opacity(0.82)
        }
    }

    /// Immediate next-frame press background for danger/destructive buttons (`V4-08`).
    pub fn press_danger_bg(&self) -> Hsla {
        self.signal_error.opacity(0.24)
    }

    pub fn primary_button_metallic_shadow(&self) -> Vec<BoxShadow> {
        self.sh_xs.clone()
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

    /// Primary amber accent (`#F59E0B`) for annotation badges, left borders, and emphasis (`WO-120A`).
    pub fn annotation_amber(&self) -> Hsla {
        Hsla::from(rgb(0xF59E0B))
    }

    /// High-contrast amber ink (`#FBBF24` in dark, `#B45309` in light) for `#n` indices (`WO-120A`).
    pub fn annotation_amber_ink(&self) -> Hsla {
        match self.mode {
            ThemeMode::Dark => Hsla::from(rgb(0xFBBF24)),
            ThemeMode::Light => Hsla::from(rgb(0xB45309)),
        }
    }

    /// Soft amber fill for annotation quote strips and `#n` badge backgrounds (`WO-120A`).
    pub fn annotation_amber_soft(&self) -> Hsla {
        self.annotation_amber().opacity(match self.mode {
            ThemeMode::Dark => 0.14,
            ThemeMode::Light => 0.11,
        })
    }

    /// Amber hairline border for annotation cards and `#n` pills (`WO-120A`).
    pub fn annotation_amber_line(&self) -> Hsla {
        self.annotation_amber().opacity(0.38)
    }

    /// Secondary violet accent (`#A78BFA`) reserved exclusively for `/btw` sidebar explain (`WO-120A`).
    pub fn aside_accent(&self) -> Hsla {
        match self.mode {
            ThemeMode::Dark => Hsla::from(rgb(0xA78BFA)),
            ThemeMode::Light => Hsla::from(rgb(0x7C3AED)),
        }
    }

    /// Soft violet tint for `/btw` hover states and queue badges (`WO-120A`).
    pub fn aside_soft(&self) -> Hsla {
        self.aside_accent().opacity(match self.mode {
            ThemeMode::Dark => 0.13,
            ThemeMode::Light => 0.10,
        })
    }

    /// Violet border accent for `/btw` chips and queue cards (`WO-120A`).
    pub fn aside_border(&self) -> Hsla {
        self.aside_accent().opacity(0.38)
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

    /// Inline code typography refinement passed to `TextView::inline_code_style(...)` (`WO-003`),
    /// overriding `gpui-base`'s `0.875x` body shrink to honor the code font floor.
    pub fn inline_code_text_view_style(&self) -> StyleRefinement {
        StyleRefinement::default().text_size(px(self.typo.code_size.max(MIN_CODE_DIP)))
    }

    /// Builds a consistent workbench [`TextViewStyle`] for transcript Markdown messages.
    pub fn markdown_text_view_style(&self) -> TextViewStyle {
        let code_px = self.typo.code_size.max(MIN_CODE_DIP);
        let heading_base_px = self.typo.prose_size.max(MIN_FONT_SIZE_DIP);
        let table_px = self.typo.ui_sm_size.max(MIN_CARD_TITLE_DIP);

        let mut code_block = StyleRefinement::default()
            .bg(self.inset)
            .border_1()
            .border_color(self.line)
            .p(px(12.))
            .text_size(px(code_px));
        code_block.corner_radii.top_left = Some(self.r_lg.into());
        code_block.corner_radii.top_right = Some(self.r_lg.into());
        code_block.corner_radii.bottom_left = Some(self.r_lg.into());
        code_block.corner_radii.bottom_right = Some(self.r_lg.into());

        let mut table = StyleRefinement::default();
        table.overflow.x = Some(gpui::Overflow::Scroll);
        let table_head = StyleRefinement::default().text_size(px(table_px));
        let table_cell = StyleRefinement::default().text_size(px(table_px));

        let mut style = TextViewStyle::default()
            .paragraph_gap(rems(0.65))
            .heading_font_size(move |level, _base| {
                let scale = match level {
                    1 => 1.65,
                    2 => 1.35,
                    3 => 1.15,
                    4 => 1.05,
                    _ => 1.0,
                };
                px((heading_base_px * scale).max(MIN_FONT_SIZE_DIP))
            })
            .code_block(code_block)
            .table(table)
            .table_head(table_head)
            .table_cell(table_cell)
            .inline_code(HighlightStyle {
                color: Some(self.accent_fg),
                background_color: Some(self.accent),
                ..Default::default()
            });
        style.heading_base_font_size = px(heading_base_px);
        style.highlight_theme = match self.mode {
            ThemeMode::Dark => HighlightTheme::default_dark(),
            ThemeMode::Light => HighlightTheme::default_light(),
        };
        style.is_dark = self.mode == ThemeMode::Dark;
        style
    }

    /// Builds a compact workbench [`TextViewStyle`] for read-only right-panel code previews
    /// highlighted by `gpui-component`'s lightweight `syntect` backend (`V3-17`).
    pub fn code_preview_text_view_style(&self) -> TextViewStyle {
        let code_px = self.typo.code_size.max(MIN_CODE_DIP);
        let heading_base_px = self.typo.ui_sm_size.max(MIN_FONT_SIZE_DIP);
        let table_px = self.typo.ui_sm_size.max(MIN_CARD_TITLE_DIP);

        let mut code_block = StyleRefinement::default()
            .bg(self.inset)
            .p(px(10.))
            .text_size(px(code_px));
        code_block.corner_radii.top_left = Some(self.r_md.into());
        code_block.corner_radii.top_right = Some(self.r_md.into());
        code_block.corner_radii.bottom_left = Some(self.r_md.into());
        code_block.corner_radii.bottom_right = Some(self.r_md.into());

        let table_head = StyleRefinement::default().text_size(px(table_px));
        let table_cell = StyleRefinement::default().text_size(px(table_px));

        let mut style = TextViewStyle::default()
            .paragraph_gap(rems(0.25))
            .heading_font_size(move |level, _base| {
                let scale = match level {
                    1 => 1.5,
                    2 => 1.25,
                    3 => 1.1,
                    _ => 1.0,
                };
                px((heading_base_px * scale).max(MIN_FONT_SIZE_DIP))
            })
            .code_block(code_block)
            .table_head(table_head)
            .table_cell(table_cell)
            .inline_code(HighlightStyle {
                color: Some(self.accent_fg),
                background_color: Some(self.accent),
                ..Default::default()
            });
        style.heading_base_font_size = px(heading_base_px);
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
    pub(crate) last_persisted: Option<ThemeMode>,
    pub last_persist_error: Option<String>,
}

impl Global for ThemePreferenceState {}

/// Shared global UI & engine preferences (`App` global) synchronized across main/settings windows
/// and persisted next to `theme-preference.txt` (`V4-27`).
/// Safe, explicit retry target attached to a persistent contextual error banner (`005` / F3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContextualRetryKind {
    RefreshModels(HarnessKind),
    RefreshRemoteHost(String),
    RefreshGit,
    RetryPersistPrefs,
}

/// Persistent in-place error banner that is NEVER overwritten by ordinary copy/success toasts (`005` / F3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContextualError {
    pub scope: String,
    pub operation: String,
    pub message: String,
    pub preserved_note: Option<String>,
    pub retry_kind: Option<ContextualRetryKind>,
}

#[derive(Debug, Clone)]
pub struct UiPreferencesState {
    pub prefs: UiPreferences,
    pub persistence_path: Option<PathBuf>,
    startup_codex_env: Option<OsString>,
    startup_pi_env: Option<OsString>,
    startup_agy_env: Option<OsString>,
    pub last_persist_error: Option<String>,
}

impl Global for UiPreferencesState {}

impl UiPreferencesState {
    fn startup_env_for(&self, harness: HarnessKind) -> Option<&OsString> {
        match harness {
            HarnessKind::Codex => self.startup_codex_env.as_ref(),
            HarnessKind::Pi => self.startup_pi_env.as_ref(),
            HarnessKind::Agy => self.startup_agy_env.as_ref(),
        }
    }
}

/// Resolves the theme preference file path adjacent to the active SQLite database path.
pub fn theme_preference_path_for_db(db_path: &Path) -> PathBuf {
    match db_path.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir.join(THEME_PREFERENCE_FILE),
        _ => PathBuf::from(THEME_PREFERENCE_FILE),
    }
}

/// Resolves the UI preferences file path adjacent to `theme-preference.txt`.
pub fn ui_preferences_path_for_theme_path(theme_path: &Path) -> PathBuf {
    match theme_path.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir.join(UI_PREFERENCES_FILE),
        _ => PathBuf::from(UI_PREFERENCES_FILE),
    }
}

/// Reads the persisted [`ThemeMode`] from disk, returning `None` when missing or unreadable.
pub fn load_persisted_theme_mode(path: Option<&Path>) -> Option<ThemeMode> {
    let path = path?;
    let raw = std::fs::read_to_string(path).ok()?;
    ThemeMode::from_cli_str(&raw)
}

/// Reads persisted [`UiPreferences`] from disk, returning `None` when missing or unreadable.
pub fn load_persisted_ui_preferences(path: Option<&Path>) -> Option<UiPreferences> {
    let path = path?;
    let raw = std::fs::read_to_string(path).ok()?;
    Some(UiPreferences::from_conf_str(&raw))
}

fn write_atomic_text_file(path: &Path, payload: &str) -> std::io::Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    let tmp_path = path.with_extension("tmp");
    if std::fs::write(&tmp_path, payload).is_ok()
        && std::fs::rename(&tmp_path, path).is_ok()
    {
        return Ok(());
    }
    let _ = std::fs::remove_file(&tmp_path);
    std::fs::write(path, payload)
}

/// Persists `mode` synchronously to `path` via write-and-rename (creating parent dirs if needed).
pub fn persist_theme_mode_to_path(path: &Path, mode: ThemeMode) -> std::io::Result<()> {
    let payload = match mode {
        ThemeMode::Dark => "dark\n",
        ThemeMode::Light => "light\n",
    };
    write_atomic_text_file(path, payload)
}

/// Persists `prefs` synchronously to `path` via write-and-rename.
pub fn persist_ui_preferences_to_path(path: &Path, prefs: &UiPreferences) -> std::io::Result<()> {
    let payload = prefs.to_conf_string();
    write_atomic_text_file(path, &payload)
}

const fn harness_env_var_name(harness: HarnessKind) -> &'static str {
    match harness {
        HarnessKind::Codex => "WORKBENCH_CODEX_PATH",
        HarnessKind::Pi => "WORKBENCH_PI_PATH",
        HarnessKind::Agy => "WORKBENCH_AGY_PATH",
    }
}

fn sync_harness_env_override(
    harness: HarnessKind,
    custom_path: Option<&str>,
    startup_env: Option<&OsString>,
) {
    let key = harness_env_var_name(harness);
    match custom_path.map(str::trim).filter(|p| !p.is_empty()) {
        Some(path) => {
            // SAFETY: called only on startup before spawning CoreRuntime or on the UI thread when
            // the user explicitly saves/resets a custom harness path for subsequent task spawns.
            unsafe {
                std::env::set_var(key, path);
            }
        }
        None => {
            // SAFETY: restores the original process startup env var (or clears our prior override).
            unsafe {
                match startup_env {
                    Some(orig) if !orig.is_empty() => std::env::set_var(key, orig),
                    _ => std::env::remove_var(key),
                }
            }
        }
    }
}

/// Initializes the global [`ThemePreferenceState`] and [`UiPreferencesState`] at startup
/// without rewriting unchanged files.
pub fn init_theme_preference(
    initial_mode: ThemeMode,
    persistence_path: Option<PathBuf>,
    cx: &mut App,
) {
    let loaded = load_persisted_theme_mode(persistence_path.as_deref());
    let ui_pref_path = persistence_path
        .as_deref()
        .map(ui_preferences_path_for_theme_path);
    let ui_prefs = load_persisted_ui_preferences(ui_pref_path.as_deref()).unwrap_or_default();

    let startup_codex_env = std::env::var_os("WORKBENCH_CODEX_PATH").filter(|v| !v.is_empty());
    let startup_pi_env = std::env::var_os("WORKBENCH_PI_PATH").filter(|v| !v.is_empty());
    let startup_agy_env = std::env::var_os("WORKBENCH_AGY_PATH").filter(|v| !v.is_empty());

    // Apply persisted custom binary overrides only when the parent environment did not already pin one.
    if startup_codex_env.is_none() && let Some(ref p) = ui_prefs.codex_path {
        sync_harness_env_override(HarnessKind::Codex, Some(p), None);
    }
    if startup_pi_env.is_none() && let Some(ref p) = ui_prefs.pi_path {
        sync_harness_env_override(HarnessKind::Pi, Some(p), None);
    }
    if startup_agy_env.is_none() && let Some(ref p) = ui_prefs.agy_path {
        sync_harness_env_override(HarnessKind::Agy, Some(p), None);
    }

    set_reduce_motion_preference(ui_prefs.motion.to_gpui_base(), cx);

    cx.set_global(ThemePreferenceState {
        mode: initial_mode,
        persistence_path,
        last_persisted: loaded.or(Some(initial_mode)),
        last_persist_error: None,
    });
    cx.set_global(UiPreferencesState {
        prefs: ui_prefs,
        persistence_path: ui_pref_path,
        startup_codex_env,
        startup_pi_env,
        startup_agy_env,
        last_persist_error: None,
    });
}

/// Returns `(has_persistence_path, last_persist_error)` for truthful Settings status (`005` / E6).
pub fn ui_preferences_persist_status(cx: &App) -> (bool, Option<String>) {
    cx.try_global::<UiPreferencesState>()
        .map(|s| (s.persistence_path.is_some(), s.last_persist_error.clone()))
        .unwrap_or((false, None))
}

/// Returns combined `(has_any_persistence_path, combined_error)` covering BOTH theme mode
/// persistence (`theme-preference.txt`) and UI preferences (`ui-preferences.json`) (`005` / E6).
pub fn combined_preferences_persist_status(cx: &App) -> (bool, Option<String>) {
    let (has_ui, ui_err) = ui_preferences_persist_status(cx);
    let (has_theme, theme_err) = cx
        .try_global::<ThemePreferenceState>()
        .map(|s| (s.persistence_path.is_some(), s.last_persist_error.clone()))
        .unwrap_or((false, None));
    let combined_err = match (theme_err, ui_err) {
        (Some(t), Some(u)) => Some(format!("{t}；{u}")),
        (Some(t), None) => Some(t),
        (None, Some(u)) => Some(u),
        (None, None) => None,
    };
    (has_ui || has_theme, combined_err)
}

/// Retries persisting current theme mode to disk and updates `ThemePreferenceState::last_persist_error` (`005` / E6).
pub fn retry_persist_theme_preference(cx: &mut App) -> Result<(), String> {
    let Some((path, mode)) = cx
        .try_global::<ThemePreferenceState>()
        .and_then(|s| s.persistence_path.clone().map(|p| (p, s.mode)))
    else {
        return Ok(());
    };
    match persist_theme_mode_to_path(&path, mode) {
        Ok(()) => {
            if cx.has_global::<ThemePreferenceState>() {
                let st = cx.global_mut::<ThemePreferenceState>();
                st.last_persisted = Some(mode);
                st.last_persist_error = None;
            }
            rebuild_theme_and_refresh_windows(cx);
            Ok(())
        }
        Err(err) => {
            let msg = format!("写入主题偏好失败：{err}");
            if cx.has_global::<ThemePreferenceState>() {
                cx.global_mut::<ThemePreferenceState>().last_persist_error = Some(msg.clone());
            }
            rebuild_theme_and_refresh_windows(cx);
            Err(msg)
        }
    }
}

/// Retries persisting both failed theme mode and UI preferences to disk (`005` / E6).
pub fn retry_all_preferences_persistence(cx: &mut App) -> Result<(), String> {
    let theme_res = retry_persist_theme_preference(cx);
    let ui_res = retry_persist_ui_preferences(cx);
    match (theme_res, ui_res) {
        (Ok(()), Ok(())) => Ok(()),
        (Err(t), Err(u)) => Err(format!("{t}；{u}")),
        (Err(t), Ok(())) => Err(t),
        (Ok(()), Err(u)) => Err(u),
    }
}

/// Retries persisting current UI preferences to disk and updates `last_persist_error` (`005` / E6).
pub fn retry_persist_ui_preferences(cx: &mut App) -> Result<(), String> {
    let Some((path, prefs)) = cx
        .try_global::<UiPreferencesState>()
        .and_then(|s| s.persistence_path.clone().map(|p| (p, s.prefs.clone())))
    else {
        return Ok(());
    };
    match persist_ui_preferences_to_path(&path, &prefs) {
        Ok(()) => {
            if cx.has_global::<UiPreferencesState>() {
                cx.global_mut::<UiPreferencesState>().last_persist_error = None;
            }
            rebuild_theme_and_refresh_windows(cx);
            Ok(())
        }
        Err(err) => {
            let msg = format!("写入偏好文件失败：{err}");
            if cx.has_global::<UiPreferencesState>() {
                cx.global_mut::<UiPreferencesState>().last_persist_error = Some(msg.clone());
            }
            rebuild_theme_and_refresh_windows(cx);
            Err(msg)
        }
    }
}

/// Returns a snapshot of the authoritative shared [`UiPreferences`].
pub fn current_ui_preferences(cx: &App) -> UiPreferences {
    cx.try_global::<UiPreferencesState>()
        .map(|s| s.prefs.clone())
        .unwrap_or_default()
}

fn update_ui_preferences(cx: &mut App, mutate: impl FnOnce(&mut UiPreferences, &mut App)) {
    let mut prefs = current_ui_preferences(cx);
    mutate(&mut prefs, cx);
    let persist_path = if cx.has_global::<UiPreferencesState>() {
        let state = cx.global_mut::<UiPreferencesState>();
        state.prefs = prefs.clone();
        state.persistence_path.clone()
    } else {
        cx.set_global(UiPreferencesState {
            prefs: prefs.clone(),
            persistence_path: None,
            startup_codex_env: std::env::var_os("WORKBENCH_CODEX_PATH").filter(|v| !v.is_empty()),
            startup_pi_env: std::env::var_os("WORKBENCH_PI_PATH").filter(|v| !v.is_empty()),
            startup_agy_env: std::env::var_os("WORKBENCH_AGY_PATH").filter(|v| !v.is_empty()),
            last_persist_error: None,
        });
        None
    };
    if let Some(path) = persist_path {
        let write_err = persist_ui_preferences_to_path(&path, &prefs)
            .err()
            .map(|e| format!("已应用到当前会话，但写入磁盘失败：{e}"));
        if cx.has_global::<UiPreferencesState>() {
            cx.global_mut::<UiPreferencesState>().last_persist_error = write_err;
        }
    }
    rebuild_theme_and_refresh_windows(cx);
}

pub fn set_prose_font_size(size: ProseFontSize, cx: &mut App) {
    update_ui_preferences(cx, |prefs, _| {
        prefs.prose_size = size;
        prefs.prose_size_px_x10 = None;
    });
}

pub fn set_code_font_size(size: CodeFontSize, cx: &mut App) {
    update_ui_preferences(cx, |prefs, _| {
        prefs.code_size = size;
        prefs.code_size_px_x10 = None;
    });
}

pub fn set_prose_font_size_px(px_val: f32, cx: &mut App) {
    update_ui_preferences(cx, |prefs, _| {
        prefs.set_prose_size_px(px_val);
    });
}

pub fn set_code_font_size_px(px_val: f32, cx: &mut App) {
    update_ui_preferences(cx, |prefs, _| {
        prefs.set_code_size_px(px_val);
    });
}

pub fn set_default_approval_mode_preference(mode: DefaultApprovalMode, cx: &mut App) -> bool {
    update_ui_preferences_if_changed(cx, |prefs| prefs.set_default_approval_mode(mode))
}

pub fn set_ui_density(density: UiDensity, cx: &mut App) {
    update_ui_preferences(cx, |prefs, _| prefs.density = density);
}

pub fn set_humorous_process_copy(enabled: bool, cx: &mut App) {
    update_ui_preferences(cx, |prefs, _| prefs.humorous_process_copy = enabled);
}

pub fn set_watchdog_prefs(config: &WatchdogConfig, cx: &mut App) -> bool {
    update_ui_preferences_if_changed(cx, |prefs| {
        if prefs.watchdog_config() == *config {
            return false;
        }
        prefs.watchdog_timeout_secs = config.timeout_secs;
        prefs.watchdog_auto_wake_parent = config.auto_wake_parent;
        prefs.watchdog_judge_harness = config.judge.as_ref().map(|j| j.harness.code().to_owned());
        prefs.watchdog_judge_model = config.judge.as_ref().and_then(|j| j.model_id.clone());
        true
    })
}

pub fn set_auto_check_updates(enabled: bool, cx: &mut App) {
    update_ui_preferences(cx, |prefs, _| prefs.auto_check_updates = enabled);
}

pub fn set_motion_preference(motion: MotionPreference, cx: &mut App) {
    update_ui_preferences(cx, |prefs, cx| {
        prefs.motion = motion;
        set_reduce_motion_preference(motion.to_gpui_base(), cx);
    });
}

/// Toggles reduced motion explicitly from keyboard/command-palette actions (`V4-07`/`V4-09`).
/// Returns the new effective `cx.reduce_motion()` value.
pub fn toggle_reduce_motion_preference(cx: &mut App) -> bool {
    let next = if cx.reduce_motion() {
        MotionPreference::Allow
    } else {
        MotionPreference::Reduce
    };
    set_motion_preference(next, cx);
    cx.reduce_motion()
}

/// Synchronizes `gpui_base` system reduced-motion state (via Windows `SPI_GETCLIENTAREAANIMATION`)
/// whenever the active preference is [`MotionPreference::System`], rebuilding `GpuiTheme` and
/// refreshing all open windows if the effective state changed (`V4-09`).
pub fn sync_system_reduce_motion(cx: &mut App) -> bool {
    if current_ui_preferences(cx).motion != MotionPreference::System {
        return false;
    }
    apply_system_reduce_motion(cx);
    let effective = cx.reduce_motion();
    let changed = cx
        .try_global::<GpuiTheme>()
        .is_none_or(|t| t.reduce_motion != effective);
    if changed {
        rebuild_theme_and_refresh_windows(cx);
    }
    changed
}

pub fn set_default_harness_preference(harness: HarnessKind, cx: &mut App) {
    update_ui_preferences(cx, |prefs, _| {
        prefs.default_harness = harness;
    });
}

fn update_ui_preferences_if_changed(
    cx: &mut App,
    mutate: impl FnOnce(&mut UiPreferences) -> bool,
) -> bool {
    let mut prefs = current_ui_preferences(cx);
    if !mutate(&mut prefs) {
        return false;
    }
    let persist_path = if cx.has_global::<UiPreferencesState>() {
        let state = cx.global_mut::<UiPreferencesState>();
        state.prefs = prefs.clone();
        state.persistence_path.clone()
    } else {
        cx.set_global(UiPreferencesState {
            prefs: prefs.clone(),
            persistence_path: None,
            startup_codex_env: std::env::var_os("WORKBENCH_CODEX_PATH").filter(|v| !v.is_empty()),
            startup_pi_env: std::env::var_os("WORKBENCH_PI_PATH").filter(|v| !v.is_empty()),
            startup_agy_env: std::env::var_os("WORKBENCH_AGY_PATH").filter(|v| !v.is_empty()),
            last_persist_error: None,
        });
        None
    };
    if let Some(path) = persist_path {
        let write_err = persist_ui_preferences_to_path(&path, &prefs)
            .err()
            .map(|e| format!("已应用到当前会话，但写入磁盘失败：{e}"));
        if cx.has_global::<UiPreferencesState>() {
            cx.global_mut::<UiPreferencesState>().last_persist_error = write_err;
        }
    }
    cx.refresh_windows();
    true
}

pub fn set_new_session_model_policy(policy: NewSessionModelPolicy, cx: &mut App) {
    update_ui_preferences_if_changed(cx, |prefs| {
        if prefs.new_session_model_policy == policy {
            false
        } else {
            prefs.new_session_model_policy = policy;
            true
        }
    });
}

pub fn set_manual_default_model_preference(
    harness: HarnessKind,
    model_id: Option<String>,
    cx: &mut App,
) -> Option<String> {
    let cleaned = model_id
        .map(|m| sanitize_single_line(&m))
        .filter(|m| !m.is_empty());
    let result = cleaned.clone();
    update_ui_preferences_if_changed(cx, |prefs| {
        if prefs.manual_default_model(harness) == cleaned.as_deref() {
            false
        } else {
            prefs.set_manual_default_model(harness, cleaned);
            true
        }
    });
    result
}

pub fn record_last_used_model_preference(
    harness: HarnessKind,
    model_id: String,
    cx: &mut App,
) -> bool {
    let cleaned = sanitize_single_line(&model_id);
    if cleaned.is_empty() {
        return false;
    }
    update_ui_preferences_if_changed(cx, |prefs| {
        prefs.set_last_used_model(harness, Some(cleaned))
    })
}

pub fn set_default_thinking_level_preference(
    harness: HarnessKind,
    level: Option<ThinkingLevel>,
    cx: &mut App,
) -> Option<ThinkingLevel> {
    update_ui_preferences_if_changed(cx, |prefs| {
        prefs.set_default_thinking_level(harness, level)
    });
    level
}

/// Persists the last safe new-session permission/execution mode used when starting a new session
/// on `harness` (`WO-017`). Unsafe modes (such as `agy`'s `auto`) are rejected without mutating
/// persisted preferences.
pub fn record_last_new_session_mode_preference(
    harness: HarnessKind,
    mode_id: String,
    cx: &mut App,
) -> bool {
    let Some(cleaned) = sanitize_new_session_mode(harness, &mode_id) else {
        return false;
    };
    update_ui_preferences_if_changed(cx, |prefs| {
        prefs.set_last_new_session_mode(harness, Some(cleaned))
    })
}

/// Persists the user's preferred centered conversation width (`None` resets to default `720` DIP).
pub fn set_main_content_width_preference(width: Option<f32>, cx: &mut App) -> bool {
    update_ui_preferences_if_changed(cx, |prefs| prefs.set_main_content_width_dip(width))
}

/// Persists the user's preferred left sidebar width (`None` resets to responsive default).
pub fn set_sidebar_width_preference(width: Option<f32>, cx: &mut App) -> bool {
    update_ui_preferences_if_changed(cx, |prefs| prefs.set_sidebar_width_dip(width))
}

/// Toggles pinned state for `key` (`local:<id>` / `remote:<host_id>:<id>`) and persists immediately (`WO-018`).
pub fn toggle_pinned_thread_preference(key: String, cx: &mut App) -> bool {
    let mut now_pinned = false;
    update_ui_preferences_if_changed(cx, |prefs| {
        let cleaned = sanitize_single_line(&key);
        if cleaned.is_empty() {
            return false;
        }
        now_pinned = prefs.toggle_thread_pinned(cleaned);
        true
    });
    now_pinned
}

/// Sets pinned state for `key` and persists immediately (`WO-018`).
#[allow(dead_code)]
pub fn set_pinned_thread_preference(key: String, pinned: bool, cx: &mut App) -> bool {
    update_ui_preferences_if_changed(cx, |prefs| prefs.set_thread_pinned(key, pinned))
}

/// Toggles detached state for child session `key` (`local:<id>` / `remote:<host_id>:<id>`) and persists immediately (`WO-018`).
pub fn toggle_detached_thread_preference(key: String, cx: &mut App) -> bool {
    let mut now_detached = false;
    update_ui_preferences_if_changed(cx, |prefs| {
        let cleaned = sanitize_single_line(&key);
        if cleaned.is_empty() {
            return false;
        }
        now_detached = prefs.toggle_thread_detached(cleaned);
        true
    });
    now_detached
}

/// Sets detached state for child session `key` and persists immediately (`WO-018`).
#[allow(dead_code)]
pub fn set_detached_thread_preference(key: String, detached: bool, cx: &mut App) -> bool {
    update_ui_preferences_if_changed(cx, |prefs| prefs.set_thread_detached(key, detached))
}

/// Hides or unhides a local workspace ID from the sidebar workspace list and persists immediately (`WO-018`).
pub fn set_hidden_workspace_preference(workspace_id: String, hidden: bool, cx: &mut App) -> bool {
    update_ui_preferences_if_changed(cx, |prefs| {
        prefs.set_workspace_hidden(workspace_id, hidden)
    })
}

/// Marks a local or remote thread key as unread with `outcome` and persists immediately (`WO-029`).
pub fn set_thread_unread_preference(key: String, outcome: TurnOutcome, cx: &mut App) -> bool {
    update_ui_preferences_if_changed(cx, |prefs| prefs.set_thread_unread(key, outcome))
}

/// Clears the unread mark for `key` and persists immediately (`WO-029`).
pub fn clear_thread_unread_preference(key: &str, cx: &mut App) -> bool {
    update_ui_preferences_if_changed(cx, |prefs| prefs.clear_thread_unread(key))
}

/// Batch-clears unread marks for `keys` in a single atomic disk write (`WO-029`), returning removed count.
pub fn clear_threads_unread_preference(keys: &[String], cx: &mut App) -> usize {
    let mut removed = 0;
    update_ui_preferences_if_changed(cx, |prefs| {
        removed = prefs.clear_threads_unread(keys);
        removed > 0
    });
    removed
}

/// Batch-clears all unread marks matching `prefix` in a single atomic write (`WO-029`).
pub fn clear_unread_prefix_preference(prefix: &str, cx: &mut App) -> usize {
    let mut removed = 0;
    update_ui_preferences_if_changed(cx, |prefs| {
        removed = prefs.clear_unread_prefix(prefix);
        removed > 0
    });
    removed
}

/// Persists the active session navigation mode (`Sidebar` vs `Tabs`, `WO-026`).
pub fn set_session_nav_mode_preference(mode: SessionNavMode, cx: &mut App) -> bool {
    update_ui_preferences_if_changed(cx, |prefs| prefs.set_session_nav_mode(mode))
}

/// Opens (adds if missing) `key` in `session_tabs` and persists immediately (`WO-026`).
pub fn open_session_tab_preference(
    key: String,
    insert_after: Option<&str>,
    cx: &mut App,
) -> bool {
    update_ui_preferences_if_changed(cx, |prefs| prefs.open_session_tab(key, insert_after))
}

/// Closes `key` from `session_tabs` and persists immediately (`WO-026`), returning prior index.
pub fn close_session_tab_preference(key: &str, cx: &mut App) -> Option<usize> {
    let mut pos = None;
    update_ui_preferences_if_changed(cx, |prefs| {
        pos = prefs.close_session_tab(key);
        pos.is_some()
    });
    pos
}

/// Batch-closes `keys` from `session_tabs` in one atomic write (`WO-026`).
pub fn close_session_tabs_preference(keys: &[String], cx: &mut App) -> Vec<(String, usize)> {
    let mut removed = Vec::new();
    update_ui_preferences_if_changed(cx, |prefs| {
        removed = prefs.close_session_tabs(keys);
        !removed.is_empty()
    });
    removed
}

/// Sets or clears `session_tab_active` and persists immediately (`WO-026`).
pub fn set_session_tab_active_preference(key: Option<String>, cx: &mut App) -> bool {
    update_ui_preferences_if_changed(cx, |prefs| prefs.set_session_tab_active(key))
}

/// Replaces `from` with `to` in `session_tabs` and persists immediately (`WO-026`).
pub fn replace_session_tab_preference(from: &str, to: String, cx: &mut App) -> bool {
    update_ui_preferences_if_changed(cx, |prefs| prefs.replace_session_tab(from, to))
}

/// Retains only session tabs satisfying `keep` in one atomic write (`WO-026`), returning removed count.
pub fn retain_session_tabs_preference(
    keep: impl Fn(&str) -> bool,
    cx: &mut App,
) -> usize {
    let mut removed = 0;
    update_ui_preferences_if_changed(cx, |prefs| {
        removed = prefs.retain_session_tabs(&keep);
        removed > 0
    });
    removed
}

/// Atomically reconciles persisted session tabs & active tab key (`WO-026` / `R-031`).
pub fn reconcile_session_tabs_preference(
    reconcile: impl FnOnce(&mut UiPreferences) -> bool,
    cx: &mut App,
) -> bool {
    update_ui_preferences_if_changed(cx, reconcile)
}

/// Seeds `session_tabs` in one atomic write when empty (`WO-026`).
pub fn seed_session_tabs_preference(
    keys: Vec<String>,
    active: Option<String>,
    cx: &mut App,
) -> bool {
    update_ui_preferences_if_changed(cx, |prefs| {
        let mut changed = false;
        for key in keys {
            if prefs.open_session_tab(key, None) {
                changed = true;
            }
        }
        if prefs.set_session_tab_active(active) {
            changed = true;
        }
        changed
    })
}

/// Hydrates per-harness defaults from Core SQLite `app_preferences` only when local UI
/// preferences have no model/thinking defaults configured yet (`WO-012`).
pub fn hydrate_harness_defaults_if_unset(
    defaults: &BTreeMap<HarnessKind, HarnessDefaultConfig>,
    cx: &mut App,
) -> bool {
    if defaults.is_empty() {
        return false;
    }
    update_ui_preferences_if_changed(cx, |prefs| {
        if !prefs.manual_default_models.is_empty()
            || !prefs.last_used_models.is_empty()
            || !prefs.default_thinking_levels.is_empty()
        {
            return false;
        }
        let mut changed = false;
        let mut has_any_model = false;
        for (&harness, cfg) in defaults {
            let clean = cfg.clone().normalized();
            if let Some(model_id) = clean.model_id {
                prefs.set_manual_default_model(harness, Some(model_id));
                has_any_model = true;
                changed = true;
            }
            if let Some(level) = clean.thinking_level
                && prefs.set_default_thinking_level(harness, Some(level))
            {
                changed = true;
            }
        }
        if has_any_model {
            prefs.new_session_model_policy = NewSessionModelPolicy::Manual;
        }
        changed
    })
}

/// Validates, applies, and persists an optional custom binary path for `harness`.
///
/// Passing `None` or whitespace clears the override and restores automatic discovery.
pub fn set_harness_binary_override(
    harness: HarnessKind,
    raw_path: Option<String>,
    cx: &mut App,
) -> Result<Option<String>, String> {
    let cleaned = raw_path
        .map(|s| s.trim().trim_matches('"').trim().to_string())
        .filter(|s| !s.is_empty());
    if let Some(ref p) = cleaned {
        let candidate = Path::new(p);
        if !workbench_core::process::discovery::executable_file(candidate) {
            return Err(format!(
                "{} 自定义路径不存在或不是可执行文件：{p}",
                harness.label()
            ));
        }
    }
    let startup_env = cx
        .try_global::<UiPreferencesState>()
        .and_then(|s| s.startup_env_for(harness).cloned());
    sync_harness_env_override(harness, cleaned.as_deref(), startup_env.as_ref());
    let result = cleaned.clone();
    update_ui_preferences(cx, |prefs, _| {
        prefs.set_custom_binary_path(harness, cleaned);
    });
    Ok(result)
}

/// Persists a full `BiliConfig` update without touching any process-global environment variables (`WO-022`).
#[allow(dead_code)]
pub fn set_bili_config_preference(config: BiliConfig, cx: &mut App) -> bool {
    update_ui_preferences_if_changed(cx, |prefs| prefs.set_bili_config(config))
}

/// Toggles global `bili` context offloading in `ui-preferences.conf` (`WO-022`).
#[allow(dead_code)]
pub fn set_bili_enabled_preference(enabled: bool, cx: &mut App) -> bool {
    update_ui_preferences_if_changed(cx, |prefs| prefs.set_bili_enabled(enabled))
}

/// Persists the `bili` run mode (`Managed` / `External`) in `ui-preferences.conf` (`WO-022`).
#[allow(dead_code)]
pub fn set_bili_mode_preference(mode: BiliRunMode, cx: &mut App) -> bool {
    update_ui_preferences_if_changed(cx, |prefs| prefs.set_bili_mode(mode))
}

/// Persists per-harness `bili` opt-in state in `ui-preferences.conf` (`WO-022`).
#[allow(dead_code)]
pub fn set_bili_harness_enabled_preference(
    harness: HarnessKind,
    enabled: bool,
    cx: &mut App,
) -> bool {
    update_ui_preferences_if_changed(cx, |prefs| {
        prefs.set_bili_harness_enabled(harness, enabled)
    })
}

/// Validates and persists an optional custom `bili` executable path without mutating process env (`WO-022`).
#[allow(dead_code)]
pub fn set_bili_binary_override_preference(
    raw_path: Option<String>,
    cx: &mut App,
) -> Result<Option<PathBuf>, String> {
    let cleaned = raw_path
        .map(|s| s.trim().trim_matches('"').trim().to_string())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    if let Some(ref candidate) = cleaned
        && !workbench_core::process::discovery::executable_file(candidate)
    {
        return Err(format!(
            "bili 自定义路径不存在或不是可执行文件：{}",
            candidate.display()
        ));
    }
    let result = cleaned.clone();
    update_ui_preferences(cx, |prefs, _| {
        prefs.set_bili_binary_override(cleaned);
    });
    Ok(result)
}

fn rebuild_theme_and_refresh_windows(cx: &mut App) {
    let mode = current_theme_mode(cx);
    apply_theme_mode_with_persist(mode, false, cx);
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
        && (state.last_persisted != Some(mode) || state.last_persist_error.is_some())
        && let Some(path) = state.persistence_path.clone()
    {
        match persist_theme_mode_to_path(&path, mode) {
            Ok(()) => {
                state.last_persisted = Some(mode);
                state.last_persist_error = None;
            }
            Err(err) => {
                state.last_persist_error = Some(format!("写入主题偏好失败：{err}"));
            }
        }
    }
}

fn sync_shared_theme_preference(mode: ThemeMode, persist: bool, cx: &mut App) {
    if !cx.has_global::<ThemePreferenceState>() {
        cx.set_global(ThemePreferenceState {
            mode,
            persistence_path: None,
            last_persisted: None,
            last_persist_error: None,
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
    apply_theme_mode_with_persist(mode, persist, cx);
}

fn apply_theme_mode_with_persist(mode: ThemeMode, persist: bool, cx: &mut App) {
    sync_shared_theme_preference(mode, persist, cx);

    let fonts = cx
        .try_global::<GpuiTheme>()
        .map(|t| t.fonts.clone())
        .unwrap_or_else(|| FontConfig::detect(cx));
    let prefs = current_ui_preferences(cx);
    let reduce_motion = cx.reduce_motion();
    let gpui_theme = GpuiTheme::with_preferences(mode, fonts, &prefs, reduce_motion);
    let selection = match mode {
        ThemeMode::Light => gpui_theme.brand.opacity(0.22),
        ThemeMode::Dark => gpui_theme.brand.opacity(0.32),
    };
    let overlay = gpui_theme.scrim;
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
        // Root paints this token behind the shell. A solid fill here masks DWM.
        comp.colors.background = if crate::window::mica_enabled() {
            Hsla::transparent_black()
        } else {
            synced_theme.bg
        };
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
        comp.colors.link_hover = synced_theme.brand_hover;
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
        comp.font_size = px(synced_theme.typo.ui_size);
        comp.mono_font_family = synced_theme.fonts.mono_font.family.clone();
        comp.mono_font_size = px(synced_theme.typo.code_size);
        comp.radius = synced_theme.r_control;
        comp.radius_lg = synced_theme.r_shell;
        comp.highlight_theme = highlight_theme;
    });
    cx.refresh_windows();
}

/// Semantic tone for lightweight non-blocking Toast notifications (`V4-08`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToastTone {
    Info,
    Success,
    #[allow(dead_code)]
    Warning,
    Error,
}

impl ToastTone {
    pub const fn icon(self) -> IconName {
        match self {
            Self::Info => IconName::Info,
            Self::Success => IconName::CircleCheck,
            Self::Warning => IconName::CircleAlert,
            Self::Error => IconName::CircleX,
        }
    }

    pub const fn priority(self) -> SignalPriority {
        match self {
            Self::Info => SignalPriority::Idle,
            Self::Success => SignalPriority::Success,
            Self::Warning => SignalPriority::Pending,
            Self::Error => SignalPriority::Error,
        }
    }
}

/// Single active non-blocking Toast message (`V4-08`: at most 1 visible at a time).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToastItem {
    pub id: u64,
    pub tone: ToastTone,
    pub message: String,
    pub action_label: Option<String>,
    pub created_at: Instant,
    pub duration: Duration,
}

/// Pure, deterministic state machine governing at most 1 active Toast (`V4-08`).
#[derive(Debug, Clone, Default)]
pub struct ToastController {
    next_id: u64,
    current: Option<ToastItem>,
}

impl ToastController {
    pub fn show(&mut self, tone: ToastTone, message: impl Into<String>) -> u64 {
        self.show_with_duration(tone, message, TOAST_DEFAULT_DURATION)
    }

    pub fn show_with_action(
        &mut self,
        tone: ToastTone,
        message: impl Into<String>,
        action_label: impl Into<String>,
    ) -> u64 {
        self.next_id = self.next_id.saturating_add(1);
        let id = self.next_id;
        self.current = Some(ToastItem {
            id,
            tone,
            message: message.into(),
            action_label: Some(action_label.into()),
            created_at: Instant::now(),
            duration: Duration::from_secs(5),
        });
        id
    }

    pub fn show_with_duration(
        &mut self,
        tone: ToastTone,
        message: impl Into<String>,
        duration: Duration,
    ) -> u64 {
        self.next_id = self.next_id.saturating_add(1);
        let id = self.next_id;
        self.current = Some(ToastItem {
            id,
            tone,
            message: message.into(),
            action_label: None,
            created_at: Instant::now(),
            duration,
        });
        id
    }

    pub fn current(&self) -> Option<&ToastItem> {
        self.current.as_ref()
    }

    pub fn is_visible(&self) -> bool {
        self.current.is_some()
    }

    pub fn dismiss(&mut self) -> bool {
        self.current.take().is_some()
    }

    pub fn dismiss_if_id(&mut self, id: u64) -> bool {
        if self.current.as_ref().is_some_and(|item| item.id == id) {
            self.current = None;
            true
        } else {
            false
        }
    }
}

/// Pure state machine for 1.5s inline checkmark feedback on copy/save triggers (`V4-08`).
#[derive(Debug, Clone, Default)]
pub struct InlineCheckState {
    next_seq: u64,
    active_key: Option<String>,
    active_seq: u64,
}

impl InlineCheckState {
    pub fn trigger(&mut self, key: impl Into<String>) -> u64 {
        self.next_seq = self.next_seq.saturating_add(1);
        self.active_seq = self.next_seq;
        self.active_key = Some(key.into());
        self.active_seq
    }

    pub fn active_key(&self) -> Option<&str> {
        self.active_key.as_deref()
    }

    pub fn is_active(&self, key: &str) -> bool {
        self.active_key.as_deref() == Some(key)
    }

    pub fn clear_if_seq(&mut self, seq: u64) -> bool {
        if self.active_key.is_some() && self.active_seq == seq {
            self.active_key = None;
            true
        } else {
            false
        }
    }
}

/// Registry issuing stable keyboard-navigable `FocusHandle`s for buttons and list rows (`V4-07`).
#[derive(Default)]
pub struct FocusRingRegistry {
    handles: RefCell<BTreeMap<String, FocusHandle>>,
}

impl FocusRingRegistry {
    pub fn handle(&self, key: &str, cx: &App) -> FocusHandle {
        if let Some(existing) = self.handles.borrow().get(key) {
            return existing.clone();
        }
        let handle = cx.focus_handle().tab_index(0).tab_stop(true);
        self.handles
            .borrow_mut()
            .insert(key.to_string(), handle.clone());
        handle
    }
}

/// Attaches a tab-navigable `FocusHandle` and restrained neutral outer focus ring (`V4-07`).
pub fn with_neutral_focus<T: InteractiveElement + Styled>(
    el: T,
    handle: &FocusHandle,
    theme: &GpuiTheme,
) -> T {
    let ring = theme.focus_ring_shadow();
    el.track_focus(handle)
        .focus_visible(move |s| s.shadow(vec![ring]))
}

/// Renders the single floating non-blocking Toast pill anchored cleanly at top-center (`V4-08`).
pub fn render_toast_overlay<F>(
    theme: &GpuiTheme,
    item: &ToastItem,
    id_prefix: &'static str,
    on_dismiss: F,
) -> impl IntoElement
where
    F: Fn(&gpui::ClickEvent, &mut gpui::Window, &mut App) + 'static,
{
    render_toast_overlay_with_action(
        theme,
        item,
        id_prefix,
        on_dismiss,
        None::<fn(&gpui::ClickEvent, &mut gpui::Window, &mut App)>,
    )
}

pub fn render_toast_overlay_with_action<F, A>(
    theme: &GpuiTheme,
    item: &ToastItem,
    id_prefix: &'static str,
    on_dismiss: F,
    on_action: Option<A>,
) -> impl IntoElement
where
    F: Fn(&gpui::ClickEvent, &mut gpui::Window, &mut App) + 'static,
    A: Fn(&gpui::ClickEvent, &mut gpui::Window, &mut App) + 'static,
{
    render_toast_overlay_with_action_at_top(
        theme,
        item,
        id_prefix,
        on_dismiss,
        on_action,
        TOAST_TOP_OFFSET_DEFAULT_PX,
    )
}

/// Renders the floating Toast pill with an explicit top offset in logical pixels (`WO-110`).
pub fn render_toast_overlay_with_action_at_top<F, A>(
    theme: &GpuiTheme,
    item: &ToastItem,
    id_prefix: &'static str,
    on_dismiss: F,
    on_action: Option<A>,
    top_offset_px: f32,
) -> impl IntoElement
where
    F: Fn(&gpui::ClickEvent, &mut gpui::Window, &mut App) + 'static,
    A: Fn(&gpui::ClickEvent, &mut gpui::Window, &mut App) + 'static,
{
    let sig = theme.signal(item.tone.priority());
    let icon_color = if item.tone == ToastTone::Info {
        theme.text_muted
    } else {
        sig.ink
    };
    let border_color = if item.tone == ToastTone::Info {
        theme.line_strong
    } else {
        sig.border
    };
    let press_bg = theme.press_bg();

    div()
        .id(SharedString::from(format!("{id_prefix}-toast-host")))
        .absolute()
        .top(px(top_offset_px))
        .left_0()
        .right_0()
        .flex()
        .justify_center()
        .px(px(16.))
        .child(
            div()
                .id(SharedString::from(format!("{id_prefix}-toast-pill")))
                .max_w(px(460.))
                .min_h(px(32.))
                .px(px(12.))
                .py(px(6.))
                .rounded(theme.r_control)
                .bg(theme.floating)
                .border_1()
                .border_color(border_color)
                .shadow(theme.sh_floating.clone())
                .cursor_pointer()
                .hover(|s| s.bg(theme.hover))
                .active(move |s| s.bg(press_bg))
                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                    cx.stop_propagation();
                })
                .on_click(on_dismiss)
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.))
                .child(
                    svg()
                        .path(item.tone.icon().path())
                        .size(px(14.))
                        .flex_shrink_0()
                        .text_color(icon_color),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .text_size(px(theme.typo.ui_sm_size))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.text)
                        .child(item.message.clone()),
                )
                .when_some(
                    item.action_label.clone().zip(on_action),
                    |row, (label, handler)| {
                        row.child(
                            div()
                                .id(SharedString::from(format!("{id_prefix}-toast-action")))
                                .h(px(24.))
                                .px(px(8.))
                                .rounded(theme.r_chip)
                                .bg(theme.accent_soft)
                                .border_1()
                                .border_color(theme.brand.opacity(0.35))
                                .flex()
                                .items_center()
                                .flex_shrink_0()
                                .cursor_pointer()
                                .hover(|s| s.bg(theme.hover))
                                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                    cx.stop_propagation();
                                })
                                .on_click(move |ev, window, cx| {
                                    cx.stop_propagation();
                                    handler(ev, window, cx);
                                })
                                .child(
                                    div()
                                        .text_size(px(theme.typo.caption_size))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(theme.accent_ink)
                                        .child(label),
                                ),
                        )
                    },
                )
                .child(
                    div()
                        .text_size(px(theme.typo.caption_size))
                        .text_color(theme.text_faint)
                        .flex_shrink_0()
                        .child("Esc"),
                ),
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use workbench_core::theme::MIN_CAPTION_DIP;

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_font_stacks_respect_preference_over_enumeration_order() {
        let installed = [
            "Ubuntu",
            "Noto Sans CJK SC",
            "Noto Sans Mono",
            "JetBrains Mono",
        ]
        .map(String::from);
        let (ui, _) = resolve_stack(UI_FONT_STACK, &installed, "DejaVu Sans");
        let (mono, _) = resolve_stack(MONO_FONT_STACK, &installed, "DejaVu Sans Mono");
        assert_eq!(ui.as_ref(), "Noto Sans CJK SC");
        assert_eq!(mono.as_ref(), "JetBrains Mono");
    }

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
    fn gpui_theme_exposes_v4_tokens_neutral_inline_code_and_zero_stream_fade() {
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
            let tint = Hsla::from(rgb(theme.palette.shell_tint));
            let alpha = if mode == ThemeMode::Dark { 0.42 } else { 0.45 };
            assert_eq!(
                theme.shell,
                if crate::window::mica_enabled() {
                    tint.opacity(alpha)
                } else if cfg!(target_os = "linux") && mode == ThemeMode::Dark {
                    assert_eq!(theme.shell.a, 1.);
                    tint
                } else {
                    theme.bg
                }
            );
            assert_eq!(theme.r_canvas, px(10.));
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
            "sb-theme-pref-{}-{}",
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
            "sb-theme-ephemeral-{}-{}",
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
            last_persist_error: None,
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

        // 1. Architectural radius ladder 12 / 16 / 6 / 4 DIP
        for theme in [&dark, &light] {
            assert_eq!(theme.r_shell, px(12.0));
            assert_eq!(theme.r_dock, px(16.0));
            assert_eq!(theme.r_control, px(6.0));
            assert_eq!(theme.r_chip, px(4.0));
            assert_eq!(theme.sh_xs.len(), 1);
            assert_eq!(theme.sh_floating.len(), 2);
            assert_eq!(theme.sh_dock.len(), 2);
            assert_eq!(theme.sh_overlay.len(), 2);
            assert_eq!(theme.for_composer().ink, theme.brand);
            assert!(Arc::ptr_eq(&theme.tokens, &theme.clone().tokens));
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

        assert_eq!(dark.sh_dock[1].spread_radius, px(-10.));
        assert_eq!(light.sh_dock[1].spread_radius, px(-14.));
        assert_eq!(light.sh_overlay[1].blur_radius, px(80.));
        for shadows in [
            &light.sh_xs,
            &light.sh_sm,
            &light.sh_md,
            &light.sh_floating,
            &light.sh_dock,
            &light.sh_overlay,
            &light.sh_drawer,
        ] {
            for shadow in shadows {
                assert!(!shadow.inset);
                assert_eq!(
                    shadow.color,
                    Hsla::from(rgb(0x1f1a12)).opacity(shadow.color.a)
                );
            }
        }

        // 3. gpui_component semantic foregrounds meet WCAG AA (>= 4.5:1) in both Light & Dark.
        for mode in [ThemeMode::Light, ThemeMode::Dark] {
            let p = ColorPalette::for_mode(mode);
            assert!(contrast_ratio(p.on_signal_fg(p.bad), p.bad) >= 4.5);
            assert!(contrast_ratio(p.on_signal_fg(p.good), p.good) >= 4.5);
            assert!(contrast_ratio(p.on_signal_fg(p.caution), p.caution) >= 4.5);
            assert!(contrast_ratio(p.on_signal_fg(p.signal_running), p.signal_running) >= 4.5);
        }
    }

    #[test]
    fn wo_074_humorous_process_copy_defaults_on_and_roundtrips() {
        let mut prefs = UiPreferences::default();
        assert!(prefs.humorous_process_copy);
        assert!(
            prefs
                .to_conf_string()
                .contains("humorous_process_copy=true\n")
        );
        assert!(UiPreferences::from_conf_str("density=compact\n").humorous_process_copy);

        prefs.humorous_process_copy = false;
        let conf = prefs.to_conf_string();
        assert!(conf.contains("humorous_process_copy=false\n"));
        assert!(!UiPreferences::from_conf_str(&conf).humorous_process_copy);
    }

    #[test]
    fn wo_078_auto_check_updates_defaults_on_and_roundtrips() {
        let mut prefs = UiPreferences::from_conf_str("density=compact\n");
        assert!(prefs.auto_check_updates);
        for enabled in [false, true] {
            prefs.auto_check_updates = enabled;
            let conf = prefs.to_conf_string();
            assert!(conf.contains(&format!("auto_check_updates={enabled}\n")));
            assert_eq!(
                UiPreferences::from_conf_str(&conf).auto_check_updates,
                enabled
            );
        }
    }

    #[test]
    fn wo_081_watchdog_defaults_match_core_and_legacy_preferences() {
        let prefs = UiPreferences::from_conf_str("density=compact\n");
        assert_eq!(prefs.watchdog_timeout_secs, Some(300));
        assert_eq!(prefs.watchdog_judge_harness, None);
        assert_eq!(prefs.watchdog_judge_model, None);
        assert!(prefs.watchdog_auto_wake_parent);
        assert_eq!(prefs.watchdog_config(), WatchdogConfig::default());
        assert_eq!(prefs.watchdog_config().observation_secs, 30);
    }

    #[test]
    fn wo_081_watchdog_preferences_roundtrip_including_disabled() {
        for timeout in [None, Some(60), Some(900)] {
            let prefs = UiPreferences {
                watchdog_timeout_secs: timeout,
                watchdog_judge_harness: Some("codex".into()),
                watchdog_judge_model: Some("gpt-5.4-mini".into()),
                watchdog_auto_wake_parent: false,
                ..UiPreferences::default()
            };
            let loaded = UiPreferences::from_conf_str(&prefs.to_conf_string());
            assert_eq!(loaded, prefs);
            assert_eq!(
                loaded.watchdog_config(),
                WatchdogConfig {
                    timeout_secs: timeout,
                    observation_secs: 30,
                    judge: Some(WatchdogJudgeConfig {
                        harness: HarnessKind::Codex,
                        model_id: Some("gpt-5.4-mini".into()),
                    }),
                    auto_wake_parent: false,
                }
            );
        }
    }

    #[test]
    fn v4_27_ui_preferences_persist_roundtrip_and_scale_gpui_theme() {
        let unique = format!(
            "sb-ui-pref-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        );
        let temp_dir = std::env::temp_dir().join(unique);
        let theme_path = temp_dir.join(THEME_PREFERENCE_FILE);
        let pref_path = ui_preferences_path_for_theme_path(&theme_path);
        assert!(pref_path.ends_with(UI_PREFERENCES_FILE));
        assert_eq!(load_persisted_ui_preferences(Some(&pref_path)), None);

        let custom = UiPreferences {
            prose_size: ProseFontSize::ExtraLarge,
            code_size: CodeFontSize::Large,
            density: UiDensity::Compact,
            motion: MotionPreference::Reduce,
            humorous_process_copy: false,
            auto_check_updates: false,
            default_harness: HarnessKind::Agy,
            codex_path: Some(r"D:\Tools\codex.exe".to_string()),
            pi_path: Some(r"D:\Tools\pi.cmd".to_string()),
            agy_path: None,
            new_session_model_policy: NewSessionModelPolicy::Manual,
            manual_default_models: BTreeMap::from([
                (HarnessKind::Codex, "gpt-5.3-codex".to_string()),
                (HarnessKind::Agy, "gemini-4-neon".to_string()),
            ]),
            last_used_models: BTreeMap::from([(HarnessKind::Pi, "claude-sonnet-4".to_string())]),
            default_thinking_levels: BTreeMap::from([
                (HarnessKind::Codex, ThinkingLevel::Medium),
                (HarnessKind::Pi, ThinkingLevel::Low),
                (HarnessKind::Agy, ThinkingLevel::Max),
            ]),
            last_new_session_modes: BTreeMap::from([
                (HarnessKind::Codex, "workspace-write".to_string()),
                (HarnessKind::Pi, "default".to_string()),
                (HarnessKind::Agy, "dangerously-skip-permissions".to_string()),
            ]),
            main_content_width: Some(920),
            sidebar_width: Some(312),
            pinned_threads: BTreeSet::from([
                local_thread_pref_key("thr-pin-1"),
                remote_thread_pref_key("host-chaos", "r-pin-2"),
            ]),
            detached_threads: BTreeSet::from([
                local_thread_pref_key("thr-child-1"),
                remote_thread_pref_key("host-eva", "r-child-2"),
            ]),
            hidden_workspaces: BTreeSet::from(["ws-hidden-1".to_string()]),
            unread_threads: BTreeMap::from([
                (local_thread_pref_key("thr-unread-1"), TurnOutcome::Done),
                (
                    remote_thread_pref_key("host-eva", "r-unread-2"),
                    TurnOutcome::Failed,
                ),
            ]),
            session_nav_mode: SessionNavMode::Tabs,
            session_tabs: vec![
                local_thread_pref_key("thr-tab-1"),
                remote_thread_pref_key("host-eva", "r-tab-2"),
            ],
            session_tab_active: Some(local_thread_pref_key("thr-tab-1")),
            bili_config: BiliConfig::default(),
            ..UiPreferences::default()
        };
        persist_ui_preferences_to_path(&pref_path, &custom).expect("persist ui prefs");
        let reloaded = load_persisted_ui_preferences(Some(&pref_path)).expect("reload ui prefs");
        assert_eq!(reloaded, custom);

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
        let themed = GpuiTheme::with_preferences(ThemeMode::Dark, fonts, &reloaded, true);
        assert_eq!(themed.typo.prose_size, 19.0);
        assert_eq!(themed.typo.code_size, 16.5);
        assert_eq!(themed.typo.ui_size, 15.0);
        assert_eq!(themed.density, UiDensity::Compact);
        assert_eq!(themed.space_card_pad, px(11.0));
        assert_eq!(themed.space_control_h, px(28.0));
        assert!(themed.reduce_motion);
        assert!(!themed.humorous_process_copy);
        assert!(!themed.auto_check_updates);
        assert!(!themed.for_composer().auto_check_updates);

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn v4_27_theme_preferences_sync_gpui_component_and_reduce_motion() {
        use std::sync::{Arc, Mutex};

        let unique = format!(
            "sb-gpui-pref-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        );
        let temp_dir = std::env::temp_dir().join(unique);
        let theme_path = temp_dir.join(THEME_PREFERENCE_FILE);
        let theme_path_clone = theme_path.clone();
        let verified = Arc::new(Mutex::new(false));
        let verified_flag = Arc::clone(&verified);

        gpui_platform::headless().run(move |cx| {
            gpui_component::init(cx);
            let fonts = FontConfig::detect(cx);
            cx.set_global(GpuiTheme::new(ThemeMode::Dark, fonts));
            init_theme_preference(ThemeMode::Dark, Some(theme_path_clone), cx);
            apply_theme_mode(ThemeMode::Dark, cx);

            assert!(cx.global::<GpuiTheme>().humorous_process_copy);
            set_humorous_process_copy(false, cx);
            assert!(!cx.global::<GpuiTheme>().humorous_process_copy);
            set_auto_check_updates(false, cx);
            assert!(!cx.global::<GpuiTheme>().auto_check_updates);
            set_prose_font_size(ProseFontSize::Large, cx);
            set_code_font_size(CodeFontSize::ExtraLarge, cx);
            set_ui_density(UiDensity::Comfortable, cx);
            set_motion_preference(MotionPreference::Reduce, cx);

            assert!(cx.reduce_motion());
            let theme = cx.global::<GpuiTheme>();
            assert!(theme.reduce_motion);
            assert_eq!(theme.typo.prose_size, 17.5);
            assert_eq!(theme.typo.code_size, 18.0);
            assert_eq!(theme.typo.ui_size, 16.5);
            assert_eq!(gpui_component::Theme::global(cx).mono_font_size, px(18.0));
            assert_eq!(gpui_component::Theme::global(cx).font_size, px(16.5));

            set_motion_preference(MotionPreference::Allow, cx);
            assert!(!cx.reduce_motion());
            assert!(!cx.global::<GpuiTheme>().reduce_motion);

            *verified_flag.lock().unwrap() = true;
            cx.spawn(async move |cx| {
                cx.update(|cx| cx.quit());
            })
            .detach();
        });

        assert!(*verified.lock().unwrap(), "headless theme verification must run");

        let reloaded = load_persisted_ui_preferences(Some(&ui_preferences_path_for_theme_path(
            &theme_path,
        )))
        .expect("persisted ui prefs");
        assert_eq!(reloaded.prose_size, ProseFontSize::Large);
        assert_eq!(reloaded.code_size, CodeFontSize::ExtraLarge);
        assert_eq!(reloaded.density, UiDensity::Comfortable);
        assert_eq!(reloaded.motion, MotionPreference::Allow);
        assert!(!reloaded.humorous_process_copy);
        assert!(!reloaded.auto_check_updates);

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn v4_08_toast_and_inline_check_lifecycle_respect_single_slot_and_duration() {
        assert_eq!(INLINE_CHECK_DURATION, Duration::from_millis(1500));
        const { assert!(MIN_DANGEROUS_HIT_SIZE >= 28.0) };

        let mut toast = ToastController::default();
        assert!(!toast.is_visible());
        let seq1 = toast.show(ToastTone::Info, "已复制会话 ID");
        assert!(toast.is_visible());
        assert_eq!(
            toast.current().map(|t| t.message.as_str()),
            Some("已复制会话 ID")
        );

        let seq2 = toast.show(ToastTone::Success, "已保存模板");
        assert!(seq2 > seq1);
        assert_eq!(
            toast.current().map(|t| t.message.as_str()),
            Some("已保存模板")
        );
        // Stale timer from toast #1 must not clear toast #2.
        assert!(!toast.dismiss_if_id(seq1));
        assert!(toast.is_visible());
        // Active seq #2 timer clears cleanly.
        assert!(toast.dismiss_if_id(seq2));
        assert!(!toast.is_visible());

        let mut inline = InlineCheckState::default();
        let c1 = inline.trigger("settings-save-path-codex");
        assert!(inline.is_active("settings-save-path-codex"));
        let c2 = inline.trigger("settings-btn-save-slash-template");
        assert!(!inline.is_active("settings-save-path-codex"));
        assert!(inline.is_active("settings-btn-save-slash-template"));
        assert!(!inline.clear_if_seq(c1));
        assert!(inline.is_active("settings-btn-save-slash-template"));
        assert!(inline.clear_if_seq(c2));
        assert!(!inline.is_active("settings-btn-save-slash-template"));
    }

    #[test]
    fn v4_09_motion_preference_system_sync_and_toggle() {
        use std::sync::{Arc, Mutex};

        let unique = format!(
            "sb-motion-sync-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        );
        let temp_dir = std::env::temp_dir().join(unique);
        let theme_path = temp_dir.join(THEME_PREFERENCE_FILE);
        let theme_path_clone = theme_path.clone();
        let verified = Arc::new(Mutex::new(false));
        let verified_flag = Arc::clone(&verified);

        gpui_platform::headless().run(move |cx| {
            gpui_component::init(cx);
            let fonts = FontConfig::detect(cx);
            cx.set_global(GpuiTheme::new(ThemeMode::Dark, fonts));
            init_theme_preference(ThemeMode::Dark, Some(theme_path_clone), cx);
            apply_theme_mode(ThemeMode::Dark, cx);

            // Follow System -> toggle_reduce_motion_preference switches deterministically
            set_motion_preference(MotionPreference::System, cx);
            assert_eq!(current_ui_preferences(cx).motion, MotionPreference::System);
            let _ = sync_system_reduce_motion(cx);
            assert_eq!(cx.global::<GpuiTheme>().reduce_motion, cx.reduce_motion());

            let next_reduced = toggle_reduce_motion_preference(cx);
            assert_eq!(next_reduced, cx.reduce_motion());
            assert_eq!(cx.global::<GpuiTheme>().reduce_motion, next_reduced);

            set_motion_preference(MotionPreference::Reduce, cx);
            assert!(cx.reduce_motion());
            assert!(cx.global::<GpuiTheme>().reduce_motion);

            let after_toggle = toggle_reduce_motion_preference(cx);
            assert!(!after_toggle);
            assert!(!cx.reduce_motion());
            assert!(!cx.global::<GpuiTheme>().reduce_motion);

            *verified_flag.lock().unwrap() = true;
            cx.spawn(async move |cx| {
                cx.update(|cx| cx.quit());
            })
            .detach();
        });

        assert!(
            *verified.lock().unwrap(),
            "headless motion sync verification must run"
        );
        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn wo_001_new_session_model_policy_persistence_and_legacy_compat() {
        use std::sync::{Arc, Mutex};

        // 1. Legacy ui-preferences.conf without new-session model fields parses cleanly.
        let legacy_conf = concat!(
            "prose_size=large\n",
            "code_size=standard\n",
            "density=compact\n",
            "reduce_motion=reduce\n",
            "default_harness=agy\n",
            "codex_path=\n",
            "pi_path=\n",
            "agy_path=\n"
        );
        let legacy = UiPreferences::from_conf_str(legacy_conf);
        assert_eq!(legacy.default_harness, HarnessKind::Agy);
        assert_eq!(
            legacy.new_session_model_policy,
            NewSessionModelPolicy::FollowLast
        );
        assert_eq!(legacy.desired_new_session_model(HarnessKind::Agy), None);
        assert!(legacy.manual_default_models.is_empty());
        assert!(legacy.last_used_models.is_empty());

        // 2. Per-harness manual & last-used model resolution & roundtrip.
        let mut prefs = UiPreferences::default();
        prefs.set_last_used_model(HarnessKind::Codex, Some("gpt-5.3-codex\n".to_string()));
        prefs.set_manual_default_model(HarnessKind::Codex, Some("  o3-pro  ".to_string()));
        prefs.set_manual_default_model(HarnessKind::Agy, Some("gemini-4-neon".to_string()));
        assert_eq!(
            prefs.desired_new_session_model(HarnessKind::Codex),
            Some("gpt-5.3-codex")
        );
        prefs.new_session_model_policy = NewSessionModelPolicy::Manual;
        assert_eq!(
            prefs.desired_new_session_model(HarnessKind::Codex),
            Some("o3-pro")
        );
        assert_eq!(
            prefs.desired_new_session_model(HarnessKind::Agy),
            Some("gemini-4-neon")
        );
        assert_eq!(prefs.desired_new_session_model(HarnessKind::Pi), None);

        let serialized = prefs.to_conf_string();
        let reparsed = UiPreferences::from_conf_str(&serialized);
        assert_eq!(reparsed, prefs);

        // Clearing manual model with whitespace removes the entry cleanly.
        prefs.set_manual_default_model(HarnessKind::Agy, Some("   ".to_string()));
        assert_eq!(prefs.manual_default_model(HarnessKind::Agy), None);

        // 3. Headless GPUI global setters persist immediately to ui-preferences.conf.
        let unique = format!(
            "sb-wo001-model-pref-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        );
        let temp_dir = std::env::temp_dir().join(unique);
        let theme_path = temp_dir.join(THEME_PREFERENCE_FILE);
        let theme_path_for_app = theme_path.clone();
        let verified = Arc::new(Mutex::new(false));
        let verified_flag = Arc::clone(&verified);

        gpui_platform::headless().run(move |cx| {
            gpui_component::init(cx);
            let fonts = FontConfig::detect(cx);
            cx.set_global(GpuiTheme::new(ThemeMode::Dark, fonts));
            init_theme_preference(ThemeMode::Dark, Some(theme_path_for_app), cx);
            apply_theme_mode(ThemeMode::Dark, cx);

            set_new_session_model_policy(NewSessionModelPolicy::Manual, cx);
            assert_eq!(
                current_ui_preferences(cx).new_session_model_policy,
                NewSessionModelPolicy::Manual
            );

            let saved = set_manual_default_model_preference(
                HarnessKind::Agy,
                Some("gemini-4-neon".to_string()),
                cx,
            );
            assert_eq!(saved.as_deref(), Some("gemini-4-neon"));
            assert_eq!(
                current_ui_preferences(cx).desired_new_session_model(HarnessKind::Agy),
                Some("gemini-4-neon")
            );

            assert!(record_last_used_model_preference(
                HarnessKind::Pi,
                "claude-sonnet-4".to_string(),
                cx
            ));
            // Duplicate record is a no-op (returns false).
            assert!(!record_last_used_model_preference(
                HarnessKind::Pi,
                "claude-sonnet-4".to_string(),
                cx
            ));

            *verified_flag.lock().unwrap() = true;
            cx.spawn(async move |cx| {
                cx.update(|cx| cx.quit());
            })
            .detach();
        });

        assert!(
            *verified.lock().unwrap(),
            "headless WO-001 model preference verification must run"
        );

        let reloaded = load_persisted_ui_preferences(Some(&ui_preferences_path_for_theme_path(
            &theme_path,
        )))
        .expect("persisted ui prefs");
        assert_eq!(
            reloaded.new_session_model_policy,
            NewSessionModelPolicy::Manual
        );
        assert_eq!(
            reloaded.manual_default_model(HarnessKind::Agy),
            Some("gemini-4-neon")
        );
        assert_eq!(
            reloaded.last_used_model(HarnessKind::Pi),
            Some("claude-sonnet-4")
        );

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn wo_012_per_harness_default_thinking_persistence_and_legacy_compat() {
        use std::sync::{Arc, Mutex};

        // 1. Legacy ui-preferences.conf without `default_thinking_*` parses cleanly.
        let legacy_conf = concat!(
            "prose_size=standard\n",
            "default_harness=codex\n",
            "new_session_model_policy=manual\n",
            "manual_model_codex=gpt-5.3-codex\n"
        );
        let legacy = UiPreferences::from_conf_str(legacy_conf);
        assert_eq!(legacy.manual_default_model(HarnessKind::Codex), Some("gpt-5.3-codex"));
        assert_eq!(legacy.default_thinking_level(HarnessKind::Codex), None);
        assert_eq!(legacy.default_thinking_level(HarnessKind::Pi), None);
        assert_eq!(legacy.default_thinking_level(HarnessKind::Agy), None);

        // 2. Per-harness thinking levels & Core DB projection roundtrip cleanly.
        let mut prefs = UiPreferences::default();
        prefs.new_session_model_policy = NewSessionModelPolicy::Manual;
        prefs.set_manual_default_model(HarnessKind::Codex, Some("gpt-5.3-codex".into()));
        prefs.set_manual_default_model(HarnessKind::Agy, Some("gemini-4-neon".into()));
        assert!(prefs.set_default_thinking_level(HarnessKind::Codex, Some(ThinkingLevel::Medium)));
        assert!(!prefs.set_default_thinking_level(HarnessKind::Codex, Some(ThinkingLevel::Medium)));
        assert!(prefs.set_default_thinking_level(HarnessKind::Pi, Some(ThinkingLevel::Low)));
        assert!(prefs.set_default_thinking_level(HarnessKind::Agy, Some(ThinkingLevel::Max)));

        let core_defaults = prefs.to_core_harness_defaults();
        assert_eq!(
            core_defaults.get(&HarnessKind::Codex),
            Some(&HarnessDefaultConfig {
                model_id: Some("gpt-5.3-codex".into()),
                thinking_level: Some(ThinkingLevel::Medium),
            })
        );
        assert_eq!(
            core_defaults.get(&HarnessKind::Pi),
            Some(&HarnessDefaultConfig {
                model_id: None,
                thinking_level: Some(ThinkingLevel::Low),
            })
        );
        assert_eq!(
            core_defaults.get(&HarnessKind::Agy),
            Some(&HarnessDefaultConfig {
                model_id: Some("gemini-4-neon".into()),
                thinking_level: Some(ThinkingLevel::Max),
            })
        );

        let serialized = prefs.to_conf_string();
        assert!(serialized.contains("default_thinking_codex=medium\n"));
        assert!(serialized.contains("default_thinking_pi=low\n"));
        assert!(serialized.contains("default_thinking_agy=max\n"));
        let reparsed = UiPreferences::from_conf_str(&serialized);
        assert_eq!(reparsed, prefs);

        // 3. Headless GPUI setter persists immediately to `ui-preferences.conf`.
        let unique = format!(
            "sb-wo012-thinking-pref-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        );
        let temp_dir = std::env::temp_dir().join(unique);
        let theme_path = temp_dir.join(THEME_PREFERENCE_FILE);
        let theme_path_for_app = theme_path.clone();
        let verified = Arc::new(Mutex::new(false));
        let verified_flag = Arc::clone(&verified);

        gpui_platform::headless().run(move |cx| {
            gpui_component::init(cx);
            let fonts = FontConfig::detect(cx);
            cx.set_global(GpuiTheme::new(ThemeMode::Dark, fonts));
            init_theme_preference(ThemeMode::Dark, Some(theme_path_for_app), cx);
            apply_theme_mode(ThemeMode::Dark, cx);

            assert_eq!(
                set_default_thinking_level_preference(
                    HarnessKind::Codex,
                    Some(ThinkingLevel::Off),
                    cx
                ),
                Some(ThinkingLevel::Off)
            );
            assert_eq!(
                set_default_thinking_level_preference(
                    HarnessKind::Agy,
                    Some(ThinkingLevel::Max),
                    cx
                ),
                Some(ThinkingLevel::Max)
            );
            assert_eq!(
                current_ui_preferences(cx).default_thinking_level(HarnessKind::Codex),
                Some(ThinkingLevel::Off)
            );
            assert_eq!(
                current_ui_preferences(cx).default_thinking_level(HarnessKind::Agy),
                Some(ThinkingLevel::Max)
            );

            *verified_flag.lock().unwrap() = true;
            cx.spawn(async move |cx| {
                cx.update(|cx| cx.quit());
            })
            .detach();
        });

        assert!(
            *verified.lock().unwrap(),
            "headless WO-012 thinking preference verification must run"
        );

        let reloaded = load_persisted_ui_preferences(Some(&ui_preferences_path_for_theme_path(
            &theme_path,
        )))
        .expect("persisted ui prefs");
        assert_eq!(
            reloaded.default_thinking_level(HarnessKind::Codex),
            Some(ThinkingLevel::Off)
        );
        assert_eq!(
            reloaded.default_thinking_level(HarnessKind::Agy),
            Some(ThinkingLevel::Max)
        );
        assert_eq!(reloaded.default_thinking_level(HarnessKind::Pi), None);

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn wo_058_default_thinking_xhigh_max_ultra_persistence_and_legacy_conf_compat() {
        let mut prefs = UiPreferences::default();
        assert!(prefs.set_default_thinking_level(HarnessKind::Codex, Some(ThinkingLevel::Ultra)));
        assert!(prefs.set_default_thinking_level(HarnessKind::Pi, Some(ThinkingLevel::XHigh)));
        assert!(prefs.set_default_thinking_level(HarnessKind::Agy, Some(ThinkingLevel::Max)));

        let serialized = prefs.to_conf_string();
        assert!(serialized.contains("default_thinking_codex=ultra\n"));
        assert!(serialized.contains("default_thinking_pi=xhigh\n"));
        assert!(serialized.contains("default_thinking_agy=max\n"));

        let reparsed = UiPreferences::from_conf_str(&serialized);
        assert_eq!(reparsed, prefs);

        // Legacy / alias config values remain 100% compatible.
        let alias_conf = concat!(
            "default_thinking_codex=extra_high\n",
            "default_thinking_pi=max\n",
            "default_thinking_agy=ultra\n"
        );
        let parsed = UiPreferences::from_conf_str(alias_conf);
        assert_eq!(
            parsed.default_thinking_level(HarnessKind::Codex),
            Some(ThinkingLevel::XHigh)
        );
        assert_eq!(
            parsed.default_thinking_level(HarnessKind::Pi),
            Some(ThinkingLevel::Max)
        );
        assert_eq!(
            parsed.default_thinking_level(HarnessKind::Agy),
            Some(ThinkingLevel::Ultra)
        );
    }

    #[test]
    fn wo_017_per_harness_last_new_session_mode_persistence_legacy_and_auto_guard() {
        use std::sync::{Arc, Mutex};
        use workbench_core::model::AGY_MODE_DANGEROUSLY_SKIP_PERMISSIONS;

        // 1. Legacy ui-preferences.conf without `last_new_session_mode_*` parses cleanly.
        let legacy_conf = concat!(
            "prose_size=standard\n",
            "default_harness=agy\n",
            "default_thinking_agy=high\n"
        );
        let legacy = UiPreferences::from_conf_str(legacy_conf);
        assert_eq!(legacy.default_harness, HarnessKind::Agy);
        assert_eq!(legacy.last_new_session_mode(HarnessKind::Codex), None);
        assert_eq!(legacy.last_new_session_mode(HarnessKind::Pi), None);
        assert_eq!(legacy.last_new_session_mode(HarnessKind::Agy), None);

        // 2. Canonical normalization, roundtrip, and `auto` rejection without clobbering valid mode.
        let mut prefs = UiPreferences::default();
        assert!(prefs.set_last_new_session_mode(
            HarnessKind::Agy,
            Some("  --dangerously-skip-permissions \n".into()),
        ));
        assert_eq!(
            prefs.desired_new_session_mode(HarnessKind::Agy),
            Some(AGY_MODE_DANGEROUSLY_SKIP_PERMISSIONS)
        );
        // Duplicate normalized value is a no-op.
        assert!(!prefs.set_last_new_session_mode(
            HarnessKind::Agy,
            Some(AGY_MODE_DANGEROUSLY_SKIP_PERMISSIONS.into()),
        ));
        // Unsafe `auto` variants MUST be rejected without erasing the previously saved valid mode.
        for unsafe_mode in ["auto", "AUTO", "full-auto", "full_auto"] {
            assert!(
                !prefs.set_last_new_session_mode(HarnessKind::Agy, Some(unsafe_mode.into())),
                "unsafe agy initial mode `{unsafe_mode}` must be rejected"
            );
            assert_eq!(
                prefs.desired_new_session_mode(HarnessKind::Agy),
                Some(AGY_MODE_DANGEROUSLY_SKIP_PERMISSIONS)
            );
        }
        // Reserved codex & pi fields also persist cleanly.
        assert!(prefs.set_last_new_session_mode(HarnessKind::Codex, Some("workspace-write".into())));
        assert!(prefs.set_last_new_session_mode(HarnessKind::Pi, Some("safe".into())));

        let serialized = prefs.to_conf_string();
        assert!(serialized.contains("last_new_session_mode_codex=workspace-write\n"));
        assert!(serialized.contains("last_new_session_mode_pi=safe\n"));
        assert!(serialized.contains("last_new_session_mode_agy=dangerously-skip-permissions\n"));
        let reparsed = UiPreferences::from_conf_str(&serialized);
        assert_eq!(reparsed, prefs);

        // Tampered config containing `last_new_session_mode_agy=auto` is safely ignored.
        let tampered = UiPreferences::from_conf_str(concat!(
            "default_harness=agy\n",
            "last_new_session_mode_agy=auto\n",
            "last_new_session_mode_codex=on-request\n"
        ));
        assert_eq!(tampered.last_new_session_mode(HarnessKind::Agy), None);
        assert_eq!(
            tampered.last_new_session_mode(HarnessKind::Codex),
            Some("on-request")
        );

        // Even direct struct mutation with `auto` is blocked on read and serialization.
        let mut direct_tampered = UiPreferences::default();
        direct_tampered
            .last_new_session_modes
            .insert(HarnessKind::Agy, "auto".into());
        assert_eq!(direct_tampered.last_new_session_mode(HarnessKind::Agy), None);
        assert!(
            direct_tampered
                .to_conf_string()
                .contains("last_new_session_mode_agy=\n")
        );

        // Switching back to `default` overwrites the previously remembered mode cleanly.
        assert!(prefs.set_last_new_session_mode(HarnessKind::Agy, Some("DEFAULT".into())));
        assert_eq!(prefs.desired_new_session_mode(HarnessKind::Agy), Some("default"));

        // 3. Headless GPUI setter persists immediately to `ui-preferences.conf` and blocks `auto`.
        let unique = format!(
            "sb-wo017-mode-pref-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        );
        let temp_dir = std::env::temp_dir().join(unique);
        let theme_path = temp_dir.join(THEME_PREFERENCE_FILE);
        let theme_path_for_app = theme_path.clone();
        let verified = Arc::new(Mutex::new(false));
        let verified_flag = Arc::clone(&verified);

        gpui_platform::headless().run(move |cx| {
            gpui_component::init(cx);
            let fonts = FontConfig::detect(cx);
            cx.set_global(GpuiTheme::new(ThemeMode::Dark, fonts));
            init_theme_preference(ThemeMode::Dark, Some(theme_path_for_app), cx);
            apply_theme_mode(ThemeMode::Dark, cx);

            assert!(!record_last_new_session_mode_preference(
                HarnessKind::Agy,
                "auto".into(),
                cx
            ));
            assert!(record_last_new_session_mode_preference(
                HarnessKind::Agy,
                "--dangerously-skip-permissions".into(),
                cx
            ));
            assert!(!record_last_new_session_mode_preference(
                HarnessKind::Agy,
                AGY_MODE_DANGEROUSLY_SKIP_PERMISSIONS.into(),
                cx
            ));
            assert!(record_last_new_session_mode_preference(
                HarnessKind::Agy,
                "accept-edits".into(),
                cx
            ));
            assert!(!record_last_new_session_mode_preference(
                HarnessKind::Agy,
                "AUTO".into(),
                cx
            ));
            assert_eq!(
                current_ui_preferences(cx).desired_new_session_mode(HarnessKind::Agy),
                Some("accept-edits")
            );

            *verified_flag.lock().unwrap() = true;
            cx.spawn(async move |cx| {
                cx.update(|cx| cx.quit());
            })
            .detach();
        });

        assert!(
            *verified.lock().unwrap(),
            "headless WO-017 mode preference verification must run"
        );

        let reloaded = load_persisted_ui_preferences(Some(&ui_preferences_path_for_theme_path(
            &theme_path,
        )))
        .expect("persisted ui prefs");
        assert_eq!(
            reloaded.desired_new_session_mode(HarnessKind::Agy),
            Some("accept-edits")
        );
        assert_eq!(reloaded.desired_new_session_mode(HarnessKind::Codex), None);
        assert_eq!(reloaded.desired_new_session_mode(HarnessKind::Pi), None);

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn wo_003_all_typography_presets_and_density_combinations_meet_role_floors() {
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

        let default_typo = TypographyScale::DEFAULT;
        assert_eq!(
            UiDensity::Standard.typography_scale(ProseFontSize::Standard, CodeFontSize::Standard),
            default_typo
        );
        assert_eq!(workbench_core::theme::METADATA_DIP, 12.0);
        assert!(default_typo.caption_size >= MIN_CAPTION_DIP);
        assert!(default_typo.ui_sm_size >= MIN_CARD_TITLE_DIP);
        assert!(default_typo.ui_size >= MIN_FONT_SIZE_DIP);
        assert!(default_typo.prose_size >= MIN_FONT_SIZE_DIP);
        assert!(default_typo.code_size >= MIN_CODE_DIP);

        for prose in ProseFontSize::ALL {
            assert!(
                prose.px_size() >= MIN_FONT_SIZE_DIP,
                "ProseFontSize::{prose:?} px_size {} < {MIN_FONT_SIZE_DIP}",
                prose.px_size()
            );
            for code in CodeFontSize::ALL {
                assert!(
                    code.px_size() >= MIN_CODE_DIP,
                    "CodeFontSize::{code:?} px_size {} < {MIN_CODE_DIP}",
                    code.px_size()
                );
                assert!(code.line_height() > code.px_size());
                for density in UiDensity::ALL {
                    let scale = density.typography_scale(prose, code);
                    assert_eq!(scale, scale.clamped());
                    assert!(scale.caption_size >= MIN_CAPTION_DIP);
                    assert!(scale.ui_sm_size >= MIN_CARD_TITLE_DIP);
                    assert!(scale.ui_size >= MIN_FONT_SIZE_DIP);
                    assert!(scale.prose_size >= MIN_FONT_SIZE_DIP);
                    assert!(scale.code_size >= MIN_CODE_DIP);
                    assert!(scale.caption_line_height > scale.caption_size);
                    assert!(scale.ui_sm_line_height > scale.ui_sm_size);
                    assert!(scale.ui_line_height > scale.ui_size);
                    assert!(scale.prose_line_height_dip() > scale.prose_size);
                    assert!(scale.code_line_height > scale.code_size);

                    let prefs = UiPreferences {
                        prose_size: prose,
                        code_size: code,
                        density,
                        ..UiPreferences::default()
                    };
                    let theme =
                        GpuiTheme::with_preferences(ThemeMode::Dark, fonts.clone(), &prefs, false);
                    assert!(theme.typo.caption_size >= MIN_CAPTION_DIP);
                    assert!(theme.typo.ui_sm_size >= MIN_CARD_TITLE_DIP);
                    assert!(theme.typo.ui_size >= MIN_FONT_SIZE_DIP);
                    assert!(theme.typo.prose_size >= MIN_FONT_SIZE_DIP);
                    assert!(theme.typo.code_size >= MIN_CODE_DIP);

                    // B3 guard: Markdown & code preview TextView styles pin headings (h1..h6),
                    // tables, code blocks, and inline code to their role floors.
                    let md_style = theme.markdown_text_view_style();
                    assert!(md_style.heading_base_font_size >= px(MIN_FONT_SIZE_DIP));
                    let md_heading = md_style
                        .heading_font_size
                        .as_ref()
                        .expect("markdown heading_font_size must be pinned");
                    for level in 1..=6u8 {
                        assert!(
                            md_heading(level, md_style.heading_base_font_size)
                                >= px(MIN_FONT_SIZE_DIP),
                            "markdown h{level} fell below {MIN_FONT_SIZE_DIP}px for {density:?} x {prose:?}"
                        );
                    }
                    assert_eq!(
                        md_style.code_block.text.font_size,
                        Some(px(theme.typo.code_size).into())
                    );
                    assert_eq!(
                        md_style.table_head.text.font_size,
                        Some(px(theme.typo.ui_sm_size).into())
                    );
                    assert_eq!(
                        md_style.table_cell.text.font_size,
                        Some(px(theme.typo.ui_sm_size).into())
                    );

                    let preview_style = theme.code_preview_text_view_style();
                    assert!(preview_style.heading_base_font_size >= px(MIN_FONT_SIZE_DIP));
                    let preview_heading = preview_style
                        .heading_font_size
                        .as_ref()
                        .expect("code preview heading_font_size must be pinned");
                    for level in 1..=6u8 {
                        assert!(
                            preview_heading(level, preview_style.heading_base_font_size)
                                >= px(MIN_FONT_SIZE_DIP),
                            "code preview h{level} fell below {MIN_FONT_SIZE_DIP}px for {density:?} x {prose:?}"
                        );
                    }
                    assert_eq!(
                        preview_style.code_block.text.font_size,
                        Some(px(theme.typo.code_size).into())
                    );
                    assert_eq!(
                        preview_style.table_head.text.font_size,
                        Some(px(theme.typo.ui_sm_size).into())
                    );
                    assert_eq!(
                        preview_style.table_cell.text.font_size,
                        Some(px(theme.typo.ui_sm_size).into())
                    );

                    let inline_code_style = theme.inline_code_text_view_style();
                    assert_eq!(
                        inline_code_style.text.font_size,
                        Some(px(theme.typo.code_size).into())
                    );
                }
            }
        }

        // Legacy & updated key compatibility for persisted config files.
        assert_eq!(ProseFontSize::from_key("13.5"), Some(ProseFontSize::Small));
        assert_eq!(ProseFontSize::from_key("15.0"), Some(ProseFontSize::Small));
        assert_eq!(
            ProseFontSize::from_key("14.5"),
            Some(ProseFontSize::Standard)
        );
        assert_eq!(ProseFontSize::from_key("16.0"), Some(ProseFontSize::Large));
        assert_eq!(
            ProseFontSize::from_key("17.5"),
            Some(ProseFontSize::ExtraLarge)
        );
        assert_eq!(
            ProseFontSize::from_key("19.0"),
            Some(ProseFontSize::ExtraLarge)
        );

        assert_eq!(CodeFontSize::from_key("11.5"), Some(CodeFontSize::Small));
        assert_eq!(
            CodeFontSize::from_key("12.5"),
            Some(CodeFontSize::Standard)
        );
        assert_eq!(
            CodeFontSize::from_key("15.5"),
            Some(CodeFontSize::Standard)
        );
        assert_eq!(CodeFontSize::from_key("13.5"), Some(CodeFontSize::Large));
        assert_eq!(CodeFontSize::from_key("16.5"), Some(CodeFontSize::Large));
        assert_eq!(
            CodeFontSize::from_key("15.0"),
            Some(CodeFontSize::ExtraLarge)
        );
        assert_eq!(
            CodeFontSize::from_key("18.0"),
            Some(CodeFontSize::ExtraLarge)
        );
    }

    fn collect_app_prod_rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                collect_app_prod_rs_files(&path, out);
            } else if path.extension().and_then(|s| s.to_str()) == Some("rs") {
                let file_name = path
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or_default();
                if file_name == "tests.rs" || file_name.ends_with("_tests.rs") {
                    continue;
                }
                out.push(path);
            }
        }
    }

    fn extract_prod_source(raw: &str) -> String {
        let lines: Vec<&str> = raw.lines().collect();
        let mut prod = String::with_capacity(raw.len());
        for (idx, line) in lines.iter().enumerate() {
            if line.trim() == "#[cfg(test)]" {
                let next_non_empty = lines[idx + 1..]
                    .iter()
                    .map(|l| l.trim())
                    .find(|l| !l.is_empty());
                if let Some(next) = next_non_empty
                    && next.starts_with("mod ")
                    && next.contains('{')
                {
                    break;
                }
            }
            if !line.trim_start().starts_with("//") {
                prod.push_str(line);
            }
            prod.push('\n');
        }
        prod
    }

    fn extract_method_chain(source: &str, start: usize) -> &str {
        let bytes = source.as_bytes();
        let mut i = start;
        let mut paren_depth = 0usize;
        let mut brace_depth = 0usize;
        let mut bracket_depth = 0usize;
        let mut in_string = false;
        let mut escaped = false;
        while i < bytes.len() {
            let b = bytes[i];
            if in_string {
                if escaped {
                    escaped = false;
                } else if b == b'\\' {
                    escaped = true;
                } else if b == b'"' {
                    in_string = false;
                }
                i += 1;
                continue;
            }
            match b {
                b'"' => in_string = true,
                b'(' => paren_depth += 1,
                b'{' => brace_depth += 1,
                b'[' => bracket_depth += 1,
                b')' => {
                    if paren_depth == 0 {
                        break;
                    }
                    paren_depth -= 1;
                }
                b'}' => {
                    if brace_depth == 0 {
                        break;
                    }
                    brace_depth -= 1;
                }
                b']' => {
                    if bracket_depth == 0 {
                        break;
                    }
                    bracket_depth -= 1;
                }
                b',' | b';' if paren_depth == 0 && brace_depth == 0 && bracket_depth == 0 => {
                    break;
                }
                _ => {}
            }
            i += 1;
        }
        &source[start..i]
    }

    fn find_sub_15px_font_violations(source: &str, label: &str) -> Vec<String> {
        let mut violations = Vec::new();
        let forbidden_helpers = [
            ".text_3xs(",
            ".text_2xs(",
            ".text_xs(",
            ".text_sm(",
            ".xsmall()",
            ".small()",
        ];

        for (line_idx, line) in source.lines().enumerate() {
            let line_no = line_idx + 1;
            for helper in forbidden_helpers {
                if line.contains(helper) {
                    violations.push(format!("{label}:{line_no}: forbidden small text helper `{helper}`"));
                }
            }
        }

        let needle = ".text_size(";
        let mut search_from = 0usize;
        while let Some(rel) = source[search_from..].find(needle) {
            let abs_pos = search_from + rel;
            let after_open = abs_pos + needle.len();
            let line_no = source[..abs_pos].bytes().filter(|&b| b == b'\n').count() + 1;
            let rest = source[after_open..].trim_start();
            if let Some(after_px) = rest.strip_prefix("px(") {
                let arg = after_px.trim_start();
                let num_len = arg
                    .bytes()
                    .take_while(|b| b.is_ascii_digit() || *b == b'.' || *b == b'_')
                    .count();
                if num_len > 0 && arg.as_bytes()[0].is_ascii_digit() {
                    let raw_num = &arg[..num_len];
                    let cleaned: String = raw_num.chars().filter(|&c| c != '_').collect();
                    if let Ok(val) = cleaned.parse::<f32>()
                        && val < MIN_FONT_SIZE_DIP
                    {
                        violations.push(format!(
                            "{label}:{line_no}: .text_size(px({raw_num})) < {MIN_FONT_SIZE_DIP}"
                        ));
                    }
                }
            } else if rest.starts_with("rems(") || rest.starts_with("relative(") {
                violations.push(format!(
                    "{label}:{line_no}: relative/rem .text_size(...) bypasses {MIN_FONT_SIZE_DIP}px floor"
                ));
            }
            search_from = after_open;
        }

        // B2 guard: gpui-component Input & Textarea default to `text_sm()` (0.875rem < 15px);
        // every constructor chain must explicitly override `.text_size(...)`.
        for ctor in ["Input::new(", "Textarea::new("] {
            let mut from = 0usize;
            while let Some(rel) = source[from..].find(ctor) {
                let abs_pos = from + rel;
                let line_no = source[..abs_pos].bytes().filter(|&b| b == b'\n').count() + 1;
                let chain = extract_method_chain(source, abs_pos);
                if !chain.contains(".text_size(") {
                    violations.push(format!(
                        "{label}:{line_no}: `{ctor}...)` must explicitly set `.text_size(...)` >= {MIN_FONT_SIZE_DIP}px"
                    ));
                }
                from = abs_pos + ctor.len();
            }
        }

        // B3 guard: every TextView::new(...) chain must attach `.inline_code_style(...)` so inline
        // code overrides gpui-base's 0.875x shrink.
        let tv_ctor = "TextView::new(";
        let mut tv_from = 0usize;
        while let Some(rel) = source[tv_from..].find(tv_ctor) {
            let abs_pos = tv_from + rel;
            let line_no = source[..abs_pos].bytes().filter(|&b| b == b'\n').count() + 1;
            let chain = extract_method_chain(source, abs_pos);
            if !chain.contains(".inline_code_style(") {
                violations.push(format!(
                    "{label}:{line_no}: `TextView::new(...)` must set `.inline_code_style(...)` >= {MIN_CODE_DIP}px"
                ));
            }
            tv_from = abs_pos + tv_ctor.len();
        }

        violations
    }

    #[test]
    fn wo_003_app_source_contains_no_sub_15px_font_sizes() {
        // Smaller sizes must come from a role token. Raw literals still use the prose floor.
        // Self-check that the scanner catches real regressions and allows >= 15.0px.
        assert!(!find_sub_15px_font_violations("div().text_size(px(14.5))", "self").is_empty());
        assert!(!find_sub_15px_font_violations("div().text_size(px(10.))", "self").is_empty());
        assert!(!find_sub_15px_font_violations("div().text_xs()", "self").is_empty());
        assert!(!find_sub_15px_font_violations("div().text_sm()", "self").is_empty());
        assert!(!find_sub_15px_font_violations("div().text_size(rems(0.75))", "self").is_empty());
        assert!(!find_sub_15px_font_violations("div().text_size(relative(0.85))", "self").is_empty());
        assert!(!find_sub_15px_font_violations(".child(Input::new(inp))", "self").is_empty());
        assert!(!find_sub_15px_font_violations(".child(Textarea::new(ta).bordered(false))", "self").is_empty());
        assert!(!find_sub_15px_font_violations(".child(TextView::new(tv).style(s))", "self").is_empty());
        assert!(find_sub_15px_font_violations("div().text_size(px(15.0))", "self").is_empty());
        assert!(find_sub_15px_font_violations("div().text_size(px(theme.typo.caption_size))", "self").is_empty());
        assert!(find_sub_15px_font_violations(".child(Input::new(inp).text_size(px(theme.typo.ui_size)))", "self").is_empty());
        assert!(find_sub_15px_font_violations(".child(Textarea::new(ta).bordered(false).text_size(px(theme.typo.ui_size)))", "self").is_empty());
        assert!(find_sub_15px_font_violations(".child(TextView::new(tv).style(s).inline_code_style(ic))", "self").is_empty());

        let src_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut files = Vec::new();
        collect_app_prod_rs_files(&src_dir, &mut files);
        files.sort();
        assert!(
            files.len() >= 30,
            "expected to scan all crates/app/src production files, found {}",
            files.len()
        );

        let mut all_violations = Vec::new();
        for path in files {
            let raw = std::fs::read_to_string(&path)
                .unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()));
            let prod = extract_prod_source(&raw);
            let rel = path
                .strip_prefix(&src_dir)
                .unwrap_or(&path)
                .display()
                .to_string();
            all_violations.extend(find_sub_15px_font_violations(&prod, &rel));
        }

        assert!(
            all_violations.is_empty(),
            "Found sub-15px font size usages in crates/app/src:\n{}",
            all_violations.join("\n")
        );
    }

    #[test]
    fn wo_009_main_content_width_preference_roundtrips_clamps_and_persists() {
        // Legacy config without `main_content_width` defaults cleanly to None (720 DIP).
        let legacy = UiPreferences::from_conf_str("prose_size=standard\ndensity=standard\n");
        assert_eq!(legacy.main_content_width, None);
        assert_eq!(legacy.main_content_width_dip(), None);

        // Valid width round-trips; out-of-range values clamp to [480, 3840]; invalid input ignored.
        let mut prefs = UiPreferences::default();
        assert!(prefs.set_main_content_width_dip(Some(960.4)));
        assert_eq!(prefs.main_content_width, Some(960));
        assert!(!prefs.set_main_content_width_dip(Some(960.0)));
        let reparsed = UiPreferences::from_conf_str(&prefs.to_conf_string());
        assert_eq!(reparsed.main_content_width, Some(960));
        assert_eq!(reparsed.main_content_width_dip(), Some(960.0));

        assert_eq!(
            UiPreferences::from_conf_str("main_content_width=240\n").main_content_width,
            Some(480)
        );
        assert_eq!(
            UiPreferences::from_conf_str("main_content_width=9999\n").main_content_width,
            Some(3840)
        );
        assert_eq!(
            UiPreferences::from_conf_str("main_content_width=not-a-number\n").main_content_width,
            None
        );

        // Headless GPUI setter persists immediately to `ui-preferences.conf` and reloads cleanly.
        let unique = format!(
            "sb-wo009-width-pref-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        );
        let temp_dir = std::env::temp_dir().join(unique);
        let theme_path = temp_dir.join(THEME_PREFERENCE_FILE);
        let ui_pref_path = ui_preferences_path_for_theme_path(&theme_path);
        let theme_path_for_app = theme_path.clone();
        let verified = Arc::new(std::sync::Mutex::new(false));
        let verified_flag = Arc::clone(&verified);

        gpui_platform::headless().run(move |cx| {
            gpui_component::init(cx);
            let fonts = FontConfig::detect(cx);
            cx.set_global(GpuiTheme::new(ThemeMode::Dark, fonts));
            init_theme_preference(ThemeMode::Dark, Some(theme_path_for_app), cx);

            assert!(set_main_content_width_preference(Some(1040.0), cx));
            assert_eq!(
                current_ui_preferences(cx).main_content_width_dip(),
                Some(1040.0)
            );
            assert!(!set_main_content_width_preference(Some(1040.0), cx));
            *verified_flag.lock().unwrap() = true;
            cx.spawn(async move |cx| {
                cx.update(|cx| cx.quit());
            })
            .detach();
        });

        assert!(*verified.lock().unwrap());
        let reloaded = load_persisted_ui_preferences(Some(&ui_pref_path))
            .expect("persisted ui-preferences.conf should load");
        assert_eq!(reloaded.main_content_width_dip(), Some(1040.0));

        // Resetting to None persists empty value and reloads as None.
        let theme_path_reset = theme_path.clone();
        gpui_platform::headless().run(move |cx| {
            gpui_component::init(cx);
            let fonts = FontConfig::detect(cx);
            cx.set_global(GpuiTheme::new(ThemeMode::Dark, fonts));
            init_theme_preference(ThemeMode::Dark, Some(theme_path_reset), cx);
            assert_eq!(
                current_ui_preferences(cx).main_content_width_dip(),
                Some(1040.0)
            );
            assert!(set_main_content_width_preference(None, cx));
            cx.spawn(async move |cx| {
                cx.update(|cx| cx.quit());
            })
            .detach();
        });
        let reloaded_reset = load_persisted_ui_preferences(Some(&ui_pref_path))
            .expect("reset ui-preferences.conf should load");
        assert_eq!(reloaded_reset.main_content_width_dip(), None);

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn wo_018_pinned_detached_and_hidden_workspace_preferences_roundtrip_and_legacy_compat() {
        // 1. Legacy ui-preferences.conf without WO-018 keys defaults cleanly to empty sets.
        let legacy = UiPreferences::from_conf_str("prose_size=standard\ndensity=standard\n");
        assert!(legacy.pinned_threads.is_empty());
        assert!(legacy.detached_threads.is_empty());
        assert!(legacy.hidden_workspaces.is_empty());

        // 2. Stable key builders cover local & remote thread references consistently.
        let local_key = local_thread_pref_key("thr-alpha");
        let remote_key = remote_thread_pref_key("host-chaos", "r-beta");
        assert_eq!(local_key, "local:thr-alpha");
        assert_eq!(remote_key, "remote:host-chaos:r-beta");
        let local_ref = ThreadReference::local("thr-alpha", "Alpha", HarnessKind::Codex);
        let remote_ref =
            ThreadReference::remote("host-chaos", "r-beta", "Beta", HarnessKind::Agy);
        assert_eq!(thread_reference_pref_key(&local_ref), local_key);
        assert_eq!(thread_reference_pref_key(&remote_ref), remote_key);

        // 3. Toggle & disk persistence roundtrip via ui-preferences.conf.
        let mut prefs = UiPreferences::default();
        assert!(prefs.toggle_thread_pinned(local_key.clone()));
        assert!(prefs.toggle_thread_pinned(remote_key.clone()));
        assert!(prefs.is_thread_pinned(&local_key));
        assert!(prefs.is_thread_pinned(&remote_key));
        assert_eq!(prefs.pinned_local_thread_ids(), vec!["thr-alpha".to_string()]);
        assert_eq!(
            prefs.pinned_remote_thread_keys(),
            BTreeSet::from([("host-chaos".to_string(), "r-beta".to_string())])
        );

        let local_child = local_thread_pref_key("thr-child-9");
        let remote_child = remote_thread_pref_key("host-eva", "r-child-7");
        assert!(prefs.toggle_thread_detached(local_child.clone()));
        assert!(prefs.toggle_thread_detached(remote_child.clone()));
        assert!(prefs.is_thread_detached(&local_child));
        assert!(prefs.is_thread_detached(&remote_child));

        assert!(prefs.set_workspace_hidden("ws-old".to_string(), true));
        assert!(prefs.is_workspace_hidden("ws-old"));

        let unique = format!(
            "wo-018-prefs-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        );
        let temp_dir = std::env::temp_dir().join(unique);
        let pref_path = temp_dir.join(UI_PREFERENCES_FILE);
        persist_ui_preferences_to_path(&pref_path, &prefs).expect("persist wo-018 prefs");
        let reloaded =
            load_persisted_ui_preferences(Some(&pref_path)).expect("reload wo-018 prefs");
        assert_eq!(reloaded.pinned_threads, prefs.pinned_threads);
        assert_eq!(reloaded.detached_threads, prefs.detached_threads);
        assert_eq!(reloaded.hidden_workspaces, prefs.hidden_workspaces);

        // 4. Unpin / reattach / unhide persist cleanly.
        assert!(!prefs.toggle_thread_pinned(local_key.clone()));
        assert!(!prefs.toggle_thread_detached(remote_child.clone()));
        assert!(prefs.set_workspace_hidden("ws-old".to_string(), false));
        persist_ui_preferences_to_path(&pref_path, &prefs).expect("persist updated wo-018 prefs");
        let reloaded_2 =
            load_persisted_ui_preferences(Some(&pref_path)).expect("reload updated wo-018 prefs");
        assert!(!reloaded_2.is_thread_pinned(&local_key));
        assert!(reloaded_2.is_thread_pinned(&remote_key));
        assert!(reloaded_2.is_thread_detached(&local_child));
        assert!(!reloaded_2.is_thread_detached(&remote_child));
        assert!(!reloaded_2.is_workspace_hidden("ws-old"));

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn wo_024_sidebar_width_preference_roundtrips_clamps_and_persists() {
        // Legacy config without `sidebar_width` defaults cleanly to None (responsive default).
        let legacy = UiPreferences::from_conf_str("prose_size=standard\ndensity=standard\n");
        assert_eq!(legacy.sidebar_width, None);
        assert_eq!(legacy.sidebar_width_dip(), None);

        // Setter normalizes, deduplicates no-op updates, and roundtrips through conf format.
        let mut prefs = UiPreferences::default();
        assert!(prefs.set_sidebar_width_dip(Some(339.6)));
        assert_eq!(prefs.sidebar_width, Some(340));
        assert!(!prefs.set_sidebar_width_dip(Some(340.0)));
        let reparsed = UiPreferences::from_conf_str(&prefs.to_conf_string());
        assert_eq!(reparsed.sidebar_width, Some(340));
        assert_eq!(reparsed.sidebar_width_dip(), Some(340.0));

        // Out-of-range or invalid persisted values clamp safely to [220, 480] or default to None.
        assert_eq!(
            UiPreferences::from_conf_str("sidebar_width=120\n").sidebar_width,
            Some(220)
        );
        assert_eq!(
            UiPreferences::from_conf_str("sidebar_width=900\n").sidebar_width,
            Some(480)
        );
        assert_eq!(
            UiPreferences::from_conf_str("sidebar_width=not-a-number\n").sidebar_width,
            None
        );

        // Disk persistence roundtrip via ui-preferences.conf (set + reset to None).
        let unique = format!(
            "wo-024-sidebar-width-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        );
        let temp_dir = std::env::temp_dir().join(unique);
        let pref_path = temp_dir.join(UI_PREFERENCES_FILE);
        persist_ui_preferences_to_path(&pref_path, &prefs).expect("persist sidebar_width");
        let reloaded = load_persisted_ui_preferences(Some(&pref_path))
            .expect("reload persisted sidebar_width");
        assert_eq!(reloaded.sidebar_width_dip(), Some(340.0));

        assert!(prefs.set_sidebar_width_dip(None));
        assert_eq!(prefs.sidebar_width, None);
        persist_ui_preferences_to_path(&pref_path, &prefs).expect("persist reset sidebar_width");
        let reloaded_reset =
            load_persisted_ui_preferences(Some(&pref_path)).expect("reload reset sidebar_width");
        assert_eq!(reloaded_reset.sidebar_width_dip(), None);
        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn wo_022_bili_config_preferences_roundtrip_and_legacy_compat() {
        // 1. Legacy ui-preferences.conf without any bili_* keys defaults safely:
        //    enabled = false, Managed (port 18787), Pi = true, Agy = false, Codex = false.
        let legacy = UiPreferences::from_conf_str("prose_size=standard\ndensity=standard\n");
        assert!(!legacy.bili_config.enabled);
        assert_eq!(legacy.bili_config.mode, BiliRunMode::Managed);
        assert_eq!(
            legacy.bili_config.managed_port,
            workbench_core::model::DEFAULT_BILI_MANAGED_PORT
        );
        assert_eq!(legacy.bili_config.binary_override, None);
        assert!(legacy.bili_config.is_harness_enabled(HarnessKind::Pi));
        assert!(!legacy.bili_config.is_harness_enabled(HarnessKind::Agy));
        assert!(!legacy.bili_config.is_harness_enabled(HarnessKind::Codex));

        // 2. Roundtrip Managed mode with custom port, binary override, and harness flags.
        let mut prefs = UiPreferences::default();
        assert!(prefs.set_bili_enabled(true));
        assert!(prefs.set_bili_managed_port(18900));
        assert!(prefs.set_bili_binary_override(Some(PathBuf::from("/usr/local/bin/bili"))));
        assert!(prefs.set_bili_harness_enabled(HarnessKind::Agy, true));
        assert!(prefs.set_bili_harness_enabled(HarnessKind::Codex, true));
        assert!(prefs.set_bili_harness_enabled(HarnessKind::Pi, false));

        let reparsed = UiPreferences::from_conf_str(&prefs.to_conf_string());
        assert_eq!(reparsed.bili_config, prefs.bili_config);
        assert!(reparsed.bili_config.enabled);
        assert_eq!(reparsed.bili_config.mode, BiliRunMode::Managed);
        assert_eq!(reparsed.bili_config.managed_port, 18900);
        assert_eq!(
            reparsed.bili_config.binary_override,
            Some(PathBuf::from("/usr/local/bin/bili"))
        );
        assert!(!reparsed.bili_config.is_harness_enabled(HarnessKind::Pi));
        assert!(reparsed.bili_config.is_harness_enabled(HarnessKind::Agy));
        assert!(reparsed.bili_config.is_harness_enabled(HarnessKind::Codex));

        // 3. Roundtrip External mode with endpoint normalization and disk persistence.
        assert!(prefs.set_bili_mode(BiliRunMode::External {
            endpoint: "127.0.0.1:8787/".to_string(),
        }));
        let unique = format!(
            "wo-022-bili-prefs-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        );
        let temp_dir = std::env::temp_dir().join(unique);
        let pref_path = temp_dir.join(UI_PREFERENCES_FILE);
        persist_ui_preferences_to_path(&pref_path, &prefs).expect("persist wo-022 bili prefs");
        let reloaded =
            load_persisted_ui_preferences(Some(&pref_path)).expect("reload wo-022 bili prefs");
        assert_eq!(
            reloaded.bili_config.mode,
            BiliRunMode::External {
                endpoint: "http://127.0.0.1:8787".to_string()
            }
        );
        assert_eq!(reloaded.bili_config, prefs.bili_config);

        // 4. Headless GPUI setters persist immediately and NEVER pollute process-global proxy env.
        let before_https_proxy = std::env::var_os("HTTPS_PROXY");
        let before_ssl_cert = std::env::var_os("SSL_CERT_FILE");
        let before_cloud_code = std::env::var_os("CLOUD_CODE_URL");
        let before_bili_proxy = std::env::var_os("BILI_PROXY_URL");

        let headless_dir = temp_dir.join("headless");
        let theme_path = headless_dir.join(THEME_PREFERENCE_FILE);
        let theme_path_for_app = theme_path.clone();
        let ui_pref_path = ui_preferences_path_for_theme_path(&theme_path);
        gpui_platform::headless().run(move |cx| {
            gpui_component::init(cx);
            let fonts = FontConfig::detect(cx);
            cx.set_global(GpuiTheme::new(ThemeMode::Dark, fonts));
            init_theme_preference(ThemeMode::Dark, Some(theme_path_for_app), cx);

            assert!(set_bili_enabled_preference(true, cx));
            assert!(set_bili_harness_enabled_preference(
                HarnessKind::Codex,
                true,
                cx
            ));
            assert!(set_bili_mode_preference(
                BiliRunMode::External {
                    endpoint: "http://127.0.0.1:9797".to_string()
                },
                cx
            ));
            cx.spawn(async move |cx| {
                cx.update(|cx| cx.quit());
            })
            .detach();
        });

        assert_eq!(std::env::var_os("HTTPS_PROXY"), before_https_proxy);
        assert_eq!(std::env::var_os("SSL_CERT_FILE"), before_ssl_cert);
        assert_eq!(std::env::var_os("CLOUD_CODE_URL"), before_cloud_code);
        assert_eq!(std::env::var_os("BILI_PROXY_URL"), before_bili_proxy);

        let disk_after =
            load_persisted_ui_preferences(Some(&ui_pref_path)).expect("reload headless bili prefs");
        assert!(disk_after.bili_config.enabled);
        assert!(disk_after.bili_config.is_harness_enabled(HarnessKind::Codex));
        assert!(disk_after.bili_config.is_harness_enabled(HarnessKind::Pi));
        assert!(!disk_after.bili_config.is_harness_enabled(HarnessKind::Agy));
        assert_eq!(
            disk_after.bili_config.mode,
            BiliRunMode::External {
                endpoint: "http://127.0.0.1:9797".to_string()
            }
        );

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn wo_029_unread_threads_conf_roundtrips_and_defaults_unknown_outcome_to_done() {
        let mut prefs = UiPreferences::default();
        assert!(prefs.set_thread_unread(local_thread_pref_key("t-1"), TurnOutcome::Done));
        assert!(!prefs.set_thread_unread(local_thread_pref_key("t-1"), TurnOutcome::Done));
        assert!(prefs.set_thread_unread(
            remote_thread_pref_key("ubuntu-lab", "r-2"),
            TurnOutcome::Failed,
        ));

        let serialized = prefs.to_conf_string();
        assert!(serialized.contains("unread_thread=local:t-1|done\n"));
        assert!(serialized.contains("unread_thread=remote:ubuntu-lab:r-2|failed\n"));

        let reparsed = UiPreferences::from_conf_str(&serialized);
        assert_eq!(reparsed.unread_threads, prefs.unread_threads);

        let with_unknown = UiPreferences::from_conf_str(concat!(
            "unread_thread=local:t-unknown|weird\n",
            "unread_thread=local:t-no-pipe\n",
            "unread_thread=local:t-fail|FAILED\n",
        ));
        assert_eq!(
            with_unknown.thread_unread("local:t-unknown"),
            Some(TurnOutcome::Done)
        );
        assert_eq!(
            with_unknown.thread_unread("local:t-no-pipe"),
            Some(TurnOutcome::Done)
        );
        assert_eq!(
            with_unknown.thread_unread("local:t-fail"),
            Some(TurnOutcome::Failed)
        );

        let mut batch = with_unknown;
        assert_eq!(
            batch.clear_threads_unread(&[
                "local:t-unknown".to_string(),
                "local:missing".to_string(),
                "local:t-fail".to_string(),
            ]),
            2
        );
        assert_eq!(batch.unread_threads.len(), 1);
    }

    #[test]
    fn wo_026_session_tabs_preferences_roundtrip_dedup_cap_and_legacy_compat() {
        // Legacy file without 026 keys defaults to Sidebar & empty tabs.
        let legacy = UiPreferences::from_conf_str("prose_size=standard\ndensity=standard\n");
        assert_eq!(legacy.session_nav_mode, SessionNavMode::Sidebar);
        assert!(legacy.session_tabs.is_empty());
        assert_eq!(legacy.session_tab_active, None);

        // Round-trip + dedup + cap 64 + active validation.
        let mut prefs = UiPreferences::default();
        assert!(prefs.set_session_nav_mode(SessionNavMode::Tabs));
        assert!(!prefs.set_session_nav_mode(SessionNavMode::Tabs));
        assert!(prefs.open_session_tab("local:a".into(), None));
        assert!(!prefs.open_session_tab("local:a".into(), None));
        assert!(prefs.open_session_tab("remote:h1:b".into(), Some("local:a")));
        assert!(prefs.set_session_tab_active(Some("remote:h1:b".into())));
        assert!(prefs.set_session_tab_active(Some("local:missing".into())));
        assert_eq!(prefs.session_tab_active.as_deref(), None);
        assert!(!prefs.set_session_tab_active(Some("local:missing".into())));
        assert!(prefs.set_session_tab_active(Some("local:a".into())));

        let conf = prefs.to_conf_string();
        assert!(conf.contains("session_nav_mode=tabs\n"));
        assert!(conf.contains("session_tab=local:a\n"));
        assert!(conf.contains("session_tab=remote:h1:b\n"));
        assert!(conf.contains("session_tab_active=local:a\n"));
        let reparsed = UiPreferences::from_conf_str(&conf);
        assert_eq!(reparsed.session_nav_mode, SessionNavMode::Tabs);
        assert_eq!(
            reparsed.session_tabs,
            vec!["local:a".to_string(), "remote:h1:b".to_string()]
        );
        assert_eq!(reparsed.session_tab_active.as_deref(), Some("local:a"));

        // Invalid active tab in conf is dropped cleanly.
        let stale_active = UiPreferences::from_conf_str(concat!(
            "session_nav_mode=tabs\n",
            "session_tab=local:a\n",
            "session_tab_active=local:gone\n",
        ));
        assert_eq!(stale_active.session_tab_active, None);

        // Cap at MAX_SESSION_TABS (64).
        let mut capped = UiPreferences::default();
        for i in 0..80 {
            let _ = capped.open_session_tab(format!("local:t-{i}"), None);
        }
        assert_eq!(capped.session_tabs.len(), MAX_SESSION_TABS);

        // Replace merges cleanly when target already exists.
        assert!(prefs.replace_session_tab("remote:h1:b", "local:a".into()));
        assert_eq!(prefs.session_tabs, vec!["local:a".to_string()]);
    }

    #[test]
    fn wo_027_wish_slip_colors_meet_wcag_contrast_in_dark_and_light() {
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

        for (mode, slip_bg_rgb) in [
            (ThemeMode::Dark, WISH_SLIP_DARK_BG_RGB),
            (ThemeMode::Light, WISH_SLIP_LIGHT_BG_RGB),
        ] {
            let p = ColorPalette::for_mode(mode);
            let text_ratio = contrast_ratio(p.text, slip_bg_rgb);
            let faint_ratio = contrast_ratio(p.text_faint, slip_bg_rgb);
            let accent_ratio = contrast_ratio(p.accent_ink, slip_bg_rgb);
            assert!(
                text_ratio >= 7.0,
                "mode={mode:?} text contrast on Wish Slip bg too low: {text_ratio:.2}"
            );
            assert!(
                faint_ratio >= 4.5,
                "mode={mode:?} text_faint contrast on Wish Slip bg too low: {faint_ratio:.2}"
            );
            assert!(
                accent_ratio >= 4.5,
                "mode={mode:?} accent_ink contrast on Wish Slip bg too low: {accent_ratio:.2}"
            );

            let theme = GpuiTheme::new(mode, fonts.clone());
            let slip = theme.wish_slip_colors();
            assert_eq!(slip.ribbon_lit, theme.brand);
            assert_eq!(slip.ribbon_ghost, theme.text_ghost);
            assert!(slip.border.a < slip.border_hover.a);
            assert!(slip.border_hover.a < slip.border_focus.a);
        }
    }
}
