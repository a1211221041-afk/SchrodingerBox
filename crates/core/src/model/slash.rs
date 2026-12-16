//! Pure, GPUI-free domain models for unified `/` command completion and lightweight
//! 3-field prompt templates (`V3-10`).
//!
//! Design invariants:
//! - Workspace-cached `agy` native commands let blank/unstarted sessions show `/` completions
//!   without spawning `agy.EXE`.
//! - Conflicting or high-token commands (`/codexhost-delegation`, `/swarm`, `/teamwork`,
//!   `/run-workflow`, `/boost`) are folded by default when browsing, yet remain directly
//!   searchable and selectable when the user types matching keywords.
//! - Local `/` prompt templates support ONLY 3 optional frontmatter fields: `harness`, `model`,
//!   and `thinking` (any Roles-style extra field such as `avatar`, `persona`, `role`, `inherits`
//!   is strictly rejected). Selecting a template populates composer text & config once, and
//!   subsequent edits/deletes never mutate already-sent messages or created sessions.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{HarnessKind, ThinkingLevel};

/// Canonical command names folded into the default-collapsed high-cost/conflicting section.
pub const DEFAULT_FOLDED_AGY_COMMANDS: &[&str] = &[
    "codexhost-delegation",
    "swarm",
    "teamwork",
    "run-workflow",
    "boost",
];

/// Normalizes a slash command name by trimming whitespace and leading `/` characters.
pub fn normalize_slash_command_name(raw: &str) -> String {
    raw.trim().trim_start_matches('/').trim().to_string()
}

/// Validates a local `/` template command name (non-empty, single token without whitespace or `/`).
pub fn validate_slash_template_name(raw: &str) -> Result<String, String> {
    let normalized = normalize_slash_command_name(raw);
    if normalized.is_empty() {
        return Err("模板命令名不能为空".to_string());
    }
    if normalized.len() > 64 {
        return Err("模板命令名不能超过 64 字节".to_string());
    }
    if normalized
        .chars()
        .any(|c| c.is_whitespace() || c == '/' || c == '\\' || c.is_control())
    {
        return Err(format!(
            "模板命令名 '{normalized}' 不能包含空白、斜杠或控制字符"
        ));
    }
    Ok(normalized)
}

/// Returns `true` if `name` belongs to the default-folded conflicting/high-token command group
/// (`/codexhost-delegation`, `/swarm`, `/teamwork`, `/run-workflow`, `/boost`).
pub fn is_folded_agy_command(name: &str) -> bool {
    let normalized = normalize_slash_command_name(name).to_ascii_lowercase();
    let hyphenated = normalized.replace('_', "-");
    DEFAULT_FOLDED_AGY_COMMANDS.contains(&hyphenated.as_str())
}

/// One native `/` command or skill advertised by ACP `available_commands_update`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgySlashCommand {
    /// Canonical command name without leading `/` (e.g. `"plan"`, `"compact"`, `"swarm"`).
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub input_hint: Option<String>,
}

impl AgySlashCommand {
    pub fn new(
        name: impl Into<String>,
        description: impl Into<String>,
        input_hint: Option<String>,
    ) -> Self {
        Self {
            name: normalize_slash_command_name(&name.into()),
            description: description.into().trim().to_string(),
            input_hint: input_hint
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty()),
        }
    }

    pub fn display_command(&self) -> String {
        format!("/{}", self.name)
    }

    pub fn is_folded_by_default(&self) -> bool {
        is_folded_agy_command(&self.name)
    }
}

/// Deduplicates and normalizes a list of ACP slash commands while preserving first-seen order.
pub fn normalize_agy_slash_commands(commands: Vec<AgySlashCommand>) -> Vec<AgySlashCommand> {
    let mut seen = std::collections::BTreeSet::new();
    let mut out = Vec::with_capacity(commands.len());
    for cmd in commands {
        let name = normalize_slash_command_name(&cmd.name);
        if name.is_empty() {
            continue;
        }
        let key = name.to_ascii_lowercase();
        if seen.insert(key) {
            out.push(AgySlashCommand {
                name,
                description: cmd.description.trim().to_string(),
                input_hint: cmd
                    .input_hint
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty()),
            });
        }
    }
    out
}

