use gpui::{
    Context, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, Window, div, prelude::FluentBuilder as _, px, svg,
};
use gpui_component::input::{Input, Textarea};
use gpui_kit_assets::IconName;
use workbench_core::model::{HarnessKind, ThinkingLevel};
use workbench_core::theme::SignalPriority;

use crate::settings::SettingsWindow;
use crate::theme::{DefaultApprovalMode, GpuiTheme, NewSessionModelPolicy, current_ui_preferences};

use super::{
    render_choice_pill, render_field_label, render_inspector_row, render_inspector_section,
    render_kv_row, render_section_card, render_segmented_tray,
};

pub fn render_page(
    theme: &GpuiTheme,
    window_view: &SettingsWindow,
    _window: &mut Window,
    cx: &mut Context<SettingsWindow>,
) -> impl IntoElement {
    let snap = window_view.snapshot();
    let prefs = current_ui_preferences(cx);
    let default_harness = prefs.default_harness;

    let mut engine_cards = render_section_card(theme, "引擎发现状态与自定义可执行路径")
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.))
                .child(
                    div()
                        .text_size(px(theme.typo.caption_size))
                        .text_color(theme.text_muted)
                        .child("基于真实环境探测 Codex / Pi / agy 可执行文件；留空则按优先级自动探测。"),
                )
                .child(
                    div()
                        .id("settings-engines-reprobe")
                        .h(px(26.))
                        .px(px(10.))
                        .rounded(theme.r_control)
                        .cursor_pointer()
                        .bg(theme.inset)
                        .border_1()
                        .border_color(theme.line_strong)
                        .hover(|s| s.bg(theme.hover))
                        .active(|s| s.bg(theme.active))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(5.))
                        .flex_shrink_0()
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.refresh_engine_probes(cx);
                        }))
                        .child(
                            svg()
                                .path(IconName::RotateCcw.path())
                                .size(px(11.))
                                .text_color(theme.text_muted),
                        )
                        .child(
                            div()
                                .text_size(px(theme.typo.caption_size))
                                .text_color(theme.text)
                                .child("重新探测"),
                        ),
                ),
        );

    for harness in [HarnessKind::Codex, HarnessKind::Pi, HarnessKind::Agy] {
        engine_cards = engine_cards.child(render_engine_probe_row(
            harness,
            theme,
            window_view,
            cx,
        ));
    }

    div()
        .flex()
        .flex_col()
        .gap(px(18.))
        .child(
            render_inspector_section(
                theme,
                "新会话默认引擎",
                Some("仅对后续新建任务生效，不影响当前运行中任务"),
            )
            .child(render_inspector_row(
                theme,
                "默认新建会话引擎",
                Some(SharedString::from(format!(
                    "当前主窗选中引擎：{}",
                    snap.active_harness.label()
                ))),
                render_segmented_tray(theme).children(
                    [HarnessKind::Codex, HarnessKind::Pi, HarnessKind::Agy]
                        .into_iter()
                        .enumerate()
                        .map(|(idx, harness)| {
                            render_choice_pill(
                                ("settings-default-harness", idx),
                                harness.label(),
                                default_harness == harness,
                                theme,
                            )
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.select_default_harness(harness, cx);
                            }))
                        }),
                ),
                true,
            )),
        )
        .child(render_default_approval_mode_section(theme, cx))
        .child(render_new_session_default_model_card(theme, window_view, cx))
        .child(engine_cards)
        .child(render_slash_template_manager_card(theme, window_view, cx))
}

