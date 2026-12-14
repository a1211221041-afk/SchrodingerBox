//! Selectable text element backed by GPUI `StyledText` and `TextLayout` hit-testing.
//!
//! Supports mouse drag selection, double-click word selection, and triple-click block selection
//! across wrapped multi-line UTF-8 (Chinese + Latin) prose and monospace code blocks without
//! conflicting with text input focus.

use std::ops::Range;

use gpui::{
    App, Bounds, CursorStyle, DispatchPhase, Element, ElementId, FontStyle, FontWeight,
    GlobalElementId, HighlightStyle, Hitbox, HitboxBehavior, InspectorElementId, LayoutId,
    MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels, SharedString, StyledText,
    WeakEntity, Window,
};
use workbench_core::model::{
    InlineStyleKind, SelectionBlockKey, StyledRange, merge_highlight_spans,
};

use crate::layout::WorkbenchShell;
use crate::theme::GpuiTheme;

/// Builds a `StyledText` combining Markdown inline formatting and an optional active selection
/// highlight while guaranteeing strictly sorted, non-overlapping UTF-8 char-boundary runs.
pub fn build_styled_text(
    theme: &GpuiTheme,
    text: SharedString,
    inline_ranges: &[StyledRange],
    selection_range: Option<Range<usize>>,
) -> StyledText {
    let spans = merge_highlight_spans(text.len(), inline_ranges, selection_range);
    let selection_bg = match theme.mode {
        workbench_core::theme::ThemeMode::Light => theme.brand.opacity(0.22),
        workbench_core::theme::ThemeMode::Dark => theme.brand.opacity(0.30),
    };

    let mut highlights: Vec<(Range<usize>, HighlightStyle)> = Vec::with_capacity(spans.len());
    let mut mono_overrides: Vec<(Range<usize>, SharedString)> = Vec::new();

    for span in spans {
        let mut style = HighlightStyle::default();
        match span.style {
            InlineStyleKind::Plain => {}
            InlineStyleKind::Code => {
                style.background_color = Some(theme.inset);
                style.color = Some(theme.accent_ink);
                mono_overrides.push((span.range.clone(), theme.fonts.mono_font.family.clone()));
            }
            InlineStyleKind::Strong => {
                style.font_weight = Some(FontWeight::SEMIBOLD);
            }
            InlineStyleKind::Emphasis => {
                style.font_style = Some(FontStyle::Italic);
            }
        }
        if span.selected {
            style.background_color = Some(selection_bg);
        }
        highlights.push((span.range, style));
    }

    let mut styled = StyledText::new(text);
    if !highlights.is_empty() {
        styled = styled.with_highlights(highlights);
    }
    if !mono_overrides.is_empty() {
        styled = styled.with_font_family_overrides(mono_overrides);
    }
    styled
}

/// Interactive selectable text element bound to a stable `(item_id, block_id)` key.
pub struct SelectableText {
    element_id: ElementId,
    block_key: SelectionBlockKey,
    styled_text: StyledText,
    shell: WeakEntity<WorkbenchShell>,
}

impl SelectableText {
    pub fn new(
        id: impl Into<ElementId>,
        block_key: SelectionBlockKey,
        styled_text: StyledText,
        shell: WeakEntity<WorkbenchShell>,
    ) -> Self {
        Self {
            element_id: id.into(),
            block_key,
            styled_text,
            shell,
        }
    }
}

impl Element for SelectableText {
    type RequestLayoutState = ();
    type PrepaintState = Hitbox;

    fn id(&self) -> Option<ElementId> {
        Some(self.element_id.clone())
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        self.styled_text
            .request_layout(None, inspector_id, window, cx)
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        state: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        self.styled_text
            .prepaint(None, inspector_id, bounds, state, window, cx);
        window.insert_hitbox(bounds, HitboxBehavior::Normal)
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        state: &mut Self::RequestLayoutState,
        hitbox: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        self.styled_text
            .paint(None, inspector_id, bounds, state, &mut (), window, cx);
        window.set_cursor_style(CursorStyle::IBeam, hitbox);

        let text_layout = self.styled_text.layout().clone();

        // Start selection on left mouse down (single click drag, double-click word, triple-click block).
        {
            let hitbox = hitbox.clone();
            let layout = text_layout.clone();
            let block_key = self.block_key.clone();
            let shell = self.shell.clone();
            window.on_mouse_event(move |event: &MouseDownEvent, phase, window, cx| {
                if phase == DispatchPhase::Bubble
                    && event.button == MouseButton::Left
                    && hitbox.is_hovered(window)
                {
                    let byte_ix = layout
                        .index_for_position(event.position)
                        .unwrap_or_else(|nearest| nearest);
                    let _ = shell.update(cx, |this, cx| {
                        this.begin_transcript_selection(
                            block_key.clone(),
                            byte_ix,
                            event.click_count,
                            window,
                            cx,
                        );
                    });
                }
            });
        }

        // Extend active drag selection while dragging over or outside the block bounds.
        {
            let layout = text_layout.clone();
            let block_key = self.block_key.clone();
            let shell = self.shell.clone();
            window.on_mouse_event(move |event: &MouseMoveEvent, phase, _window, cx| {
                if phase == DispatchPhase::Bubble && event.dragging() {
                    let is_active_drag = shell
                        .upgrade()
                        .is_some_and(|entity| entity.read(cx).is_dragging_selection_block(&block_key));
                    if is_active_drag {
                        let byte_ix = layout
                            .index_for_position(event.position)
                            .unwrap_or_else(|nearest| nearest);
                        let _ = shell.update(cx, |this, cx| {
                            this.update_transcript_selection(&block_key, byte_ix, cx);
                        });
                    }
                }
            });
        }

        // Finish drag on mouse up.
        {
            let shell = self.shell.clone();
            window.on_mouse_event(move |event: &MouseUpEvent, phase, _window, cx| {
                if phase == DispatchPhase::Bubble && event.button == MouseButton::Left {
                    let _ = shell.update(cx, |this, cx| {
                        this.end_transcript_selection(cx);
                    });
                }
            });
        }
    }
}