/// Lightweight user-authored local `/` prompt template (`V3-10`).
///
/// Strictly limited to 3 optional config header fields (`harness`, `model`, `thinking`) —
/// `#[serde(deny_unknown_fields)]` prevents any Roles-style metadata contamination.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SlashPromptTemplate {
    /// Slash command name without leading `/` (e.g. `"review"`).
    pub name: String,
    #[serde(default)]
    pub description: String,
    /// Prompt body inserted into the composer when selected.
    pub body: String,
    /// Optional 1/3 header field: target Harness (`codex` / `pi` / `agy`).
    #[serde(default)]
    pub harness: Option<HarnessKind>,
    /// Optional 2/3 header field: target model ID.
    #[serde(default)]
    pub model: Option<String>,
    /// Optional 3/3 header field: target thinking effort level.
    #[serde(default)]
    pub thinking: Option<ThinkingLevel>,
}

impl SlashPromptTemplate {
    pub fn display_command(&self) -> String {
        format!("/{}", self.name)
    }

    /// Formats a compact badge summary of the optional 3-field header (e.g. `"agy · gemini-2.5-pro · 高"`).
    pub fn config_summary(&self) -> Option<String> {
        let mut parts = Vec::new();
        if let Some(h) = self.harness {
            parts.push(h.label().to_string());
        }
        if let Some(ref m) = self.model
            && !m.trim().is_empty()
        {
            parts.push(m.trim().to_string());
        }
        if let Some(t) = self.thinking {
            parts.push(t.label().to_string());
        }
        (!parts.is_empty()).then(|| parts.join(" · "))
    }

    /// Validates and canonicalizes this template's name, body, and optional 3-field header.
    pub fn validated(self) -> Result<Self, String> {
        let name = validate_slash_template_name(&self.name)?;
        let body = self.body.trim().to_string();
        if body.is_empty() {
            return Err("模板提示词正文不能为空".to_string());
        }
        let model = self
            .model
            .map(|m| m.trim().to_string())
            .filter(|m| !m.is_empty());
        Ok(Self {
            name,
            description: self.description.trim().to_string(),
            body,
            harness: self.harness,
            model,
            thinking: self.thinking,
        })
    }
}