fn render_default_approval_mode_section(
    theme: &GpuiTheme,
    cx: &mut Context<SettingsWindow>,
) -> impl IntoElement {
    let prefs = current_ui_preferences(cx);
    let active_mode = prefs.default_approval_mode;
    let err_sig = theme.signal(SignalPriority::Error);

    render_inspector_section(
        theme,
        "权限与审批（新会话默认）",
        Some("统一映射至 Codex 权限策略与 agy ACP 执行模式，下次新建会话生效"),
    )
    .child(render_inspector_row(
        theme,
        "默认审批 / 执行模式",
        Some(SharedString::from(active_mode.desc())),
        render_segmented_tray(theme).children(
            DefaultApprovalMode::ALL.into_iter().enumerate().map(|(idx, mode)| {
                let selected = active_mode == mode;
                if mode.is_dangerous() {
                    div()
                        .id(("settings-approval-mode", idx))
                        .h(theme.space_control_h)
                        .px(px(10.))
                        .rounded(theme.r_chip)
                        .cursor_pointer()
                        .bg(if selected {
                            err_sig.bg
                        } else {
                            theme.signal_error.opacity(0.08)
                        })
                        .border_1()
                        .border_color(if selected {
                            err_sig.dot
                        } else {
                            err_sig.border
                        })
                        .hover(|s| s.bg(err_sig.bg))
                        .active(|s| s.bg(theme.press_danger_bg()))
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_center()
                        .gap(px(6.))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.select_default_approval_mode(mode, cx);
                        }))
                        .child(
                            div()
                                .w(px(5.))
                                .h(px(5.))
                                .rounded_full()
                                .bg(err_sig.dot)
                                .flex_shrink_0(),
                        )
                        .child(
                            div()
                                .text_size(px(theme.typo.caption_size))
                                .font_weight(if selected {
                                    gpui::FontWeight::SEMIBOLD
                                } else {
                                    gpui::FontWeight::MEDIUM
                                })
                                .text_color(err_sig.ink)
                                .child(mode.label()),
                        )
                        .into_any_element()
                } else {
                    render_choice_pill(
                        ("settings-approval-mode", idx),
                        mode.label(),
                        selected,
                        theme,
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.select_default_approval_mode(mode, cx);
                    }))
                    .into_any_element()
                }
            }),
        ),
        !active_mode.is_dangerous(),
    ))
    .when(active_mode.is_dangerous(), |sec| {
        sec.child(
            div()
                .mt(px(8.))
                .px(px(10.))
                .py(px(8.))
                .rounded(theme.r_control)
                .bg(err_sig.bg)
                .border_1()
                .border_color(err_sig.border)
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.))
                .child(
                    svg()
                        .path(IconName::ShieldAlert.path())
                        .size(px(14.))
                        .flex_shrink_0()
                        .text_color(err_sig.ink),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .text_size(px(theme.typo.caption_size))
                        .text_color(err_sig.ink)
                        .child("高危警告：完全自动（危险）将跳过所有权限与沙箱确认（agy 使用 dangerously-skip-permissions，Codex 使用 codex-full-access），命令与文件写入将直接执行。"),
                ),
        )
    })
}

