//! Three-column adaptive workbench shell hosting sidebar, center thread sheet,
//! interactive right-panel left-edge resizer, and right panel sheet.

use std::time::{Duration, Instant};

use gpui::{
    AppContext as _, Context, CursorStyle, Entity, InteractiveElement, IntoElement, KeyDownEvent,
    MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, ParentElement, Render, Styled,
    Subscription, Window, div, prelude::FluentBuilder as _, px,
};
use gpui_component::input::{InputEvent, InputState, TextareaState};
use workbench_core::layout::{
    LayoutState, OUTER_GAP, RIGHT_PANEL_DEFAULT_WIDTH, RightPanelTab,
};
use workbench_core::model::{SidebarNavTab, WorkbenchStore};
use workbench_core::theme::ThemeMode;

use crate::right_panel::render_right_panel;
use crate::sidebar::{SidebarRenderProps, render_sidebar};
use crate::theme::{GpuiTheme, apply_theme_mode};
use crate::thread::{ThreadSheetProps, render_thread_sheet};
use crate::window::LaunchConfig;

const TAB_SLIDE_DURATION: Duration = Duration::from_millis(180);

struct TabSlideAnim {
    from: f32,
    to: f32,
    started_at: Instant,
}

pub struct WorkbenchShell {
    theme_mode: ThemeMode,
    layout: LayoutState,
    store: WorkbenchStore,
    search_input: Entity<InputState>,
    workspace_path_input: Entity<InputState>,
    composer_textarea: Entity<TextareaState>,
    resizing_right: bool,
    tab_anim: Option<TabSlideAnim>,
    _subscriptions: Vec<Subscription>,
}