/// Parses a local `/` prompt template from Markdown with an optional strict 3-field YAML-style
/// frontmatter block (`harness`, `model`, `thinking` ONLY).
///
/// Rejects any unknown/role-like frontmatter keys (`avatar`, `persona`, `role`, `inherits`, etc.).
pub fn parse_slash_template_markdown(
    name: &str,
    description: &str,
    raw_markdown: &str,
) -> Result<SlashPromptTemplate, String> {
    let name = validate_slash_template_name(name)?;
    let normalized_newlines = raw_markdown.replace("\r\n", "\n");
    let trimmed_start = normalized_newlines.trim_start_matches('\u{feff}');

    let mut harness: Option<HarnessKind> = None;
    let mut model: Option<String> = None;
    let mut thinking: Option<ThinkingLevel> = None;
    let mut seen_harness = false;
    let mut seen_model = false;
    let mut seen_thinking = false;

    let body = if let Some(after_open) = trimmed_start.strip_prefix("---\n") {
        let mut closing_offset = None;
        let mut offset = 0usize;
        for line in after_open.split_inclusive('\n') {
            let line_no_nl = line.trim_end_matches('\n').trim();
            if line_no_nl == "---" {
                closing_offset = Some((offset, offset + line.len()));
                break;
            }
            offset += line.len();
        }
        let Some((header_end, body_start)) = closing_offset else {
            return Err("模板头缺少闭合分隔符 `---`".to_string());
        };
        let header_block = &after_open[..header_end];
        for (line_idx, raw_line) in header_block.lines().enumerate() {
            let line = raw_line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let Some((raw_key, raw_val)) = line.split_once(':') else {
                return Err(format!(
                    "模板头第 {} 行格式无效（应为 `key: value`）：{line}",
                    line_idx + 1
                ));
            };
            let key = raw_key.trim().to_ascii_lowercase();
            let val = raw_val
                .trim()
                .trim_matches('"')
                .trim_matches('\'')
                .trim();
            match key.as_str() {
                "harness" => {
                    if seen_harness {
                        return Err("模板头重复声明字段 'harness'".to_string());
                    }
                    seen_harness = true;
                    if !val.is_empty() {
                        harness = Some(HarnessKind::from_code(val).ok_or_else(|| {
                            format!(
                                "模板头 harness 值 '{val}' 无效（仅支持 codex / pi / agy）"
                            )
                        })?);
                    }
                }
                "model" => {
                    if seen_model {
                        return Err("模板头重复声明字段 'model'".to_string());
                    }
                    seen_model = true;
                    if !val.is_empty() {
                        model = Some(val.to_string());
                    }
                }
                "thinking" => {
                    if seen_thinking {
                        return Err("模板头重复声明字段 'thinking'".to_string());
                    }
                    seen_thinking = true;
                    if !val.is_empty() {
                        thinking = Some(ThinkingLevel::from_code(val).ok_or_else(|| {
                            format!(
                                "模板头 thinking 值 '{val}' 无效（仅支持 off / low / medium / high / max）"
                            )
                        })?);
                    }
                }
                other => {
                    return Err(format!(
                        "模板头仅支持可选 3 字段 harness / model / thinking，禁止字段 '{other}'"
                    ));
                }
            }
        }
        after_open[body_start..].trim().to_string()
    } else {
        trimmed_start.trim().to_string()
    };

    SlashPromptTemplate {
        name,
        description: description.trim().to_string(),
        body,
        harness,
        model,
        thinking,
    }
    .validated()
}

/// Validates a raw JSON value as a strict [`SlashPromptTemplate`], rejecting any Roles-style
/// extra fields (`avatar`, `persona`, `inherits`, `role`, etc.).
pub fn parse_slash_template_json(raw: &Value) -> Result<SlashPromptTemplate, String> {
    let tpl: SlashPromptTemplate = serde_json::from_value(raw.clone())
        .map_err(|err| format!("模板 JSON 包含非法或不支持的字段：{err}"))?;
    tpl.validated()
}

/// Formats a [`SlashPromptTemplate`] as Markdown with optional 3-field frontmatter.
pub fn format_slash_template_markdown(tpl: &SlashPromptTemplate) -> String {
    let mut header = Vec::new();
    if let Some(h) = tpl.harness {
        header.push(format!("harness: {}", h.code()));
    }
    if let Some(ref m) = tpl.model
        && !m.trim().is_empty()
    {
        header.push(format!("model: {}", m.trim()));
    }
    if let Some(t) = tpl.thinking {
        header.push(format!("thinking: {}", t.code()));
    }
    if header.is_empty() {
        tpl.body.clone()
    } else {
        format!("---\n{}\n---\n\n{}", header.join("\n"), tpl.body)
    }
}

/// Source of the currently projected `agy` native command list.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AgyCommandsSource {
    /// Live commands emitted by the currently running `agy` ACP session.
    LiveSession,
    /// Workspace-level cached commands from SQLite `app_preferences` (zero process spawn).
    WorkspaceCache,
    /// Neither live nor cached commands exist yet for this workspace.
    #[default]
    Empty,
}