fn render_new_session_default_model_card(
    theme: &GpuiTheme,
    window_view: &SettingsWindow,
    cx: &mut Context<SettingsWindow>,
) -> impl IntoElement {
    let snap = window_view.snapshot();
    let prefs = current_ui_preferences(cx);
    let policy = prefs.new_session_model_policy;
    let selected_harness = window_view.default_model_harness();
    let models = snap.models_for_harness(selected_harness);
    let current_manual = prefs
        .manual_default_model(selected_harness)
        .map(str::to_string);
    let current_last = prefs.last_used_model(selected_harness).map(str::to_string);
    let has_manual = current_manual.is_some();
    let manual_saved = window_view.is_inline_checked("settings-save-manual-model");
    let success_sig = theme.signal(SignalPriority::Success);

    let mut card = render_section_card(theme, "新会话默认模型与默认思考档位")
        .child(
            div()
                .text_size(px(theme.typo.caption_size))
                .text_color(theme.text_muted)
                .child("按引擎独立配置默认模型与默认思考档位；除非用户在提示词或调用参数中显式指定，否则新建会话与派发子会话（delegate start）均自动继承。"),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .gap(px(6.))
                .children(NewSessionModelPolicy::ALL.into_iter().enumerate().map(
                    |(idx, candidate)| {
                        render_choice_pill(
                            ("settings-default-model-policy", idx),
                            candidate.label(),
                            policy == candidate,
                            theme,
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.select_new_session_model_policy(candidate, cx);
                        }))
                    },
                )),
        )
        .child(
            div()
                .text_size(px(theme.typo.caption_size))
                .text_color(theme.text_muted)
                .child(policy.desc()),
        );

    match policy {
        NewSessionModelPolicy::FollowLast => {
            let mut summary_box = div()
                .p(px(10.))
                .rounded(theme.r_control)
                .bg(theme.inset)
                .border_1()
                .border_color(theme.line)
                .flex()
                .flex_col()
                .gap(px(6.))
                .child(render_field_label(theme, "各引擎上一次选用模型（自动记录）"));
            for harness in [HarnessKind::Codex, HarnessKind::Pi, HarnessKind::Agy] {
                let recorded = prefs
                    .last_used_model(harness)
                    .map(str::to_string)
                    .unwrap_or_else(|| "尚未记录（回退默认首个模型）".to_string());
                summary_box = summary_box.child(render_kv_row(
                    theme,
                    harness.label(),
                    recorded,
                    prefs.last_used_model(harness).is_some(),
                ));
            }
            card = card.child(summary_box);
        }
        NewSessionModelPolicy::Manual => {
            let harness_tabs = div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .gap(px(6.))
                        .children(
                            [HarnessKind::Codex, HarnessKind::Pi, HarnessKind::Agy]
                                .into_iter()
                                .enumerate()
                                .map(|(idx, harness)| {
                                    let label = match prefs.manual_default_model(harness) {
                                        Some(id) => format!("{} · {}", harness.label(), id),
                                        None => harness.label().to_string(),
                                    };
                                    render_choice_pill(
                                        ("settings-manual-model-harness", idx),
                                        label,
                                        selected_harness == harness,
                                        theme,
                                    )
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.select_default_model_harness(harness, window, cx);
                                    }))
                                }),
                        ),
                )
                .child(
                    div()
                        .id("settings-sync-harness-models")
                        .h(px(26.))
                        .px(px(10.))
                        .rounded(theme.r_control)
                        .cursor_pointer()
                        .bg(theme.inset)
                        .border_1()
                        .border_color(theme.line_strong)
                        .hover(|s| s.bg(theme.hover))
                        .active(|s| s.bg(theme.active))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(5.))
                        .flex_shrink_0()
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.refresh_harness_models_from_settings(selected_harness, cx);
                        }))
                        .child(
                            svg()
                                .path(IconName::RotateCcw.path())
                                .size(px(11.))
                                .text_color(theme.text_muted),
                        )
                        .child(
                            div()
                                .text_size(px(theme.typo.caption_size))
                                .text_color(theme.text)
                                .child(format!("同步 {} 模型", selected_harness.label())),
                        ),
                );

            let mut model_pills = div()
                .flex()
                .flex_row()
                .flex_wrap()
                .gap(px(6.))
                .child(
                    render_choice_pill(
                        "settings-manual-model-none",
                        "未指定（自动回退）",
                        !has_manual,
                        theme,
                    )
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.select_manual_default_model(selected_harness, None, window, cx);
                    })),
                );

            for (idx, opt) in models.iter().enumerate() {
                let opt_id = opt.id.clone();
                let is_selected = current_manual
                    .as_deref()
                    .is_some_and(|cur| cur.eq_ignore_ascii_case(&opt.id));
                let pill_label = if opt.label.eq_ignore_ascii_case(&opt.id) {
                    opt.label.clone()
                } else {
                    format!("{} ({})", opt.label, opt.id)
                };
                model_pills = model_pills.child(
                    render_choice_pill(
                        ("settings-manual-model-opt", idx),
                        pill_label,
                        is_selected,
                        theme,
                    )
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.select_manual_default_model(
                            selected_harness,
                            Some(opt_id.clone()),
                            window,
                            cx,
                        );
                    })),
                );
            }

            let manual_input_row = div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .child(
                            Input::new(window_view.manual_model_input())
                                .text_size(px(theme.typo.ui_size)),
                        ),
                )
                .child(
                    div()
                        .id("settings-save-manual-model")
                        .h(px(28.))
                        .px(px(10.))
                        .rounded(theme.r_control)
                        .cursor_pointer()
                        .bg(if manual_saved {
                            success_sig.bg
                        } else {
                            theme.ink
                        })
                        .when(manual_saved, |b| {
                            b.border_1().border_color(success_sig.border)
                        })
                        .hover(|s| s.opacity(0.9))
                        .active(|s| s.bg(theme.press_ink_bg()))
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_center()
                        .gap(px(4.))
                        .flex_shrink_0()
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.save_manual_default_model_input(window, cx);
                        }))
                        .when(manual_saved, |b| {
                            b.child(
                                svg()
                                    .path(IconName::Check.path())
                                    .size(px(11.))
                                    .text_color(success_sig.ink),
                            )
                        })
                        .child(
                            div()
                                .text_size(px(theme.typo.caption_size))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(if manual_saved {
                                    success_sig.ink
                                } else {
                                    theme.ink_fg
                                })
                                .child(if manual_saved { "已应用" } else { "应用模型" }),
                        ),
                )
                .when(has_manual, |row| {
                    row.child(
                        div()
                            .id("settings-clear-manual-model")
                            .h(px(28.))
                            .px(px(10.))
                            .rounded(theme.r_control)
                            .cursor_pointer()
                            .bg(theme.panel)
                            .border_1()
                            .border_color(theme.line_strong)
                            .hover(|s| s.bg(theme.hover))
                            .active(|s| s.bg(theme.active))
                            .flex()
                            .items_center()
                            .justify_center()
                            .flex_shrink_0()
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.select_manual_default_model(
                                    selected_harness,
                                    None,
                                    window,
                                    cx,
                                );
                            }))
                            .child(
                                div()
                                    .text_size(px(theme.typo.caption_size))
                                    .text_color(theme.text_muted)
                                    .child("清空"),
                            ),
                    )
                });

            card = card.child(
                div()
                    .p(px(10.))
                    .rounded(theme.r_control)
                    .bg(theme.inset)
                    .border_1()
                    .border_color(theme.line)
                    .flex()
                    .flex_col()
                    .gap(px(8.))
                    .child(harness_tabs)
                    .child(render_field_label(theme, "从已同步/已知模型中选择"))
                    .child(model_pills)
                    .child(render_field_label(theme, "或直接指定模型 ID（留空清空）"))
                    .child(manual_input_row)
                    .child(render_kv_row(
                        theme,
                        "该引擎最近一次选用模型",
                        current_last
                            .clone()
                            .unwrap_or_else(|| "尚未记录".to_string()),
                        current_last.is_some(),
                    )),
            );
        }
    }

    let mut thinking_box = div()
        .p(px(10.))
        .rounded(theme.r_control)
        .bg(theme.inset)
        .border_1()
        .border_color(theme.line)
        .flex()
        .flex_col()
        .gap(px(10.))
        .child(render_field_label(
            theme,
            "各引擎默认思考档位（新会话与 delegate start 自动继承）",
        ));

    for harness in [HarnessKind::Codex, HarnessKind::Pi, HarnessKind::Agy] {
        let current_thinking = prefs.default_thinking_level(harness);
        let effective_model_summary = prefs
            .desired_new_session_model(harness)
            .map(|id| format!("默认模型：{id}"))
            .unwrap_or_else(|| "默认模型：自动回退".to_string());
        let thinking_summary = current_thinking
            .map(|lvl| format!("当前思考：{}", lvl.label()))
            .unwrap_or_else(|| "当前思考：未指定（默认）".to_string());
        let key = harness.code();

        let mut pills = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .gap(px(6.))
            .child(
                render_choice_pill(
                    SharedString::from(format!("settings-default-thinking-{key}-none")),
                    "未指定",
                    current_thinking.is_none(),
                    theme,
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.select_default_thinking_level(harness, None, cx);
                })),
            );

        for &level in ThinkingLevel::ALL {
            let level_code = level.code();
            pills = pills.child(
                render_choice_pill(
                    SharedString::from(format!("settings-default-thinking-{key}-{level_code}")),
                    level.label(),
                    current_thinking == Some(level),
                    theme,
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.select_default_thinking_level(harness, Some(level), cx);
                })),
            );
        }

        thinking_box = thinking_box.child(
            div()
                .pt(px(8.))
                .border_t_1()
                .border_color(theme.line)
                .flex()
                .flex_col()
                .gap(px(6.))
                .child(
                    div()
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
                                .gap(px(8.))
                                .min_w(px(0.))
                                .child(
                                    div()
                                        .text_size(px(theme.typo.ui_sm_size))
                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                        .text_color(theme.text)
                                        .flex_shrink_0()
                                        .child(harness.label()),
                                )
                                .child(
                                    div()
                                        .text_size(px(theme.typo.caption_size))
                                        .text_color(theme.text_muted)
                                        .truncate()
                                        .child(effective_model_summary),
                                ),
                        )
                        .child(
                            div()
                                .text_size(px(theme.typo.caption_size))
                                .text_color(theme.text_faint)
                                .flex_shrink_0()
                                .child(thinking_summary),
                        ),
                )
                .child(pills),
        );
    }

    card = card.child(thinking_box);

    card
}

