//! Inline horizontally-scrollable Markdown table component and root-level fullscreen
//! `TableLightbox` modal (`WO-013`).
//!
//! Why a custom `MarkdownExtensions` block renderer for GFM tables:
//! `gpui-base` 0.13's built-in `BlockNode::Table` uses `horizontal_scroll_area`, which renders no
//! visible horizontal scrollbar and ignores `Shift + vertical wheel`, making wide tables appear
//! hard-clipped on standard desktop mice. Intercepting `mdast::Node::Table` through
//! `TextView::markdown_extensions` keeps a single `Entity<TextViewState>` per message (preserving
//! streaming, annotations, `RangeHighlight`, and cross-paragraph selection) while wrapping each
//! rendered table in:
//! - A lightweight header bar with table dimensions and a "全屏查看表格" button;
//! - A horizontal scroll viewport with visible `Scrollbar::horizontal`, native horizontal wheel,
//!   and `Shift + vertical wheel` support that never hijacks normal vertical transcript scrolling;
//! - A root-level darkroom `TableLightbox` supporting smooth vertical + horizontal scrolling,
//!   selectable text (`Ctrl+C`), `Esc` / backdrop dismissal, and prior focus restoration.

use std::ops::Range;

use gpui::{
    App, AppContext as _, Bounds, ClipboardItem, ContentMask, Context, Element, ElementId, Entity,
    FocusHandle, GlobalElementId, Hitbox, HitboxBehavior, InspectorElementId, InteractiveElement,
    IntoElement, KeyDownEvent, LayoutId, Modifiers, MouseButton, ParentElement, Pixels, Position,
    Render, ScrollEvent, ScrollHandle, SharedString, StatefulInteractiveElement, Style, Styled,
    WeakEntity, Window, div, point, prelude::FluentBuilder as _, px, relative, rems, svg,
};
use gpui_base::{
    FocusTrapElement as _, GlobalState, Scrollbar, ScrollbarAxis, ScrollbarHandle as _,
    ScrollbarMode, TextSelection, text::markdown_ast as mdast,
};
use gpui_component::text::{
    MarkdownExtensions, MarkdownNode, MarkdownParseContext, TextView, TextViewState, TextViewStyle,
};
use gpui_component::tooltip::Tooltip;
use gpui_kit_assets::IconName;
use workbench_core::model::parse_workbench_anchor_url;

use crate::layout::WorkbenchShell;
use crate::theme::GpuiTheme;

/// Stable custom block name registered with `gpui-base`'s `MarkdownExtensions`.
pub const WORKBENCH_TABLE_BLOCK_NAME: &str = "workbench-table";

/// Constant parser revision so rebuilding per-frame render closures never forces a document reparse.
pub const WORKBENCH_TABLE_PARSER_REVISION: u64 = 13;

/// Parsed GFM table snapshot carried by [`MarkdownNode`] and handed to [`TableLightbox`].
#[derive(Debug, Clone, PartialEq)]
pub struct ParsedTableBlock {
    /// Original GFM Markdown source for this table (preserves bold/italic/code/links/alignments).
    pub markdown: SharedString,
    /// Plain-text representation (`\t`-delimited cells, `\n`-delimited rows) used by `MarkdownNode::text`
    /// so cross-table selection/copy never drops table contents.
    pub plain_text: SharedString,
    /// Header cell plain text.
    pub headers: Vec<String>,
    /// Body rows as plain text cells.
    pub rows: Vec<Vec<String>>,
    /// Number of columns across header and body rows.
    pub col_count: usize,
    /// Number of body rows (excluding header row).
    pub body_row_count: usize,
    /// Preferred minimum track width in DIP for inline conversation rendering.
    pub inline_preferred_width_px: f32,
    /// Preferred minimum track width in DIP for fullscreen lightbox rendering.
    pub fullscreen_preferred_width_px: f32,
    /// Optional UTF-8 byte span inside the parent Markdown document.
    pub span: Option<Range<usize>>,
}

impl ParsedTableBlock {
    /// Compact dimension label (e.g. `"6 列 · 14 行"`).
    pub fn dimensions_label(&self) -> String {
        format!("{} 列 · {} 行", self.col_count, self.body_row_count)
    }
}

/// Conservative check for whether a Markdown string may contain a GFM table.
/// Used to avoid attaching custom `MarkdownExtensions` on ordinary prose-only messages.
pub fn text_may_contain_table(text: &str) -> bool {
    text.contains('|') && text.contains('\n')
}

/// Extracts plain text from an `mdast::Node` subtree for width estimation and metadata.
fn collect_mdast_plain_text(node: &mdast::Node, out: &mut String) {
    match node {
        mdast::Node::Text(v) => out.push_str(&v.value),
        mdast::Node::InlineCode(v) => out.push_str(&v.value),
        mdast::Node::InlineMath(v) => out.push_str(&v.value),
        mdast::Node::Break(_) => out.push(' '),
        mdast::Node::Image(v) => out.push_str(&v.alt),
        mdast::Node::Html(v) => out.push_str(&v.value),
        _ => {
            if let Some(children) = node.children() {
                for child in children {
                    collect_mdast_plain_text(child, out);
                }
            }
        }
    }
}

fn serialize_fallback_gfm_table(
    align: &[mdast::AlignKind],
    headers: &[String],
    rows: &[Vec<String>],
) -> String {
    let col_count = headers
        .len()
        .max(rows.iter().map(Vec::len).max().unwrap_or(0));
    if col_count == 0 {
        return String::new();
    }
    let escape_cell = |s: &str| s.trim().replace('\n', " ").replace('|', "\\|");
    let mut lines = Vec::with_capacity(rows.len() + 2);

    let header_cells: Vec<String> = (0..col_count)
        .map(|ix| headers.get(ix).map(|s| escape_cell(s)).unwrap_or_default())
        .collect();
    lines.push(format!("| {} |", header_cells.join(" | ")));

    let delim_cells: Vec<&str> = (0..col_count)
        .map(|ix| match align.get(ix).copied().unwrap_or(mdast::AlignKind::None) {
            mdast::AlignKind::None | mdast::AlignKind::Left => ":--",
            mdast::AlignKind::Center => ":-:",
            mdast::AlignKind::Right => "--:",
        })
        .collect();
    lines.push(format!("| {} |", delim_cells.join(" | ")));

    for row in rows {
        let row_cells: Vec<String> = (0..col_count)
            .map(|ix| row.get(ix).map(|s| escape_cell(s)).unwrap_or_default())
            .collect();
        lines.push(format!("| {} |", row_cells.join(" | ")));
    }
    lines.join("\n")
}