impl WorkbenchShell {
    pub fn new(config: &LaunchConfig, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut layout = LayoutState::new(config.chrome_mode);
        layout.sidebar_open = !config.sidebar_collapsed;
        layout.right_panel_override = config.right_panel_override;
        layout.right_panel_tab = config.initial_tab;

        let store = WorkbenchStore::with_demo_data();

        let search_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("按标题搜索会话…")
                .clean_on_escape()
        });
        let workspace_path_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(r"输入本地路径，如 D:\Projects\demo")
                .clean_on_escape()
        });
        let composer_textarea = cx.new(|cx| {
            TextareaState::new(window, cx)
                .placeholder("输入任务或指令…")
                .auto_grow(2, 6)
                .submit_on_enter(true)
        });

        let subscriptions = vec![
            cx.subscribe_in(&search_input, window, |this, state, event: &InputEvent, _, cx| {
                if matches!(event, InputEvent::Change) {
                    let query = state.read(cx).value().to_string();
                    this.store.set_search_query(query);
                    cx.notify();
                }
            }),
            cx.subscribe_in(
                &workspace_path_input,
                window,
                |this, _, event: &InputEvent, window, cx| match event {
                    InputEvent::Change => cx.notify(),
                    InputEvent::PressEnter { .. } => this.submit_local_workspace(window, cx),
                    _ => {}
                },
            ),
            cx.subscribe_in(
                &composer_textarea,
                window,
                |this, state, event: &InputEvent, window, cx| match event {
                    InputEvent::Change => {
                        let text = state.read(cx).value().to_string();
                        let active_id = this.store.active_thread_id.clone();
                        this.store.set_draft(active_id.as_deref(), text);
                        cx.notify();
                    }
                    InputEvent::PressEnter { shift: false, .. } => {
                        this.submit_composer(window, cx);
                    }
                    InputEvent::Focus | InputEvent::Blur => cx.notify(),
                    _ => {}
                },
            ),
        ];

        Self {
            theme_mode: config.theme,
            layout,
            store,
            search_input,
            workspace_path_input,
            composer_textarea,
            resizing_right: false,
            tab_anim: None,
            _subscriptions: subscriptions,
        }
    }

    pub fn toggle_theme(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.theme_mode = self.theme_mode.toggle();
        apply_theme_mode(self.theme_mode, cx);
        window.refresh();
        cx.notify();
    }

    pub fn toggle_sidebar(&mut self, cx: &mut Context<Self>) {
        self.layout.toggle_sidebar();
        cx.notify();
    }

    pub fn toggle_right_panel(&mut self, window: &Window, cx: &mut Context<Self>) {
        let vw = f32::from(window.viewport_size().width);
        self.layout.toggle_right_panel(vw);
        cx.notify();
    }

    pub fn close_right_panel(&mut self, cx: &mut Context<Self>) {
        self.layout.close_right_panel();
        cx.notify();
    }

    pub fn reset_right_panel_width(&mut self, window: &Window, cx: &mut Context<Self>) {
        let vw = f32::from(window.viewport_size().width);
        self.layout
            .set_right_panel_width(RIGHT_PANEL_DEFAULT_WIDTH, vw);
        cx.notify();
    }

    pub fn set_sidebar_nav(&mut self, nav: SidebarNavTab, cx: &mut Context<Self>) {
        if self.store.nav_tab != nav {
            self.store.set_nav_tab(nav);
            self.layout.set_sidebar_nav(nav);
            cx.notify();
        }
    }

    pub fn toggle_inbox_filter(&mut self, cx: &mut Context<Self>) {
        self.store.toggle_inbox_filter();
        self.layout.set_sidebar_nav(self.store.nav_tab);
        cx.notify();
    }

    pub fn clear_sidebar_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.store.set_search_query("");
        self.search_input
            .update(cx, |input, cx| input.set_value("", window, cx));
        cx.notify();
    }

    pub fn clear_sidebar_filters(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.store.clear_filters();
        self.search_input
            .update(cx, |input, cx| input.set_value("", window, cx));
        cx.notify();
    }

    pub fn start_new_thread(
        &mut self,
        workspace_id: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.store.start_new_thread(workspace_id.as_deref());
        self.layout.set_sidebar_nav(self.store.nav_tab);
        self.sync_composer_from_store_draft(window, cx);
        self.composer_textarea
            .update(cx, |textarea, cx| textarea.focus(window, cx));
        cx.notify();
    }

    pub fn select_thread(
        &mut self,
        thread_id: String,
        focus_interaction_id: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self
            .store
            .select_thread(&thread_id, focus_interaction_id.as_deref())
        {
            self.sync_composer_from_store_draft(window, cx);
            cx.notify();
        }
    }

    pub fn select_workspace(&mut self, workspace_id: String, cx: &mut Context<Self>) {
        if self.store.select_workspace(&workspace_id) {
            cx.notify();
        }
    }

    pub fn submit_local_workspace(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let raw = self.workspace_path_input.read(cx).value().to_string();
        if self.store.open_local_workspace(&raw).is_some() {
            self.workspace_path_input
                .update(cx, |input, cx| input.set_value("", window, cx));
            cx.notify();
        }
    }

    pub fn submit_composer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let raw = self.composer_textarea.read(cx).value().to_string();
        if self.store.submit_message(&raw).is_some() {
            self.layout.set_sidebar_nav(self.store.nav_tab);
            self.composer_textarea
                .update(cx, |textarea, cx| textarea.set_value("", window, cx));
            cx.notify();
        }
    }

    fn sync_composer_from_store_draft(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let draft = self
            .store
            .draft_for(self.store.active_thread_id.as_deref())
            .to_string();
        self.composer_textarea
            .update(cx, |textarea, cx| textarea.set_value(draft, window, cx));
    }

    pub fn select_right_tab(
        &mut self,
        tab: RightPanelTab,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.layout.right_panel_tab == tab {
            return;
        }
        let current_pos = self.current_tab_slider_position();
        self.layout.set_right_panel_tab(tab);
        self.tab_anim = Some(TabSlideAnim {
            from: current_pos,
            to: tab.index() as f32,
            started_at: Instant::now(),
        });
        cx.notify();
    }

    fn current_tab_slider_position(&self) -> f32 {
        match &self.tab_anim {
            Some(anim) => {
                let t = (anim.started_at.elapsed().as_secs_f32()
                    / TAB_SLIDE_DURATION.as_secs_f32())
                .clamp(0.0, 1.0);
                // Smooth cubic ease-out matching Oryn's 180ms pill transition
                let eased = 1.0 - (1.0 - t).powi(3);
                anim.from + (anim.to - anim.from) * eased
            }
            None => self.layout.right_panel_tab.index() as f32,
        }
    }

    fn on_shell_key_down(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if event.keystroke.modifiers.control
            && !event.keystroke.modifiers.alt
            && event.keystroke.key.eq_ignore_ascii_case("k")
        {
            if !self.layout.sidebar_open {
                self.layout.sidebar_open = true;
            }
            self.store.set_nav_tab(SidebarNavTab::Threads);
            self.layout.set_sidebar_nav(SidebarNavTab::Threads);
            self.search_input
                .update(cx, |input, cx| input.focus(window, cx));
            cx.notify();
        }
    }

    fn on_resizer_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if event.click_count >= 2 {
            self.reset_right_panel_width(window, cx);
            return;
        }
        self.resizing_right = true;
        cx.notify();
    }

    fn on_shell_mouse_move(
        &mut self,
        event: &MouseMoveEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.resizing_right {
            return;
        }
        let vw = f32::from(window.viewport_size().width);
        let pointer_x = f32::from(event.position.x);
        // Right sheet sits `OUTER_GAP` inside the right window edge.
        // Clamp against `compute_layout`'s effective maximum right width to prevent retreat dead zones.
        let desired_width = vw - OUTER_GAP - pointer_x;
        self.layout.drag_right_panel_width(desired_width, vw);
        cx.notify();
    }

    fn on_shell_mouse_up(
        &mut self,
        _event: &MouseUpEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.resizing_right {
            self.resizing_right = false;
            cx.notify();
        }
    }
}