impl AgyCommandsSource {
    pub const fn badge_label(self) -> &'static str {
        match self {
            Self::LiveSession => "实时会话",
            Self::WorkspaceCache => "工作区缓存",
            Self::Empty => "暂无缓存",
        }
    }
}

/// Active `/` trigger span detected in composer text at the current cursor byte offset.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlashTriggerMatch {
    /// Byte offset of the triggering `/` character in composer text.
    pub start_byte: usize,
    /// Byte offset of the end of the slash token (usually cursor offset).
    pub end_byte: usize,
    /// Query text immediately following `/` (without leading `/`).
    pub query: String,
}

/// Detects a line-start or word-start `/` completion trigger immediately before `cursor_byte`.
///
/// Examples:
/// - `"/pl"` (cursor=3) -> `Some(SlashTriggerMatch { start_byte: 0, end_byte: 3, query: "pl" })`
/// - `"先执行 /sw"` (cursor=len) -> `Some(..., query: "sw")`
/// - `"https://example.com/a"` -> `None` (`/` is not at line-start or word-start)
pub fn detect_slash_trigger(text: &str, cursor_byte: usize) -> Option<SlashTriggerMatch> {
    let end = cursor_byte.min(text.len());
    if !text.is_char_boundary(end) {
        return None;
    }
    let before = &text[..end];
    let token_start = before
        .char_indices()
        .rev()
        .find_map(|(idx, ch)| ch.is_whitespace().then_some(idx + ch.len_utf8()))
        .unwrap_or(0);
    let token = &before[token_start..];
    let query = token.strip_prefix('/')?;
    // Ignore double-slash paths or URL-like patterns such as `//comment`.
    if query.starts_with('/') {
        return None;
    }
    Some(SlashTriggerMatch {
        start_byte: token_start,
        end_byte: end,
        query: query.to_string(),
    })
}

/// Replaces `trigger` inside `text` with `replacement` and returns `(new_text, new_cursor_byte)`.
pub fn replace_slash_trigger(
    text: &str,
    trigger: &SlashTriggerMatch,
    replacement: &str,
) -> (String, usize) {
    let start = trigger.start_byte.min(text.len());
    let end = trigger.end_byte.min(text.len()).max(start);
    let mut out = String::with_capacity(text.len() - (end - start) + replacement.len());
    out.push_str(&text[..start]);
    out.push_str(replacement);
    let new_cursor = out.len();
    out.push_str(&text[end..]);
    (out, new_cursor)
}

/// Selectable item inside the unified `/` completion menu.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SlashMenuItem {
    LocalTemplate(SlashPromptTemplate),
    AgyCommand {
        command: AgySlashCommand,
        folded: bool,
    },
}

impl SlashMenuItem {
    pub fn command_name(&self) -> &str {
        match self {
            Self::LocalTemplate(tpl) => &tpl.name,
            Self::AgyCommand { command, .. } => &command.name,
        }
    }

    pub fn is_folded(&self) -> bool {
        matches!(self, Self::AgyCommand { folded: true, .. })
    }
}

/// Filtered, grouped projection of the unified `/` menu ready for rendering and keyboard navigation.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SlashMenuProjection {
    pub query: String,
    pub agy_source: AgyCommandsSource,
    pub local_templates: Vec<SlashPromptTemplate>,
    pub agy_commands: Vec<AgySlashCommand>,
    pub folded_commands: Vec<AgySlashCommand>,
    /// True when folded commands are currently visible (either manually expanded or matched by search).
    pub folded_visible: bool,
}