/// Estimates visual single-line width (in DIP) of cell text at `font_px` with CJK awareness.
fn estimate_text_width_px(text: &str, font_px: f32) -> f32 {
    let mut units = 0.0_f32;
    for ch in text.chars() {
        units += if ch.is_ascii() {
            if ch.is_ascii_uppercase() || matches!(ch, 'm' | 'w' | 'M' | 'W' | '@' | '%' | '#') {
                0.68
            } else if ch == ' ' || matches!(ch, 'i' | 'l' | 'I' | '1' | '.' | ',' | ':' | ';') {
                0.42
            } else {
                0.58
            }
        } else {
            // CJK ideographs, full-width punctuation, and emoji take ~1 em.
            1.02
        };
    }
    units * font_px
}

/// Computes preferred table track width in DIP from column contents.
///
/// - Short columns keep their full content width (min `72px`) so compact columns like `"状态"` or
///   `"WO-013"` never wrap awkwardly mid-word.
/// - Long columns wrap gracefully to ~`wrap_lines` lines within `[min_wrap_col_px, max_col_px]`
///   so one verbose description cell does not stretch the horizontal scroll track to thousands of px.
/// - When the resulting width fits inside the viewport, the container's `min_w_full()` keeps the
///   table at natural full width with no horizontal overflow and no scrollbar.
pub fn estimate_table_preferred_width_px(
    headers: &[String],
    rows: &[Vec<String>],
    cell_font_px: f32,
    wrap_lines: f32,
    min_wrap_col_px: f32,
    max_col_px: f32,
) -> f32 {
    const CELL_PAD_X: f32 = 24.0;
    const CELL_BORDER_PX: f32 = 1.0;
    const TABLE_BORDER_PX: f32 = 2.0;
    const MIN_SHORT_COL_PX: f32 = 72.0;

    let col_count = headers
        .len()
        .max(rows.iter().map(Vec::len).max().unwrap_or(0));
    if col_count == 0 {
        return 0.0;
    }

    let mut total = TABLE_BORDER_PX;
    for col in 0..col_count {
        let mut max_text_px = headers
            .get(col)
            .map(|h| estimate_text_width_px(h.trim(), cell_font_px) * 1.06)
            .unwrap_or(0.0);
        for row in rows {
            if let Some(cell) = row.get(col) {
                let w = estimate_text_width_px(cell.trim(), cell_font_px);
                if w > max_text_px {
                    max_text_px = w;
                }
            }
        }
        let divider = if col + 1 < col_count {
            CELL_BORDER_PX
        } else {
            0.0
        };
        let content_w = (max_text_px + CELL_PAD_X + divider).max(MIN_SHORT_COL_PX);
        let col_w = if content_w <= min_wrap_col_px {
            content_w
        } else {
            (content_w / wrap_lines)
                .clamp(min_wrap_col_px, max_col_px)
                .min(content_w)
        };
        total += col_w.ceil();
    }
    total
}

/// Formats table header and body rows into tab-delimited plain text so cross-table selection
/// and clipboard copy retain complete table content.
pub fn format_table_plain_text(headers: &[String], rows: &[Vec<String>]) -> String {
    let mut lines = Vec::with_capacity(rows.len() + 1);
    let header_line = headers
        .iter()
        .map(|cell| cell.trim().replace('\n', " "))
        .collect::<Vec<_>>()
        .join("\t");
    if !header_line.trim().is_empty() {
        lines.push(header_line);
    }
    for row in rows {
        let row_line = row
            .iter()
            .map(|cell| cell.trim().replace('\n', " "))
            .collect::<Vec<_>>()
            .join("\t");
        if !row_line.trim().is_empty() {
            lines.push(row_line);
        }
    }
    lines.join("\n")
}

/// Extracts a [`ParsedTableBlock`] from a GFM `mdast::Table` AST node.
pub fn extract_parsed_table_from_mdast(
    table: &mdast::Table,
    node_source: Option<&str>,
    span: Option<Range<usize>>,
) -> Option<ParsedTableBlock> {
    let mut parsed_rows: Vec<Vec<String>> = Vec::with_capacity(table.children.len());
    for child in &table.children {
        if let mdast::Node::TableRow(row) = child {
            let mut cells = Vec::with_capacity(row.children.len());
            for cell in &row.children {
                let mut text = String::new();
                collect_mdast_plain_text(cell, &mut text);
                cells.push(text.trim().to_string());
            }
            parsed_rows.push(cells);
        }
    }

    let headers = if parsed_rows.is_empty() {
        Vec::new()
    } else {
        parsed_rows.remove(0)
    };
    let rows = parsed_rows;
    let col_count = headers
        .len()
        .max(rows.iter().map(Vec::len).max().unwrap_or(0));
    if col_count == 0 {
        return None;
    }

    let source_markdown = node_source
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .unwrap_or_else(|| serialize_fallback_gfm_table(&table.align, &headers, &rows));
    let plain_text = format_table_plain_text(&headers, &rows);

    let inline_preferred_width_px =
        estimate_table_preferred_width_px(&headers, &rows, 14.0, 1.85, 148.0, 380.0);
    let fullscreen_preferred_width_px =
        estimate_table_preferred_width_px(&headers, &rows, 14.5, 1.30, 172.0, 560.0);

    Some(ParsedTableBlock {
        markdown: SharedString::from(source_markdown),
        plain_text: SharedString::from(plain_text),
        body_row_count: rows.len(),
        headers,
        rows,
        col_count,
        inline_preferred_width_px,
        fullscreen_preferred_width_px,
        span,
    })
}

/// Custom `mdast` block parser that intercepts `mdast::Node::Table` nodes and returns a
/// [`MarkdownNode`] carrying [`ParsedTableBlock`].
pub fn parse_markdown_table_node(
    node: &mdast::Node,
    parse_cx: &MarkdownParseContext<'_>,
) -> Option<MarkdownNode> {
    let mdast::Node::Table(table) = node else {
        return None;
    };

    let span = node
        .position()
        .map(|pos| (parse_cx.offset() + pos.start.offset)..(parse_cx.offset() + pos.end.offset));
    let data = extract_parsed_table_from_mdast(table, parse_cx.node_source(node), span)?;
    let plain_text = data.plain_text.clone();
    let source_markdown = data.markdown.clone();

    // Populate both plain text and Markdown on the custom block node so dragging a selection
    // from prose above the table across to prose below preserves the full table in the clipboard.
    Some(
        MarkdownNode::new(WORKBENCH_TABLE_BLOCK_NAME, data)
            .text(plain_text)
            .markdown(source_markdown),
    )
}

/// Builds the inner `TextViewStyle` for a table rendered inside our custom scroll viewport.
/// Disables `gpui-base`'s built-in scrollbar-less `horizontal_scroll_area` (`table.overflow.x = None`)
/// so our outer viewport owns both horizontal scrolling and visible scrollbars cleanly.
pub fn table_inner_text_view_style(theme: &GpuiTheme) -> TextViewStyle {
    let mut style = theme.markdown_text_view_style();
    style.table.overflow.x = None;
    style.paragraph_gap = rems(0.);
    style
}