fn render_engine_probe_row(
    harness: HarnessKind,
    theme: &GpuiTheme,
    window_view: &SettingsWindow,
    cx: &mut Context<SettingsWindow>,
) -> impl IntoElement {
    let snap = window_view.snapshot();
    let probe = window_view.engine_probe(harness);
    let reclaim = snap.process_reclaim.get(&harness);
    let path_input = window_view.harness_path_input(harness);

    let (found, resolved_path, source_label, has_custom) = match probe {
        Some(p) => (
            p.found_path.is_some(),
            p.found_path
                .clone()
                .unwrap_or_else(|| "未在本机探测到可执行文件".to_string()),
            p.source_label
                .clone()
                .unwrap_or_else(|| "未发现".to_string()),
            p.custom_override.is_some(),
        ),
        None => (false, "未探测".to_string(), "未探测".to_string(), false),
    };

    let status_sig = theme.signal(if found {
        SignalPriority::Success
    } else {
        SignalPriority::Error
    });

    let runtime_status = match reclaim {
        Some(r) if r.process_running => {
            format!("运行中 · {} 子进程", r.alive_child_processes)
        }
        Some(r) => format!("待命 · {}", r.message),
        None => "待机（按需懒启动）".to_string(),
    };

    let key = harness.code();
    div()
        .p(px(10.))
        .rounded(theme.r_control)
        .bg(theme.inset)
        .border_1()
        .border_color(theme.line)
        .flex()
        .flex_col()
        .gap(px(8.))
        .child(
            div()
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
                        .gap(px(8.))
                        .child(
                            div()
                                .text_size(px(theme.typo.ui_sm_size))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(theme.text)
                                .child(harness.label()),
                        )
                        .child(
                            div()
                                .px(px(6.))
                                .h(px(24.))
                                .rounded(theme.r_chip)
                                .bg(status_sig.bg)
                                .border_1()
                                .border_color(status_sig.border)
                                .flex()
                                .items_center()
                                .child(
                                    div()
                                        .text_size(px(theme.typo.caption_size))
                                        .font_weight(gpui::FontWeight::MEDIUM)
                                        .text_color(status_sig.ink)
                                        .child(if found {
                                            format!("已发现 ({source_label})")
                                        } else {
                                            "未发现".to_string()
                                        }),
                                ),
                        ),
                )
                .child(
                    div()
                        .text_size(px(theme.typo.caption_size))
                        .text_color(theme.text_muted)
                        .font_features(theme.tabular_nums())
                        .child(runtime_status),
                ),
        )
        .child(render_kv_row(theme, "解析路径", resolved_path, true))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.))
                .child(
                    div().flex_1().min_w(px(0.)).child(
                        Input::new(path_input).text_size(px(theme.typo.ui_size)),
                    ),
                )
                .child({
                    let path_saved = window_view
                        .is_inline_checked(&format!("settings-save-path-{key}"));
                    let sig = theme.signal(SignalPriority::Success);
                    div()
                        .id(SharedString::from(format!("settings-save-path-{key}")))
                        .h(px(28.))
                        .px(px(10.))
                        .rounded(theme.r_control)
                        .cursor_pointer()
                        .bg(if path_saved { sig.bg } else { theme.ink })
                        .when(path_saved, |b| b.border_1().border_color(sig.border))
                        .hover(|s| s.opacity(0.9))
                        .active(|s| s.bg(theme.press_ink_bg()))
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_center()
                        .gap(px(4.))
                        .flex_shrink_0()
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.save_harness_binary_path(harness, window, cx);
                        }))
                        .when(path_saved, |b| {
                            b.child(
                                svg()
                                    .path(IconName::Check.path())
                                    .size(px(11.))
                                    .text_color(sig.ink),
                            )
                        })
                        .child(
                            div()
                                .text_size(px(theme.typo.caption_size))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(if path_saved { sig.ink } else { theme.ink_fg })
                                .child(if path_saved { "已保存" } else { "保存路径" }),
                        )
                })
                .when(has_custom, |row| {
                    row.child(
                        div()
                            .id(SharedString::from(format!("settings-reset-path-{key}")))
                            .h(px(28.))
                            .px(px(10.))
                            .rounded(theme.r_control)
                            .cursor_pointer()
                            .bg(theme.panel)
                            .border_1()
                            .border_color(theme.line_strong)
                            .hover(|s| s.bg(theme.hover))
                            .active(|s| s.bg(theme.active))
                            .flex()
                            .items_center()
                            .justify_center()
                            .flex_shrink_0()
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.reset_harness_binary_path(harness, window, cx);
                            }))
                            .child(
                                div()
                                    .text_size(px(theme.typo.caption_size))
                                    .text_color(theme.text_muted)
                                    .child("恢复自动"),
                            ),
                    )
                }),
        )
}