impl SlashMenuProjection {
    /// Builds the grouped `/` menu projection from local templates and `agy` commands.
    ///
    /// Invariant:
    /// - When `query` is empty and `folded_manually_expanded == false`, conflicting/high-token
    ///   commands remain in `folded_commands` with `folded_visible == false`.
    /// - When `query` is non-empty, matching commands in `folded_commands` become visible
    ///   (`folded_visible == true`) so users can directly search and select `/swarm`, `/boost`, etc.
    pub fn build(
        query: &str,
        templates: &[SlashPromptTemplate],
        agy_commands: &[AgySlashCommand],
        agy_source: AgyCommandsSource,
        folded_manually_expanded: bool,
    ) -> Self {
        let q = normalize_slash_command_name(query).to_ascii_lowercase();
        let has_query = !q.is_empty();

        let mut local_matches: Vec<(u8, &SlashPromptTemplate)> = templates
            .iter()
            .filter_map(|tpl| {
                match_rank(&q, &tpl.name, &tpl.description).map(|rank| (rank, tpl))
            })
            .collect();
        local_matches.sort_by(|a, b| {
            a.0.cmp(&b.0)
                .then_with(|| a.1.name.to_ascii_lowercase().cmp(&b.1.name.to_ascii_lowercase()))
        });
        let local_templates = local_matches.into_iter().map(|(_, t)| t.clone()).collect();

        let mut regular_matches: Vec<(u8, &AgySlashCommand)> = Vec::new();
        let mut folded_matches: Vec<(u8, &AgySlashCommand)> = Vec::new();
        for cmd in agy_commands {
            let Some(rank) = match_rank(&q, &cmd.name, &cmd.description) else {
                continue;
            };
            if cmd.is_folded_by_default() {
                folded_matches.push((rank, cmd));
            } else {
                regular_matches.push((rank, cmd));
            }
        }
        regular_matches.sort_by(|a, b| {
            a.0.cmp(&b.0)
                .then_with(|| a.1.name.to_ascii_lowercase().cmp(&b.1.name.to_ascii_lowercase()))
        });
        folded_matches.sort_by(|a, b| {
            a.0.cmp(&b.0)
                .then_with(|| a.1.name.to_ascii_lowercase().cmp(&b.1.name.to_ascii_lowercase()))
        });

        let agy_commands: Vec<AgySlashCommand> =
            regular_matches.into_iter().map(|(_, c)| c.clone()).collect();
        let folded_commands: Vec<AgySlashCommand> =
            folded_matches.into_iter().map(|(_, c)| c.clone()).collect();
        let folded_visible = !folded_commands.is_empty() && (has_query || folded_manually_expanded);

        Self {
            query: q,
            agy_source,
            local_templates,
            agy_commands,
            folded_commands,
            folded_visible,
        }
    }

    /// Returns the flat ordered list of currently selectable items for Up/Down/Enter/Tab navigation.
    pub fn selectable_items(&self) -> Vec<SlashMenuItem> {
        let mut items = Vec::with_capacity(
            self.local_templates.len()
                + self.agy_commands.len()
                + if self.folded_visible {
                    self.folded_commands.len()
                } else {
                    0
                },
        );
        for tpl in &self.local_templates {
            items.push(SlashMenuItem::LocalTemplate(tpl.clone()));
        }
        for cmd in &self.agy_commands {
            items.push(SlashMenuItem::AgyCommand {
                command: cmd.clone(),
                folded: false,
            });
        }
        if self.folded_visible {
            for cmd in &self.folded_commands {
                items.push(SlashMenuItem::AgyCommand {
                    command: cmd.clone(),
                    folded: true,
                });
            }
        }
        items
    }

    pub fn is_empty(&self) -> bool {
        self.local_templates.is_empty()
            && self.agy_commands.is_empty()
            && self.folded_commands.is_empty()
    }
}

fn match_rank(query_lower: &str, name: &str, description: &str) -> Option<u8> {
    if query_lower.is_empty() {
        return Some(0);
    }
    let name_lower = name.to_ascii_lowercase();
    if name_lower == query_lower {
        return Some(0);
    }
    if name_lower.starts_with(query_lower) {
        return Some(1);
    }
    if name_lower.contains(query_lower) {
        return Some(2);
    }
    if description.to_ascii_lowercase().contains(query_lower) {
        return Some(3);
    }
    None
}