/// Pure routing decision for horizontal wheel / `Shift + wheel` events over an inline table.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum HorizontalWheelDecision {
    /// Do not consume; let the parent transcript scroller handle the event normally.
    BubbleToParent,
    /// Scroll the horizontal container by `delta_x` (in pixels) and consume the event.
    ScrollHorizontal(f32),
    /// Event was an explicit horizontal scroll or `Shift + wheel` over an overflowing table that
    /// has already reached its edge; consume so it does not cause an accidental vertical jump.
    ConsumeAtEdge,
}

/// Decides how a wheel event over an inline table should be routed.
///
/// Rules:
/// 1. If the table does not overflow horizontally (`max_scroll_x <= 0.5`), ALWAYS bubble to parent.
/// 2. If `Shift` is held and vertical wheel delta is non-zero (with zero horizontal delta), map
///    vertical delta onto horizontal scroll (`Shift + wheel`).
/// 3. If horizontal delta is non-zero and horizontal-dominant (`|dx| >= |dy|`), scroll horizontally.
/// 4. Plain vertical wheel (no `Shift`, `|dy| > |dx|`) ALWAYS bubbles to the parent transcript list.
pub fn decide_inline_table_wheel(
    delta_x: f32,
    delta_y: f32,
    modifiers: Modifiers,
    current_offset_x: f32,
    max_scroll_x: f32,
) -> HorizontalWheelDecision {
    if max_scroll_x <= 0.5 || !delta_x.is_finite() || !delta_y.is_finite() {
        return HorizontalWheelDecision::BubbleToParent;
    }

    let effective_dx = if modifiers.shift && delta_x.abs() < 0.01 && delta_y.abs() >= 0.01 {
        delta_y
    } else if delta_x.abs() >= 0.01 && delta_x.abs() >= delta_y.abs() {
        delta_x
    } else {
        return HorizontalWheelDecision::BubbleToParent;
    };

    let current = current_offset_x.clamp(-max_scroll_x, 0.0);
    let next = (current + effective_dx).clamp(-max_scroll_x, 0.0);
    if (next - current).abs() < 0.01 {
        HorizontalWheelDecision::ConsumeAtEdge
    } else {
        HorizontalWheelDecision::ScrollHorizontal(next - current)
    }
}

/// Capture-phase wheel handler overlay for inline tables.
///
/// Mirrors `gpui_base::ScrollableMask` with two key upgrades:
/// - Supports `Shift + vertical wheel` in addition to native horizontal wheel / trackpad swipe;
/// - Never intercepts plain vertical wheel events, keeping parent transcript scrolling 100% smooth.
struct TableHorizontalWheelArea {
    id: ElementId,
    scroll_handle: ScrollHandle,
}

impl TableHorizontalWheelArea {
    fn new(id: impl Into<ElementId>, scroll_handle: &ScrollHandle) -> Self {
        Self {
            id: id.into(),
            scroll_handle: scroll_handle.clone(),
        }
    }
}

impl Element for TableHorizontalWheelArea {
    type RequestLayoutState = ();
    type PrepaintState = Hitbox;

    fn id(&self) -> Option<ElementId> {
        Some(self.id.clone())
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let mut style = Style::default();
        style.position = Position::Absolute;
        style.inset.top = px(0.).into();
        style.inset.left = px(0.).into();
        style.size.width = relative(1.).into();
        style.size.height = relative(1.).into();
        (window.request_layout(style, None, cx), ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut Self::RequestLayoutState,
        window: &mut Window,
        _: &mut App,
    ) -> Self::PrepaintState {
        window.insert_hitbox(bounds, HitboxBehavior::Normal)
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        _: &mut Self::RequestLayoutState,
        hitbox: &mut Self::PrepaintState,
        window: &mut Window,
        _: &mut App,
    ) {
        let line_height = window.line_height();
        let bounds = hitbox.bounds;
        let view_id = window.current_view();
        let scroll_handle = self.scroll_handle.clone();
        let hitbox_id = hitbox.id;

        window.with_content_mask(Some(ContentMask { bounds }), |window| {
            window.on_mouse_event(move |event: &ScrollEvent, phase, window, cx| {
                if !(phase.capture() && hitbox_id.should_handle_scroll(window)) {
                    return;
                }
                let max_scroll_x = f32::from(
                    (scroll_handle.content_size().width
                        - scroll_handle.viewport_bounds().size.width)
                        .max(px(0.)),
                );
                let delta = event.delta.pixel_delta(line_height);
                let offset = scroll_handle.offset();
                match decide_inline_table_wheel(
                    f32::from(delta.x),
                    f32::from(delta.y),
                    event.modifiers,
                    f32::from(offset.x),
                    max_scroll_x,
                ) {
                    HorizontalWheelDecision::BubbleToParent => {}
                    HorizontalWheelDecision::ScrollHorizontal(step_x) => {
                        let next_x = (f32::from(offset.x) + step_x).clamp(-max_scroll_x, 0.0);
                        scroll_handle.set_offset(point(px(next_x), offset.y));
                        cx.notify(view_id);
                        cx.stop_propagation();
                    }
                    HorizontalWheelDecision::ConsumeAtEdge => {
                        cx.stop_propagation();
                    }
                }
            });
        });
    }
}

/// Capture-phase `Shift + vertical wheel` -> horizontal scroll adapter for the bidirectional
/// fullscreen [`TableLightbox`] viewport. Native vertical and horizontal wheel events continue
/// directly into GPUI's `overflow_scroll` viewport untouched.
struct LightboxShiftWheelArea {
    id: ElementId,
    scroll_handle: ScrollHandle,
}

impl LightboxShiftWheelArea {
    fn new(id: impl Into<ElementId>, scroll_handle: &ScrollHandle) -> Self {
        Self {
            id: id.into(),
            scroll_handle: scroll_handle.clone(),
        }
    }
}

impl Element for LightboxShiftWheelArea {
    type RequestLayoutState = ();
    type PrepaintState = Hitbox;