fn render_slash_template_manager_card(
    theme: &GpuiTheme,
    window_view: &SettingsWindow,
    cx: &mut Context<SettingsWindow>,
) -> impl IntoElement {
    let snap = window_view.snapshot();
    let templates = &snap.slash_templates;
    let editing_name = window_view.tpl_editing_original_name().map(str::to_string);
    let is_editing = editing_name.is_some();
    let selected_harness = window_view.tpl_harness();
    let selected_thinking = window_view.tpl_thinking();

    render_section_card(theme, "本地 `/` 提示词模板管理（V3-10）")
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.))
                .child(
                    div()
                        .text_size(px(theme.typo.caption_size))
                        .text_color(theme.text_muted)
                        .child("严格支持可选 3 字段头（harness / model / thinking），保存或删除后立即同步主窗 `/` 补全菜单。"),
                )
                .child(
                    div()
                        .font(theme.fonts.mono_font.clone())
                        .font_features(theme.tabular_nums())
                        .text_size(px(theme.typo.caption_size))
                        .text_color(theme.text_faint)
                        .flex_shrink_0()
                        .child(format!("{} 个模板", templates.len())),
                ),
        )
        .child(
            div()
                .w_full()
                .rounded(theme.r_control)
                .bg(theme.inset)
                .border_1()
                .border_color(theme.line)
                .flex()
                .flex_row()
                // Left list column
                .child(
                    div()
                        .w(px(196.))
                        .flex_shrink_0()
                        .border_r_1()
                        .border_color(theme.line)
                        .p(px(8.))
                        .flex()
                        .flex_col()
                        .gap(px(6.))
                        .child(
                            div()
                                .id("settings-btn-new-slash-template")
                                .h(px(28.))
                                .px(px(8.))
                                .rounded(theme.r_control)
                                .bg(theme.panel)
                                .border_1()
                                .border_color(theme.line_strong)
                                .cursor_pointer()
                                .hover(|s| s.bg(theme.hover))
                                .active(|s| s.bg(theme.active))
                                .flex()
                                .flex_row()
                                .items_center()
                                .justify_center()
                                .gap(px(5.))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.begin_new_slash_template(window, cx);
                                }))
                                .child(
                                    svg()
                                        .path(IconName::Plus.path())
                                        .size(px(12.))
                                        .text_color(theme.text_muted),
                                )
                                .child(
                                    div()
                                        .text_size(px(theme.typo.caption_size))
                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                        .text_color(theme.text)
                                        .child("新建模板"),
                                ),
                        )
                        .when(templates.is_empty(), |col| {
                            col.child(
                                div()
                                    .px(px(6.))
                                    .py(px(10.))
                                    .text_size(px(theme.typo.caption_size))
                                    .text_color(theme.text_ghost)
                                    .child("暂无本地模板"),
                            )
                        })
                        .children(templates.iter().enumerate().map(|(idx, tpl)| {
                            let active = editing_name.as_deref() == Some(tpl.name.as_str());
                            let edit_tpl = tpl.clone();
                            let cfg = tpl.config_summary();
                            div()
                                .id(("settings-tpl-item", idx))
                                .px(px(8.))
                                .py(px(6.))
                                .rounded(theme.r_control)
                                .cursor_pointer()
                                .when(active, |r| r.bg(theme.active))
                                .when(!active, |r| r.hover(|s| s.bg(theme.hover)))
                                .active(|s| s.bg(theme.active))
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.edit_slash_template(edit_tpl.clone(), window, cx);
                                }))
                                .flex()
                                .flex_col()
                                .gap(px(2.))
                                .child(
                                    div()
                                        .font(theme.fonts.mono_font.clone())
                                        .text_size(px(theme.typo.ui_sm_size))
                                        .font_weight(gpui::FontWeight::MEDIUM)
                                        .text_color(theme.text)
                                        .truncate()
                                        .child(tpl.display_command()),
                                )
                                .when(!tpl.description.is_empty(), |row| {
                                    row.child(
                                        div()
                                            .text_size(px(theme.typo.caption_size))
                                            .text_color(theme.text_muted)
                                            .truncate()
                                            .child(tpl.description.clone()),
                                    )
                                })
                                .when_some(cfg, |row, summary| {
                                    row.child(
                                        div()
                                            .text_size(px(theme.typo.caption_size))
                                            .text_color(theme.text_faint)
                                            .truncate()
                                            .child(summary),
                                    )
                                })
                        })),
                )
                // Right form editor
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .p(px(12.))
                        .flex()
                        .flex_col()
                        .gap(px(10.))
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .gap(px(8.))
                                .child(
                                    div()
                                        .w(px(150.))
                                        .flex()
                                        .flex_col()
                                        .gap(px(4.))
                                        .child(render_field_label(theme, "命令名（不含 /）"))
                                        .child(
                                            Input::new(window_view.tpl_name_input())
                                                .text_size(px(theme.typo.ui_size)),
                                        ),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w(px(0.))
                                        .flex()
                                        .flex_col()
                                        .gap(px(4.))
                                        .child(render_field_label(theme, "简介（可选）"))
                                        .child(
                                            Input::new(window_view.tpl_desc_input())
                                                .text_size(px(theme.typo.ui_size)),
                                        ),
                                ),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(4.))
                                .child(render_field_label(theme, "1/3 · harness（可选）"))
                                .child(
                                    div()
                                        .flex()
                                        .flex_row()
                                        .flex_wrap()
                                        .gap(px(5.))
                                        .children(
                                            [
                                                (None, "不指定"),
                                                (Some(HarnessKind::Codex), "Codex"),
                                                (Some(HarnessKind::Pi), "Pi"),
                                                (Some(HarnessKind::Agy), "agy"),
                                            ]
                                            .into_iter()
                                            .enumerate()
                                            .map(|(i, (val, label))| {
                                                render_choice_pill(
                                                    ("settings-tpl-harness", i),
                                                    label,
                                                    selected_harness == val,
                                                    theme,
                                                )
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.set_slash_template_harness(val, cx);
                                                }))
                                            }),
                                        ),
                                ),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(4.))
                                .child(render_field_label(theme, "2/3 · model（可选模型 ID）"))
                                .child(
                                    Input::new(window_view.tpl_model_input())
                                        .text_size(px(theme.typo.ui_size)),
                                ),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(4.))
                                .child(render_field_label(theme, "3/3 · thinking（可选思考档位）"))
                                .child(
                                    div()
                                        .flex()
                                        .flex_row()
                                        .flex_wrap()
                                        .gap(px(5.))
                                        .children(
                                            std::iter::once((None, "不指定"))
                                                .chain(
                                                    ThinkingLevel::ALL
                                                        .iter()
                                                        .map(|&lvl| (Some(lvl), lvl.label())),
                                                )
                                                .enumerate()
                                                .map(|(i, (val, label))| {
                                                render_choice_pill(
                                                    ("settings-tpl-thinking", i),
                                                    label,
                                                    selected_thinking == val,
                                                    theme,
                                                )
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.set_slash_template_thinking(val, cx);
                                                }))
                                            }),
                                        ),
                                ),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(4.))
                                .child(render_field_label(
                                    theme,
                                    "提示词正文（可粘贴含 --- 3 字段头的 Markdown）",
                                ))
                                .child(
                                    div()
                                        .rounded(theme.r_control)
                                        .bg(theme.panel)
                                        .border_1()
                                        .border_color(theme.line)
                                        .p(px(6.))
                                        .child(
                                            Textarea::new(window_view.tpl_body_textarea())
                                                .appearance(false)
                                                .bordered(false)
                                                .text_size(px(theme.typo.ui_size)),
                                        ),
                                ),
                        )
                        .child(
                            div()
                                .pt(px(2.))
                                .flex()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .gap(px(8.))
                                .child(
                                    div().when(is_editing, |wrap| {
                                        let del_name = editing_name.clone().unwrap_or_default();
                                        let del_sig = theme.signal(SignalPriority::Error);
                                        wrap.child(
                                            div()
                                                .id("settings-btn-delete-slash-template")
                                                .min_w(px(crate::theme::MIN_DANGEROUS_HIT_SIZE))
                                                .px(px(10.))
                                                .h(px(28.))
                                                .rounded(theme.r_control)
                                                .bg(del_sig.bg)
                                                .border_1()
                                                .border_color(del_sig.border)
                                                .cursor_pointer()
                                                .hover(move |s| s.bg(del_sig.dot.opacity(0.22)))
                                                .active(|s| s.bg(theme.press_danger_bg()))
                                                .on_click(cx.listener(
                                                    move |this, _, _, cx| {
                                                        this.request_delete_slash_template(
                                                            del_name.clone(),
                                                            cx,
                                                        );
                                                    },
                                                ))
                                                .flex()
                                                .items_center()
                                                .child(
                                                    div()
                                                        .text_size(px(theme.typo.caption_size))
                                                        .font_weight(gpui::FontWeight::MEDIUM)
                                                        .text_color(del_sig.ink)
                                                        .child("删除模板"),
                                                ),
                                        )
                                    }),
                                )
                                .child({
                                    let tpl_saved = window_view
                                        .is_inline_checked("settings-btn-save-slash-template");
                                    let sig = theme.signal(SignalPriority::Success);
                                    div()
                                        .id("settings-btn-save-slash-template")
                                        .px(px(12.))
                                        .h(px(28.))
                                        .rounded(theme.r_control)
                                        .bg(if tpl_saved { sig.bg } else { theme.ink })
                                        .when(tpl_saved, |b| b.border_1().border_color(sig.border))
                                        .cursor_pointer()
                                        .hover(|s| s.opacity(0.9))
                                        .active(|s| s.bg(theme.press_ink_bg()))
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.save_slash_template_form(window, cx);
                                        }))
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap(px(4.))
                                        .when(tpl_saved, |b| {
                                            b.child(
                                                svg()
                                                    .path(IconName::Check.path())
                                                    .size(px(11.))
                                                    .text_color(sig.ink),
                                            )
                                        })
                                        .child(
                                            div()
                                                .text_size(px(theme.typo.caption_size))
                                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                                .text_color(if tpl_saved {
                                                    sig.ink
                                                } else {
                                                    theme.ink_fg
                                                })
                                                .child(if tpl_saved {
                                                    "已保存"
                                                } else if is_editing {
                                                    "保存修改"
                                                } else {
                                                    "创建模板"
                                                }),
                                        )
                                }),
                        ),
                ),
        )
}