/// Outcome returned when applying a [`SlashPromptTemplate`] to the composer dock.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApplySlashTemplateOutcome {
    pub body: String,
    pub applied_harness: Option<HarnessKind>,
    pub applied_model: Option<String>,
    pub applied_thinking: Option<ThinkingLevel>,
    /// Optional non-blocking notice (e.g. when a template specifies a different harness while
    /// composing inside an existing thread whose harness is fixed).
    pub notice: Option<String>,
}

/// Pure keyboard decision function for the `/` completion overlay protecting Microsoft Pinyin IME.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SlashKeyAction {
    /// IME is composing or slash overlay is closed: never intercept.
    PassThrough,
    MovePrev,
    MoveNext,
    AcceptSelected,
    Dismiss,
}

/// Determines how a keydown event should be handled when the `/` overlay may be active.
///
/// Precedence invariant: `is_composing == true` ALWAYS returns [`SlashKeyAction::PassThrough`].
pub fn decide_slash_key_action(
    slash_menu_open: bool,
    is_composing: bool,
    has_selectable_items: bool,
    key: &str,
    shift_held: bool,
    ctrl_or_alt_held: bool,
) -> SlashKeyAction {
    if !slash_menu_open || is_composing || ctrl_or_alt_held {
        return SlashKeyAction::PassThrough;
    }
    if key.eq_ignore_ascii_case("escape") {
        return SlashKeyAction::Dismiss;
    }
    if !has_selectable_items {
        return SlashKeyAction::PassThrough;
    }
    if key.eq_ignore_ascii_case("up") {
        SlashKeyAction::MovePrev
    } else if key.eq_ignore_ascii_case("down") {
        SlashKeyAction::MoveNext
    } else if key.eq_ignore_ascii_case("tab") || (key.eq_ignore_ascii_case("enter") && !shift_held)
    {
        SlashKeyAction::AcceptSelected
    } else {
        SlashKeyAction::PassThrough
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folded_commands_hidden_by_default_but_matchable_via_search() {
        let cmds = vec![
            AgySlashCommand::new("plan", "Enter plan mode", None),
            AgySlashCommand::new("compact", "Compact context", None),
            AgySlashCommand::new("codexhost-delegation", "Delegate sub-session", None),
            AgySlashCommand::new("swarm", "Launch multi-agent swarm", None),
            AgySlashCommand::new("teamwork", "Start teamwork mode", None),
            AgySlashCommand::new("run-workflow", "Run python workflow", None),
            AgySlashCommand::new("boost", "Deep multi-perspective boost", None),
        ];

        // Browse mode (empty query, folded not expanded): all 5 high-cost commands stay folded.
        let browse = SlashMenuProjection::build(
            "",
            &[],
            &cmds,
            AgyCommandsSource::WorkspaceCache,
            false,
        );
        assert_eq!(browse.agy_commands.len(), 2);
        assert_eq!(browse.folded_commands.len(), 5);
        assert!(!browse.folded_visible);
        let visible_items = browse.selectable_items();
        let visible_names: Vec<&str> = visible_items
            .iter()
            .map(SlashMenuItem::command_name)
            .collect();
        assert_eq!(visible_names, vec!["compact", "plan"]);

        // Explicit search hits each folded command directly!
        for target in DEFAULT_FOLDED_AGY_COMMANDS {
            let search = SlashMenuProjection::build(
                target,
                &[],
                &cmds,
                AgyCommandsSource::WorkspaceCache,
                false,
            );
            assert!(
                search.folded_visible,
                "explicit search for '{target}' must auto-expand folded match"
            );
            let search_items = search.selectable_items();
            let hits: Vec<&str> = search_items
                .iter()
                .map(SlashMenuItem::command_name)
                .collect();
            assert!(
                hits.contains(target),
                "expected '{target}' in search hits, got {hits:?}"
            );
        }
    }

    #[test]
    fn template_frontmatter_and_json_strictly_enforce_3_fields_and_reject_roles_fields() {
        let valid_md = "---\nharness: agy\nmodel: gemini-4-neon\nthinking: high\n---\n\n请按架构清单逐项评审当前变更。";
        let tpl = parse_slash_template_markdown("review", "代码评审", valid_md)
            .expect("valid 3-field template");
        assert_eq!(tpl.name, "review");
        assert_eq!(tpl.harness, Some(HarnessKind::Agy));
        assert_eq!(tpl.model.as_deref(), Some("gemini-4-neon"));
        assert_eq!(tpl.thinking, Some(ThinkingLevel::High));
        assert_eq!(tpl.body, "请按架构清单逐项评审当前变更。");

        // Round-trip formatting preserves all 3 fields cleanly.
        let formatted = format_slash_template_markdown(&tpl);
        let reparsed = parse_slash_template_markdown("review", "代码评审", &formatted)
            .expect("round-trip parse");
        assert_eq!(reparsed, tpl);

        // Reject Roles-style fields in Markdown frontmatter.
        for forbidden in [
            "avatar: builtin:otter",
            "persona: strict reviewer",
            "role: architect",
            "inherits: base-role",
            "accentColor: amber",
            "system_prompt: override",
        ] {
            let bad_md = format!("---\nharness: codex\n{forbidden}\n---\n\n正文");
            let err = parse_slash_template_markdown("bad", "", &bad_md)
                .expect_err("must reject non-3-field header");
            assert!(
                err.contains("仅支持可选 3 字段"),
                "unexpected error for `{forbidden}`: {err}"
            );
        }

        // Reject Roles-style fields in JSON deserialization as well.
        let bad_json = serde_json::json!({
            "name": "bad-role",
            "body": "hello",
            "harness": "Agy",
            "avatar": "builtin:cat",
            "persona": "cat"
        });
        assert!(parse_slash_template_json(&bad_json).is_err());
    }

    #[test]
    fn slash_trigger_detection_and_ime_guard_rules() {
        assert_eq!(
            detect_slash_trigger("/sw", 3),
            Some(SlashTriggerMatch {
                start_byte: 0,
                end_byte: 3,
                query: "sw".into(),
            })
        );
        assert_eq!(
            detect_slash_trigger("请运行 /boost", "请运行 /boost".len()),
            Some(SlashTriggerMatch {
                start_byte: "请运行 ".len(),
                end_byte: "请运行 /boost".len(),
                query: "boost".into(),
            })
        );
        assert_eq!(detect_slash_trigger("https://example.com/path", 24), None);
        assert_eq!(detect_slash_trigger("//comment", 9), None);

        // IME composing ALWAYS passes through even when slash menu is open!
        for key in ["enter", "tab", "up", "down", "escape"] {
            assert_eq!(
                decide_slash_key_action(true, true, true, key, false, false),
                SlashKeyAction::PassThrough,
                "IME composing must never be intercepted on key `{key}`"
            );
        }
        assert_eq!(
            decide_slash_key_action(true, false, true, "enter", false, false),
            SlashKeyAction::AcceptSelected
        );
        assert_eq!(
            decide_slash_key_action(true, false, true, "enter", true, false),
            SlashKeyAction::PassThrough
        );
        assert_eq!(
            decide_slash_key_action(true, false, true, "tab", false, false),
            SlashKeyAction::AcceptSelected
        );
        assert_eq!(
            decide_slash_key_action(true, false, true, "up", false, false),
            SlashKeyAction::MovePrev
        );
        assert_eq!(
            decide_slash_key_action(true, false, true, "down", false, false),
            SlashKeyAction::MoveNext
        );
        assert_eq!(
            decide_slash_key_action(true, false, true, "escape", false, false),
            SlashKeyAction::Dismiss
        );
    }
}