    fn id(&self) -> Option<ElementId> {
        Some(self.id.clone())
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let mut style = Style::default();
        style.position = Position::Absolute;
        style.inset.top = px(0.).into();
        style.inset.left = px(0.).into();
        style.size.width = relative(1.).into();
        style.size.height = relative(1.).into();
        (window.request_layout(style, None, cx), ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut Self::RequestLayoutState,
        window: &mut Window,
        _: &mut App,
    ) -> Self::PrepaintState {
        window.insert_hitbox(bounds, HitboxBehavior::Normal)
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        _: &mut Self::RequestLayoutState,
        hitbox: &mut Self::PrepaintState,
        window: &mut Window,
        _: &mut App,
    ) {
        let line_height = window.line_height();
        let bounds = hitbox.bounds;
        let view_id = window.current_view();
        let scroll_handle = self.scroll_handle.clone();
        let hitbox_id = hitbox.id;

        window.with_content_mask(Some(ContentMask { bounds }), |window| {
            window.on_mouse_event(move |event: &ScrollEvent, phase, window, cx| {
                if !(phase.capture() && hitbox_id.should_handle_scroll(window)) {
                    return;
                }
                let delta = event.delta.pixel_delta(line_height);
                // Only intercept explicit `Shift + vertical wheel` (when delta.x is zero).
                if !event.modifiers.shift || delta.x != px(0.) || delta.y == px(0.) {
                    return;
                }
                let max_scroll_x = f32::from(
                    (scroll_handle.content_size().width
                        - scroll_handle.viewport_bounds().size.width)
                        .max(px(0.)),
                );
                if max_scroll_x <= 0.5 {
                    return;
                }
                let offset = scroll_handle.offset();
                let next_x = (f32::from(offset.x) + f32::from(delta.y)).clamp(-max_scroll_x, 0.0);
                scroll_handle.set_offset(point(px(next_x), offset.y));
                cx.notify(view_id);
                cx.stop_propagation();
            });
        });
    }
}

/// Cached inner state for one inline Markdown table block inside a message.
struct InlineTableBlockState {
    markdown: SharedString,
    text_view: Entity<TextViewState>,
    scroll_handle: ScrollHandle,
}

/// Builds `MarkdownExtensions` that render every GFM table inside a transcript `TextView` with:
/// - Visible horizontal scrollbar when overflowing + horizontal wheel / `Shift + wheel` support;
/// - Non-hijacking vertical wheel passthrough to the outer transcript list;
/// - Top action bar with a fullscreen expand button (`IconName::Maximize2`, tooltip `"全屏查看表格"`).
pub fn transcript_table_markdown_extensions(
    item_id: String,
    allow_anchor_links: bool,
    shell: WeakEntity<WorkbenchShell>,
) -> MarkdownExtensions {
    MarkdownExtensions::default()
        .parser_revision(WORKBENCH_TABLE_PARSER_REVISION)
        .block_parser(parse_markdown_table_node)
        .block_renderer(WORKBENCH_TABLE_BLOCK_NAME, move |node, window, cx| {
            let Some(table) = node.data::<ParsedTableBlock>() else {
                return div().into_any_element();
            };

            let theme = cx.global::<GpuiTheme>().clone();
            let span_key = node
                .source_range()
                .map(|r| r.start as u64)
                .unwrap_or(0);
            let block_key = SharedString::from(format!("msg-table-{item_id}-{span_key}"));

            let block_state = window.use_keyed_state(
                ElementId::Name(SharedString::from(format!("{block_key}-state"))),
                cx,
                |_, cx| InlineTableBlockState {
                    markdown: table.markdown.clone(),
                    text_view: cx.new(|cx| {
                        TextViewState::markdown(&table.markdown, cx)
                            .selectable(true)
                            .hit_testable(true)
                    }),
                    scroll_handle: ScrollHandle::default(),
                },
            );

            let (tv_state, scroll_handle) = {
                let needs_update = block_state.read(cx).markdown != table.markdown;
                if needs_update {
                    let next_md = table.markdown.clone();
                    block_state.update(cx, |state, cx| {
                        state.markdown = next_md.clone();
                        state.text_view.update(cx, |tv, cx| {
                            tv.set_text(&next_md, cx);
                        });
                    });
                }
                let state = block_state.read(cx);
                (state.text_view.clone(), state.scroll_handle.clone())
            };

            let is_overflowing = f32::from(
                (scroll_handle.content_size().width
                    - scroll_handle.viewport_bounds().size.width)
                    .max(px(0.)),
            ) > 0.5;

            let open_table_data = table.clone();
            let open_shell = shell.clone();
            let link_shell = shell.clone();
            let dims_label = table.dimensions_label();
            let inner_style = table_inner_text_view_style(&theme);
            let inline_code_style = theme.inline_code_text_view_style();

            let mut table_view = TextView::new(&tv_state)
                .selectable(true)
                .scrollable(false)
                .style(inner_style)
                .inline_code_style(inline_code_style);
            if allow_anchor_links {
                table_view = table_view.on_link_click(move |url, _event, _window, cx| {
                    if let Some((assistant_id, anchor_idx)) =
                        parse_workbench_anchor_url(url.as_ref())
                    {
                        let aid = assistant_id.to_string();
                        let _ = link_shell.update(cx, |this, cx| {
                            this.jump_to_message_annotation_anchor(&aid, anchor_idx, cx);
                        });
                    } else {
                        cx.open_url(url.as_ref());
                    }
                });
            } else {
                table_view = table_view.on_link_click(|url, _event, _window, cx| {
                    cx.open_url(url.as_ref());
                });
            }

            div()
                .id(ElementId::Name(SharedString::from(format!("{block_key}-card"))))
                .w_full()
                .min_w(px(0.))
                .flex()
                .flex_col()
                .gap(px(4.))
                // Compact top bar with dimensions + fullscreen expand trigger
                .child(
                    div()
                        .w_full()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(8.))
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(6.))
                                .min_w(px(0.))
                                .child(
                                    svg()
                                        .path(IconName::Table.path())
                                        .size(px(12.))
                                        .text_color(theme.text_faint),
                                )
                                .child(
                                    div()
                                        .text_size(theme.fonts.caption())
                                        .text_color(theme.text_faint)
                                        .child(dims_label),
                                )
                                .when(is_overflowing, |row| {
                                    row.child(
                                        div()
                                            .text_size(theme.fonts.meta())
                                            .text_color(theme.text_faint)
                                            .child("· Shift+滚轮或拖动滚动条横向查看"),
                                    )
                                }),
                        )
                        .child(
                            div()
                                .id(ElementId::Name(SharedString::from(format!(
                                    "{block_key}-fullscreen"
                                ))))
                                .h(px(24.))
                                .px(px(7.))
                                .rounded(theme.r_control)
                                .bg(theme.panel.opacity(0.92))
                                .border_1()
                                .border_color(theme.line)
                                .cursor_pointer()
                                .hover(|s| s.bg(theme.hover).border_color(theme.line_strong))
                                .active(|s| s.bg(theme.active))
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(4.))
                                .tooltip(|window, cx| {
                                    Tooltip::new("全屏查看表格").build(window, cx)
                                })
                                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                    GlobalState::suppress_text_selection(cx);
                                    cx.stop_propagation();
                                })
                                .on_click(move |_, window, cx| {
                                    cx.stop_propagation();
                                    let _ = open_shell.update(cx, |this, cx| {
                                        this.open_table_lightbox(
                                            open_table_data.clone(),
                                            window,
                                            cx,
                                        );
                                    });
                                })
                                .child(
                                    svg()
                                        .path(IconName::Maximize2.path())
                                        .size(px(11.))
                                        .text_color(theme.text_muted),
                                )
                                .child(
                                    div()
                                        .text_size(theme.fonts.caption())
                                        .text_color(theme.text_muted)
                                        .child("全屏"),
                                ),
                        ),
                )
                // Horizontal scroll viewport with non-hijacking wheel handler and visible scrollbar
                .child(
                    div()
                        .w_full()
                        .min_w(px(0.))
                        .relative()
                        .child(
                            div()
                                .id(ElementId::Name(SharedString::from(format!(
                                    "{block_key}-viewport"
                                ))))
                                .w_full()
                                .overflow_hidden()
                                .track_scroll(&scroll_handle)
                                .when(is_overflowing, |el| el.pb(px(14.)))
                                .child(
                                    div()
                                        .min_w_full()
                                        .w(px(table.inline_preferred_width_px))
                                        .child(table_view),
                                ),
                        )
                        .child(TableHorizontalWheelArea::new(
                            ElementId::Name(SharedString::from(format!("{block_key}-wheel"))),
                            &scroll_handle,
                        ))
                        .child(
                            div().absolute().inset_0().child(
                                Scrollbar::horizontal(&scroll_handle)
                                    .id(ElementId::Name(SharedString::from(format!(
                                        "{block_key}-scrollbar"
                                    ))))
                                    .mode(ScrollbarMode::Always)
                                    .viewport_from_layout(),
                            ),
                        ),
                )
                .into_any_element()
        })
}