impl Render for WorkbenchShell {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let viewport = window.viewport_size();
        let vw = f32::from(viewport.width);
        let vh = f32::from(viewport.height);

        self.layout.sync_viewport_width(vw);
        let metrics = self.layout.metrics(vw, vh);

        // Advance sliding pill animation only while active (zero idle frames)
        let slider_pos = self.current_tab_slider_position();
        if let Some(anim) = &self.tab_anim {
            if anim.started_at.elapsed() >= TAB_SLIDE_DURATION {
                self.tab_anim = None;
            } else {
                let entity_id = cx.entity_id();
                window.on_next_frame(move |_, cx| cx.notify(entity_id));
            }
        }

        let theme = cx.global::<GpuiTheme>().clone();
        let chrome_mode = self.layout.chrome_mode;
        let resizing = self.resizing_right;
        let can_send = !self.composer_textarea.read(cx).value().trim().is_empty();
        let store_snapshot = self.store.clone();
        let search_input = self.search_input.clone();
        let workspace_path_input = self.workspace_path_input.clone();
        let composer_textarea = self.composer_textarea.clone();

        div()
            .id("workbench-shell-root")
            .size_full()
            .p(px(metrics.outer_gap))
            .bg(theme.bg)
            .text_color(theme.text)
            .font(theme.fonts.ui_font.clone())
            .flex()
            .flex_row()
            .overflow_hidden()
            .when(resizing, |el| el.cursor(CursorStyle::ResizeLeftRight))
            .on_key_down(cx.listener(Self::on_shell_key_down))
            .on_mouse_move(cx.listener(Self::on_shell_mouse_move))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::on_shell_mouse_up))
            .on_mouse_up_out(MouseButton::Left, cx.listener(Self::on_shell_mouse_up))
            // Left sidebar sheet + 8 DIP gap
            .when(metrics.sidebar_visible, |root| {
                root.child(render_sidebar(
                    &theme,
                    SidebarRenderProps {
                        width: metrics.sidebar_width,
                        chrome_mode,
                        store: &store_snapshot,
                        search_input: &search_input,
                        workspace_path_input: &workspace_path_input,
                    },
                    window,
                    cx,
                ))
                .child(div().w(px(metrics.outer_gap)).h_full().flex_shrink_0())
            })
            // Center conversation paper sheet (empty state or active thread)
            .child(render_thread_sheet(
                &theme,
                ThreadSheetProps {
                    metrics: &metrics,
                    chrome_mode,
                    store: &store_snapshot,
                    composer: &composer_textarea,
                    can_send,
                    viewport_width: vw,
                    viewport_height: vh,
                },
                window,
                cx,
            ))
            // Interactive 8 DIP left-edge drag resizer + Right paper sheet
            .when(metrics.right_panel_visible, |root| {
                let handle_color = if resizing {
                    theme.brand
                } else {
                    theme.line_strong.opacity(0.0)
                };
                let hover_bar = theme.brand.opacity(0.75);
                root.child(
                    div()
                        .id("right-panel-resizer")
                        .w(px(metrics.outer_gap))
                        .h_full()
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .justify_center()
                        .when(metrics.right_panel_resizable, |el| {
                            el.cursor(CursorStyle::ResizeLeftRight)
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(Self::on_resizer_mouse_down),
                                )
                                .group("resizer")
                        })
                        .child(
                            div()
                                .w(px(3.))
                                .h(px(48.))
                                .rounded_full()
                                .bg(handle_color)
                                .group_hover("resizer", move |s| s.bg(hover_bar)),
                        ),
                )
                .child(render_right_panel(
                    &theme,
                    &metrics,
                    chrome_mode,
                    self.layout.right_panel_tab,
                    slider_pos,
                    vw,
                    vh,
                    window,
                    cx,
                ))
            })
    }
}