/// Full-window darkroom lightbox for inspecting wide or tall Markdown tables (`WO-013`).
///
/// Mirrors `LibraryLightbox` visual chrome, focus restoration, and modal keyboard isolation while
/// providing smooth vertical + horizontal bidirectional scrolling with visible scrollbars and full
/// cell text selection (`Ctrl+C`).
#[derive(Default)]
pub struct TableLightbox {
    open: bool,
    markdown: String,
    col_count: usize,
    body_row_count: usize,
    preferred_width_px: f32,
    text_view: Option<Entity<TextViewState>>,
    scroll_handle: ScrollHandle,
    copied: bool,
    focus: Option<FocusHandle>,
    restore_focus: Option<gpui::WeakFocusHandle>,
}

impl TableLightbox {
    pub fn is_open(&self) -> bool {
        self.open
    }

    #[cfg(test)]
    pub fn markdown(&self) -> &str {
        &self.markdown
    }

    #[cfg(test)]
    pub fn scroll_handle(&self) -> &ScrollHandle {
        &self.scroll_handle
    }

    pub fn open_table(
        &mut self,
        table: ParsedTableBlock,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open = true;
        self.markdown = table.markdown.to_string();
        self.col_count = table.col_count;
        self.body_row_count = table.body_row_count;
        self.preferred_width_px = table.fullscreen_preferred_width_px;
        self.copied = false;
        self.scroll_handle.set_offset(point(px(0.), px(0.)));

        let md = self.markdown.clone();
        self.text_view = Some(cx.new(|cx| {
            TextViewState::markdown(&md, cx)
                .selectable(true)
                .hit_testable(true)
        }));

        if self.restore_focus.is_none() {
            self.restore_focus = window.focused(cx).map(|h| h.downgrade());
        }
        let focus = self.focus.get_or_insert_with(|| cx.focus_handle()).clone();
        window.focus(&focus, cx);
        cx.notify();
    }

    pub fn close(&mut self, cx: &mut Context<Self>) {
        self.open = false;
        self.restore_focus = None;
        self.text_view = None;
        self.markdown.clear();
        self.col_count = 0;
        self.body_row_count = 0;
        self.preferred_width_px = 0.0;
        self.copied = false;
        cx.notify();
    }

    /// Closes the table lightbox and restores focus to the control focused before opening.
    pub fn close_and_restore_focus(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let prior = self.restore_focus.take();
        self.close(cx);
        if let Some(handle) = prior.and_then(|w| w.upgrade()) {
            handle.focus(window, cx);
            true
        } else {
            false
        }
    }

    fn scroll_by(&mut self, dx: f32, dy: f32, cx: &mut Context<Self>) {
        let max_x = f32::from(
            (self.scroll_handle.content_size().width
                - self.scroll_handle.viewport_bounds().size.width)
                .max(px(0.)),
        );
        let max_y = f32::from(
            (self.scroll_handle.content_size().height
                - self.scroll_handle.viewport_bounds().size.height)
                .max(px(0.)),
        );
        let current = self.scroll_handle.offset();
        let next_x = (f32::from(current.x) + dx).clamp(-max_x, 0.0);
        let next_y = (f32::from(current.y) + dy).clamp(-max_y, 0.0);
        self.scroll_handle.set_offset(point(px(next_x), px(next_y)));
        cx.notify();
    }
}

impl Render for TableLightbox {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if !self.open {
            return div().absolute().into_any_element();
        }
        let Some(focus) = self.focus.as_ref() else {
            return div().absolute().into_any_element();
        };
        let theme = cx.global::<GpuiTheme>().clone();
        let viewport = window.viewport_size();
        let vw = f32::from(viewport.width).max(360.);
        let vh = f32::from(viewport.height).max(260.);
        let panel_w = (vw - 64.).clamp(320., 1720.);
        let panel_h = (vh - 64.).clamp(220., 1080.);
        let dims_label = format!("{} 列 · {} 行", self.col_count, self.body_row_count);
        let copied = self.copied;
        let inner_style = table_inner_text_view_style(&theme);
        let inline_code_style = theme.inline_code_text_view_style();

        let overlay = div()
            .id("table-fullscreen-lightbox")
            .track_focus(focus)
            .focus_trap("table-fullscreen-lightbox-trap", focus)
            .occlude()
            .relative()
            .w(viewport.width)
            .h(viewport.height)
            .overflow_hidden()
            .flex()
            .items_center()
            .justify_center()
            .on_key_down(cx.listener(|view, ev: &KeyDownEvent, window, cx| {
                let mods = &ev.keystroke.modifiers;
                if (mods.control || mods.platform)
                    && !mods.alt
                    && !mods.shift
                    && ev.keystroke.key.eq_ignore_ascii_case("c")
                    && TextSelection::has_selection(window, cx)
                {
                    let selected = TextSelection::selected_text(window, cx);
                    if !selected.is_empty() {
                        cx.write_to_clipboard(ClipboardItem::new_string(selected));
                        cx.stop_propagation();
                        return;
                    }
                }
                // Let plain Tab / Shift+Tab reach Root's focus-trap traversal so focus cycles
                // strictly among the modal's own controls and never escapes to background controls.
                if ev.keystroke.key.eq_ignore_ascii_case("tab")
                    && !mods.control
                    && !mods.alt
                    && !mods.platform
                {
                    return;
                }
                cx.stop_propagation();
                match ev.keystroke.key.as_str() {
                    "escape" => {
                        let _ = view.close_and_restore_focus(window, cx);
                    }
                    "up" => view.scroll_by(0.0, 64.0, cx),
                    "down" => view.scroll_by(0.0, -64.0, cx),
                    "left" => view.scroll_by(80.0, 0.0, cx),
                    "right" => view.scroll_by(-80.0, 0.0, cx),
                    "pageup" => view.scroll_by(0.0, 260.0, cx),
                    "pagedown" => view.scroll_by(0.0, -260.0, cx),
                    _ => {}
                }
            }))
            // Independent sibling backdrop layer behind the modal panel:
            // clicking outside the panel closes the lightbox, while clicks/drags inside the
            // occluded panel never reach this backdrop and never need `stop_propagation()` on
            // panel MouseDown (keeping GPUI bubble-phase `TextSelection` drag selection intact).
            .child(
                div()
                    .id("table-fullscreen-backdrop")
                    .absolute()
                    .inset_0()
                    .bg(gpui::rgba(0x07080be8))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|view, _, window, cx| {
                            cx.stop_propagation();
                            let _ = view.close_and_restore_focus(window, cx);
                        }),
                    )
                    .on_scroll(|_, _, cx| {
                        cx.stop_propagation();
                    }),
            )
            .child(
                div()
                    .id("table-fullscreen-panel")
                    .relative()
                    .occlude()
                    .w(px(panel_w))
                    .h(px(panel_h))
                    .rounded(theme.r_lg)
                    .bg(theme.panel)
                    .border_1()
                    .border_color(theme.line_strong)
                    .shadow(theme.sh_floating.clone())
                    .flex()
                    .flex_col()
                    .overflow_hidden()
                    // Header bar
                    .child(
                        div()
                            .w_full()
                            .flex_shrink_0()
                            .px(px(16.))
                            .py(px(10.))
                            .bg(theme.raised)
                            .border_b_1()
                            .border_color(theme.line)
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap(px(12.))
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(8.))
                                    .min_w(px(0.))
                                    .child(
                                        svg()
                                            .path(IconName::Table.path())
                                            .size(px(15.))
                                            .text_color(theme.text_muted),
                                    )
                                    .child(
                                        div()
                                            .text_size(theme.fonts.ui_sm())
                                            .font_weight(gpui::FontWeight::SEMIBOLD)
                                            .text_color(theme.text)
                                            .child("表格全屏视图"),
                                    )
                                    .child(
                                        div()
                                            .px(px(7.))
                                            .py(px(2.))
                                            .rounded(theme.r_chip)
                                            .bg(theme.inset)
                                            .border_1()
                                            .border_color(theme.line)
                                            .text_size(theme.fonts.caption())
                                            .text_color(theme.text_muted)
                                            .child(dims_label),
                                    )
                                    .child(
                                        div()
                                            .text_size(theme.fonts.caption())
                                            .text_color(theme.text_faint)
                                            .truncate()
                                            .child("上下 / 左右滚动（Shift+滚轮横向）· 支持框选复制"),
                                    ),
                            )
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(6.))
                                    .child(
                                        div()
                                            .id("table-lightbox-copy")
                                            .focusable()
                                            .tab_stop(true)
                                            .focus_visible(|s| s.border_color(theme.accent_ink))
                                            .h(px(28.))
                                            .px(px(9.))
                                            .rounded(theme.r_control)
                                            .bg(if copied {
                                                theme.signal_success.opacity(0.14)
                                            } else {
                                                theme.panel
                                            })
                                            .border_1()
                                            .border_color(if copied {
                                                theme.signal_success.opacity(0.45)
                                            } else {
                                                theme.line
                                            })
                                            .cursor_pointer()
                                            .hover(|s| s.bg(theme.hover))
                                            .active(|s| s.bg(theme.active))
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap(px(5.))
                                            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                                GlobalState::suppress_text_selection(cx);
                                                cx.stop_propagation();
                                            })
                                            .on_click(cx.listener(|view, _, _, cx| {
                                                cx.stop_propagation();
                                                if !view.markdown.is_empty() {
                                                    cx.write_to_clipboard(
                                                        ClipboardItem::new_string(
                                                            view.markdown.clone(),
                                                        ),
                                                    );
                                                    view.copied = true;
                                                    cx.notify();
                                                }
                                            }))
                                            .child(
                                                svg()
                                                    .path(if copied {
                                                        IconName::Check.path()
                                                    } else {
                                                        IconName::Copy.path()
                                                    })
                                                    .size(px(12.))
                                                    .text_color(if copied {
                                                        theme.good_ink
                                                    } else {
                                                        theme.text_muted
                                                    }),
                                            )
                                            .child(
                                                div()
                                                    .text_size(theme.fonts.caption())
                                                    .text_color(if copied {
                                                        theme.good_ink
                                                    } else {
                                                        theme.text_muted
                                                    })
                                                    .child(if copied {
                                                        "已复制"
                                                    } else {
                                                        "复制 Markdown"
                                                    }),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .id("table-lightbox-close")
                                            .focusable()
                                            .tab_stop(true)
                                            .focus_visible(|s| s.border_color(theme.accent_ink))
                                            .h(px(28.))
                                            .px(px(9.))
                                            .rounded(theme.r_control)
                                            .bg(theme.panel)
                                            .border_1()
                                            .border_color(theme.line)
                                            .cursor_pointer()
                                            .hover(|s| s.bg(theme.hover))
                                            .active(|s| s.bg(theme.active))
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap(px(4.))
                                            .tooltip(|window, cx| {
                                                Tooltip::new("关闭 (Esc)").build(window, cx)
                                            })
                                            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                                GlobalState::suppress_text_selection(cx);
                                                cx.stop_propagation();
                                            })
                                            .on_click(cx.listener(|view, _, window, cx| {
                                                cx.stop_propagation();
                                                let _ = view.close_and_restore_focus(window, cx);
                                            }))
                                            .child(
                                                svg()
                                                    .path(IconName::X.path())
                                                    .size(px(13.))
                                                    .text_color(theme.text_muted),
                                            )
                                            .child(
                                                div()
                                                    .text_size(theme.fonts.caption())
                                                    .text_color(theme.text_muted)
                                                    .child("关闭 · Esc"),
                                            ),
                                    ),
                            ),
                    )
                    // Bidirectional scrollable table canvas:
                    // Padding lives inside the scrolled track so `#table-lightbox-scroll-viewport`
                    // occupies the full unpadded container and `Scrollbar::new(&self.scroll_handle)`
                    // tracks `scroll_handle.viewport_bounds()` directly with zero 32px drag mismatch.
                    .child(
                        div()
                            .flex_1()
                            .min_h(px(0.))
                            .min_w(px(0.))
                            .relative()
                            .child(
                                div()
                                    .id("table-lightbox-scroll-viewport")
                                    .size_full()
                                    .overflow_scroll()
                                    .track_scroll(&self.scroll_handle)
                                    .when_some(self.text_view.as_ref(), |vp, tv| {
                                        vp.child(
                                            div()
                                                .min_w_full()
                                                .w(px(self.preferred_width_px + 32.))
                                                .p(px(16.))
                                                .pb(px(24.))
                                                .pr(px(24.))
                                                .text_size(px(theme.typo.prose_size))
                                                .line_height(px(theme.typo.prose_line_height_dip()))
                                                .text_color(theme.text)
                                                .child(
                                                    TextView::new(tv)
                                                        .selectable(true)
                                                        .scrollable(false)
                                                        .style(inner_style)
                                                        .inline_code_style(inline_code_style)
                                                        .on_link_click(
                                                            |url, _event, _window, cx| {
                                                                cx.open_url(url.as_ref());
                                                            },
                                                        ),
                                                ),
                                        )
                                    }),
                            )
                            .child(LightboxShiftWheelArea::new(
                                "table-lightbox-shift-wheel",
                                &self.scroll_handle,
                            ))
                            .child(
                                div().absolute().inset_0().child(
                                    Scrollbar::new(&self.scroll_handle)
                                        .id("table-lightbox-scrollbar")
                                        .axis(ScrollbarAxis::Both)
                                        .mode(ScrollbarMode::Always),
                                ),
                            ),
                    ),
            );

        gpui::deferred(
            gpui::anchored()
                .position(gpui::point(px(0.), px(0.)))
                .child(overlay),
        )
        .with_priority(5)
        .into_any_element()
    }
}

#[cfg(test)]
pub(crate) fn verify_wo_013_table_parsing_and_lightbox_headless(theme: &GpuiTheme, cx: &mut App) {
    // 1. Inner table TextViewStyle disables gpui-base's scrollbar-less horizontal_scroll_area so
    //    our outer viewport owns horizontal scrolling and visible scrollbars.
    let inner_style = table_inner_text_view_style(theme);
    assert_eq!(inner_style.table.overflow.x, None);

    // 2. Real GFM table markdown parses cleanly via `TextViewState::markdown` with zero raw pipes
    //    leaked into rendered text (used inside both inline table wrapper and TableLightbox).
    let sample_table = "| 列1 | 列2 | 列3 | 列4 | 列5 | 列6 |\n| :--- | :---: | ---: | --- | --- | --- |\n| **粗体** | `code` | 100 | 长单元格内容A | 长单元格内容B | [链接](https://example.com) |\n| 行2 | 值2 | 200 | 说明C | 说明D | 完成 |";
    let tv = cx.new(|cx| {
        TextViewState::markdown(sample_table, cx)
            .selectable(true)
            .hit_testable(true)
    });
    let rendered = tv.read(cx).rendered_text().as_str().to_string();
    assert!(!rendered.contains('|'), "rendered table must not leak raw pipes: {rendered:?}");
    assert!(rendered.contains("粗体"));
    assert!(rendered.contains("code"));
    assert!(rendered.contains("长单元格内容B"));

    // 3. `TableLightbox` entity initializes closed and closes cleanly without panic.
    let lb = cx.new(|_| TableLightbox::default());
    assert!(!lb.read(cx).is_open());
    assert!(lb.read(cx).markdown().is_empty());
    lb.update(cx, |view, cx| view.close(cx));
    assert!(!lb.read(cx).is_open());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wo_013_text_may_contain_table_detects_candidates_conservatively() {
        assert!(text_may_contain_table("| A | B |\n| --- | --- |\n| 1 | 2 |"));
        assert!(text_may_contain_table("A | B\n--- | ---\n1 | 2"));
        assert!(!text_may_contain_table("单行含 | 管道符"));
        assert!(!text_may_contain_table("普通多行文本\n没有表格分隔符"));
        assert!(!text_may_contain_table(""));
    }

    #[test]
    fn wo_013_estimate_table_width_scales_naturally_for_narrow_and_wide_tables() {
        let narrow_headers = vec!["名称".into(), "状态".into()];
        let narrow_rows = vec![vec!["A".into(), "完成".into()]];
        let narrow_w = estimate_table_preferred_width_px(
            &narrow_headers,
            &narrow_rows,
            14.0,
            1.85,
            148.0,
            380.0,
        );
        assert!(
            narrow_w < 300.0,
            "narrow 2-column table should stay compact ({narrow_w}px)"
        );

        let wide_headers: Vec<String> = (1..=8).map(|i| format!("列标题_{i}")).collect();
        let wide_rows = vec![
            (1..=8)
                .map(|i| format!("这是一个较长的表格单元格内容片段用于测试横向滚动_{i}"))
                .collect(),
        ];
        let wide_inline =
            estimate_table_preferred_width_px(&wide_headers, &wide_rows, 14.0, 1.85, 148.0, 380.0);
        let wide_full =
            estimate_table_preferred_width_px(&wide_headers, &wide_rows, 14.5, 1.30, 172.0, 560.0);
        assert!(
            wide_inline > 1100.0,
            "8-column wide table must exceed typical chat column width ({wide_inline}px)"
        );
        assert!(
            wide_full > wide_inline,
            "fullscreen column budget ({wide_full}px) should give wide tables more breathing room than inline ({wide_inline}px)"
        );
        assert_eq!(
            estimate_table_preferred_width_px(&[], &[], 14.0, 1.85, 148.0, 380.0),
            0.0
        );
    }

    #[test]
    fn wo_013_inline_table_wheel_routing_respects_vertical_scroll_and_shift_wheel() {
        let no_mods = Modifiers::default();
        let shift_mods = Modifiers {
            shift: true,
            ..Default::default()
        };

        // 1. No horizontal overflow: ALWAYS bubble to parent (even horizontal wheel or Shift+wheel).
        assert_eq!(
            decide_inline_table_wheel(-40.0, 0.0, no_mods, 0.0, 0.0),
            HorizontalWheelDecision::BubbleToParent
        );
        assert_eq!(
            decide_inline_table_wheel(0.0, -40.0, shift_mods, 0.0, 0.0),
            HorizontalWheelDecision::BubbleToParent
        );

        // 2. Overflowing table + plain vertical wheel: NEVER hijack parent vertical scroll.
        assert_eq!(
            decide_inline_table_wheel(0.0, -60.0, no_mods, 0.0, 400.0),
            HorizontalWheelDecision::BubbleToParent
        );
        assert_eq!(
            decide_inline_table_wheel(-5.0, -60.0, no_mods, 0.0, 400.0),
            HorizontalWheelDecision::BubbleToParent
        );

        // 3. Overflowing table + Shift + vertical wheel: scrolls horizontally.
        assert_eq!(
            decide_inline_table_wheel(0.0, -60.0, shift_mods, 0.0, 400.0),
            HorizontalWheelDecision::ScrollHorizontal(-60.0)
        );
        // At left edge trying to scroll further left (+delta): consumes at edge so chat doesn't jump.
        assert_eq!(
            decide_inline_table_wheel(0.0, 60.0, shift_mods, 0.0, 400.0),
            HorizontalWheelDecision::ConsumeAtEdge
        );
        // At right edge (-400) trying to scroll further right (-delta): consumes at edge.
        assert_eq!(
            decide_inline_table_wheel(0.0, -60.0, shift_mods, -400.0, 400.0),
            HorizontalWheelDecision::ConsumeAtEdge
        );
        // Near right edge (-380) scrolling -60 clamps step to -20.
        assert_eq!(
            decide_inline_table_wheel(0.0, -60.0, shift_mods, -380.0, 400.0),
            HorizontalWheelDecision::ScrollHorizontal(-20.0)
        );

        // 4. Overflowing table + native horizontal wheel / trackpad horizontal swipe.
        assert_eq!(
            decide_inline_table_wheel(-45.0, -10.0, no_mods, -100.0, 400.0),
            HorizontalWheelDecision::ScrollHorizontal(-45.0)
        );
        assert_eq!(
            decide_inline_table_wheel(45.0, 0.0, no_mods, -100.0, 400.0),
            HorizontalWheelDecision::ScrollHorizontal(45.0)
        );
    }

    #[test]
    fn wo_013_fallback_gfm_serialization_escapes_pipes_and_preserves_alignment() {
        let headers = vec!["列|A".into(), "居中".into(), "右对齐".into()];
        let rows = vec![vec!["a|b\nc".into(), "mid".into()]]; // ragged row
        let aligns = vec![
            mdast::AlignKind::Left,
            mdast::AlignKind::Center,
            mdast::AlignKind::Right,
        ];
        let out = serialize_fallback_gfm_table(&aligns, &headers, &rows);
        assert_eq!(
            out,
            "| 列\\|A | 居中 | 右对齐 |\n| :-- | :-: | --: |\n| a\\|b c | mid |  |"
        );
    }

    #[test]
    fn wo_013_table_block_dimensions_and_lightbox_defaults() {
        let block = ParsedTableBlock {
            markdown: SharedString::from("| A | B |\n| --- | --- |\n| 1 | 2 |\n| 3 | 4 |"),
            plain_text: SharedString::from("A\tB\n1\t2\n3\t4"),
            headers: vec!["A".into(), "B".into()],
            rows: vec![
                vec!["1".into(), "2".into()],
                vec!["3".into(), "4".into()],
            ],
            col_count: 2,
            body_row_count: 2,
            inline_preferred_width_px: 200.0,
            fullscreen_preferred_width_px: 240.0,
            span: Some(0..42),
        };
        assert_eq!(block.dimensions_label(), "2 列 · 2 行");
        assert_eq!(block.plain_text.as_ref(), "A\tB\n1\t2\n3\t4");

        let lb = TableLightbox::default();
        assert!(!lb.is_open());
        assert!(lb.markdown().is_empty());
        assert_eq!(lb.scroll_handle().offset(), point(px(0.), px(0.)));
    }

    #[test]
    fn wo_013_extract_parsed_table_from_mdast_handles_rich_cells_and_empty_tables() {
        let empty = mdast::Table {
            children: vec![],
            position: None,
            align: vec![],
        };
        assert!(extract_parsed_table_from_mdast(&empty, None, None).is_none());

        let cell_text = |s: &str| {
            mdast::Node::TableCell(mdast::TableCell {
                children: vec![mdast::Node::Text(mdast::Text {
                    value: s.to_string(),
                    position: None,
                })],
                position: None,
            })
        };
        let cell_code = |s: &str| {
            mdast::Node::TableCell(mdast::TableCell {
                children: vec![mdast::Node::InlineCode(mdast::InlineCode {
                    value: s.to_string(),
                    position: None,
                })],
                position: None,
            })
        };
        let table = mdast::Table {
            align: vec![mdast::AlignKind::Left, mdast::AlignKind::Right],
            position: None,
            children: vec![
                mdast::Node::TableRow(mdast::TableRow {
                    children: vec![cell_text("模块"), cell_text("文件路径")],
                    position: None,
                }),
                mdast::Node::TableRow(mdast::TableRow {
                    children: vec![cell_text("表格"), cell_code("crates/app/src/thread/table.rs")],
                    position: None,
                }),
            ],
        };

        let raw_md = "| 模块 | 文件路径 |\n| :--- | ---: |\n| 表格 | `crates/app/src/thread/table.rs` |";
        let extracted = extract_parsed_table_from_mdast(&table, Some(raw_md), Some(10..80))
            .expect("valid mdast table must extract");
        assert_eq!(extracted.headers, vec!["模块", "文件路径"]);
        assert_eq!(
            extracted.rows,
            vec![vec!["表格", "crates/app/src/thread/table.rs"]]
        );
        assert_eq!(extracted.col_count, 2);
        assert_eq!(extracted.body_row_count, 1);
        assert_eq!(extracted.markdown.as_ref(), raw_md);
        assert_eq!(
            extracted.plain_text.as_ref(),
            "模块\t文件路径\n表格\tcrates/app/src/thread/table.rs"
        );
        assert_eq!(extracted.span, Some(10..80));

        // When node_source is absent, fallback serialization still yields valid GFM Markdown.
        let fallback = extract_parsed_table_from_mdast(&table, None, None)
            .expect("fallback extraction without source slice must succeed");
        assert!(fallback.markdown.contains("| 模块 | 文件路径 |"));
        assert!(fallback.markdown.contains("| :-- | --: |"));
        assert!(fallback.markdown.contains("crates/app/src/thread/table.rs"));
        assert_eq!(
            fallback.plain_text.as_ref(),
            "模块\t文件路径\n表格\tcrates/app/src/thread/table.rs"
        );
    }

    #[test]
    fn wo_013_r013_format_table_plain_text_preserves_cells_for_cross_table_copy() {
        let headers = vec![" 工单 ".into(), "说明".into(), "状态".into()];
        let rows = vec![
            vec!["013".into(), "行内横滚\n全屏灯箱".into(), "完成".into()],
            vec!["014".into(), "后续任务".into(), "待开始".into()],
        ];
        assert_eq!(
            format_table_plain_text(&headers, &rows),
            "工单\t说明\t状态\n013\t行内横滚 全屏灯箱\t完成\n014\t后续任务\t待开始"
        );
    }
}
