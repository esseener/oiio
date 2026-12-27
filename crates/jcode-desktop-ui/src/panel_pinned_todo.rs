//! 原生 GPUI + Theme 2.0 底部悬浮待办舱视图。
//!
//! 挂载在底部 `render_composer_dock` 垂直流式栈中，与活动条、审批卡和输入框自然衔接。
use std::collections::BTreeMap;

use super::*;
use jcode_sdk::todo::{
    canonical_todo_status, todo_status_is_cancelled, todo_status_is_completed,
};

/// 活跃的待办项：未完成且未取消。别名拼写（`done`, `canceled` 等）由 SDK 规范化函数处理。
pub(super) fn is_active_todo(item: &TodoCardItem) -> bool {
    !todo_status_is_completed(&item.status) && !todo_status_is_cancelled(&item.status)
}

pub(super) fn has_active_todos(todos: &[TodoCardItem]) -> bool {
    todos.iter().any(is_active_todo)
}

/// 全计划进度 `(done, total)`：`done` 统计已完成项，`total` 统计所有未取消项。
/// 可见列表仅保留活跃项，但进度始终基于完整列表计算，避免完成任务时进度条倒退。
pub(super) fn pinned_progress(todos: &[TodoCardItem]) -> (usize, usize) {
    let done = todos
        .iter()
        .filter(|item| todo_status_is_completed(&item.status))
        .count();
    let total = todos
        .iter()
        .filter(|item| !todo_status_is_cancelled(&item.status))
        .count();
    (done, total)
}

fn item_is_blocked(item: &TodoCardItem) -> bool {
    item.requires_user_auth.is_some()
        || item.waiting_on.as_ref().is_some_and(|ids| !ids.is_empty())
        || !item.blocked_by.is_empty()
}

fn status_label(item: &TodoCardItem, zh: bool) -> &'static str {
    if item.requires_user_auth.is_some() {
        if zh { "需登录" } else { "Auth" }
    } else if item.waiting_on.as_ref().is_some_and(|ids| !ids.is_empty()) {
        if zh { "等待中" } else { "Waiting" }
    } else if !item.blocked_by.is_empty() {
        if zh { "已阻塞" } else { "Blocked" }
    } else {
        match canonical_todo_status(&item.status).unwrap_or("pending") {
            "in_progress" => {
                if zh {
                    "进行中"
                } else {
                    "Active"
                }
            }
            _ => {
                if zh {
                    "待办"
                } else {
                    "Pending"
                }
            }
        }
    }
}

fn blocker_text(item: &TodoCardItem, zh: bool) -> Option<String> {
    if let Some(auth) = item.requires_user_auth.as_ref() {
        let reason = auth.reason.trim();
        if reason.is_empty() {
            return Some(if zh {
                "需要用户登录".to_string()
            } else {
                "Sign in required".to_string()
            });
        }
        return Some(reason.to_string());
    }
    if item.waiting_on.as_ref().is_some_and(|ids| !ids.is_empty()) {
        let reason = item
            .waiting_reason
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        return Some(match reason {
            Some(r) => r.to_string(),
            None => {
                if zh {
                    "等待依赖完成".to_string()
                } else {
                    "Waiting".to_string()
                }
            }
        });
    }
    if !item.blocked_by.is_empty() {
        return Some(if zh {
            format!("被 {} 项阻塞", item.blocked_by.len())
        } else {
            format!("Blocked by {}", item.blocked_by.len())
        });
    }
    None
}

impl Panel {
    pub(super) fn render_pinned_todo(
        &self,
        payload: &TodoCardPayload,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let theme = Theme::global();
        let zh = jcode_desktop_i18n::is_zh();
        let active_items: Vec<&TodoCardItem> = payload
            .todos
            .iter()
            .filter(|item| is_active_todo(item))
            .collect();
        let (done, total) = pinned_progress(&payload.todos);
        let ratio = if total == 0 {
            0.0_f32
        } else {
            (done as f32 / total as f32).clamp(0.0, 1.0)
        };
        let expanded = self.todos_expanded;

        // 折叠摘要优先级：需用户认证 > 进行中 > 第一个活跃项。
        let summary_idx = active_items
            .iter()
            .position(|item| item.requires_user_auth.is_some())
            .or_else(|| {
                active_items
                    .iter()
                    .position(|item| canonical_todo_status(&item.status) == Some("in_progress"))
            })
            .unwrap_or(0);
        let summary_item = active_items.get(summary_idx).copied();
        let summary_stage = summary_item.and_then(|item| item.stage);
        let summary_blocker = summary_item.and_then(|item| blocker_text(item, zh));
        let has_any_blocker = active_items.iter().any(|item| item_is_blocked(item));

        let stage_pill_text = match summary_stage {
            Some(stage) => {
                if zh {
                    format!("阶段 {stage}")
                } else {
                    format!("Phase {stage}")
                }
            }
            None => {
                if zh {
                    "计划".to_string()
                } else {
                    "Plan".to_string()
                }
            }
        };
        let progress_label = if zh {
            format!("已完成 {done}/{total}")
        } else {
            format!("{done}/{total}")
        };
        let toggle_label = if expanded {
            if zh { "收起 ▾" } else { "Hide ▾" }
        } else if zh {
            "展开 ▸"
        } else {
            "Show ▸"
        };

        let progress_bar = div()
            .flex_none()
            .w(px(64.0))
            .h(px(3.0))
            .rounded_full()
            .bg(theme.progress_track_bg())
            .overflow_hidden()
            .child(
                div()
                    .h_full()
                    .rounded_full()
                    .bg(theme.progress_fill_bg())
                    .w(gpui::relative(ratio)),
            );

        let header_row = div()
            .debug_selector(|| "pinned-todo-progress".into())
            .w_full()
            .min_w_0()
            .h(px(34.0))
            .px_2p5()
            .flex()
            .items_center()
            .justify_between()
            .gap_2()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .flex_none()
                            .px_2()
                            .py(px(1.5))
                            .rounded_full()
                            .bg(theme.surface_pill_bg(summary_item.is_some_and(|item| {
                                canonical_todo_status(&item.status) == Some("in_progress")
                            })))
                            .border_1()
                            .border_color(theme.surface_pill_border(summary_item.is_some_and(
                                |item| canonical_todo_status(&item.status) == Some("in_progress"),
                            )))
                            .text_size(crate::ui_scale::px(10.5))
                            .font_weight(gpui::FontWeight::MEDIUM)
                            .text_color(theme.TEXT)
                            .whitespace_nowrap()
                            .child(stage_pill_text),
                    )
                    .when(!expanded, |el| {
                        el.when_some(summary_item, |el, item| {
                            el.child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_size(crate::ui_scale::px(11.5))
                                    .text_color(theme.TEXT)
                                    .child(text_selection::plain(
                                        self.transcript_selection.clone(),
                                        format!("pinned-todo-summary-{summary_idx}"),
                                        item.content.clone(),
                                        window,
                                        cx,
                                    )),
                            )
                        })
                    })
                    .when(expanded, |el| {
                        el.child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_size(crate::ui_scale::px(11.5))
                                .text_color(theme.TEXT_DIM)
                                .child(
                                    payload
                                        .plan
                                        .title
                                        .clone()
                                        .unwrap_or_else(|| {
                                            if zh {
                                                "当前任务计划".to_string()
                                            } else {
                                                "Active plan".to_string()
                                            }
                                        }),
                                ),
                        )
                    })
                    .when(has_any_blocker && !expanded, |el| {
                        el.child(
                            div()
                                .debug_selector(|| "pinned-todo-blocker".into())
                                .flex_none()
                                .px_2()
                                .py(px(1.0))
                                .rounded_full()
                                .bg(theme.surface_pill_bg(false))
                                .border_1()
                                .border_color(theme.WARN.opacity(0.45))
                                .text_size(crate::ui_scale::px(10.0))
                                .text_color(theme.WARN)
                                .whitespace_nowrap()
                                .child(
                                    summary_blocker.unwrap_or_else(|| {
                                        if zh {
                                            "待处理".to_string()
                                        } else {
                                            "Blocked".to_string()
                                        }
                                    }),
                                ),
                        )
                    }),
            )
            .child(
                div()
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .flex_none()
                            .text_size(crate::ui_scale::px(10.5))
                            .font_family(theme.FONT_MONO)
                            .text_color(theme.TEXT_DIM)
                            .whitespace_nowrap()
                            .child(progress_label),
                    )
                    .child(progress_bar)
                    .child(
                        div()
                            .flex_none()
                            .px_2()
                            .py(px(1.5))
                            .rounded_full()
                            .bg(theme.surface_pill_bg(false))
                            .border_1()
                            .border_color(theme.surface_pill_border(false))
                            .text_size(crate::ui_scale::px(10.0))
                            .text_color(theme.TEXT_DIM)
                            .whitespace_nowrap()
                            .child(toggle_label),
                    ),
            );

        let intention_row = payload
            .plan
            .user_intention
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|intention| {
                div()
                    .debug_selector(|| "pinned-todo-intention".into())
                    .w_full()
                    .min_w_0()
                    .px_3()
                    .pt_2()
                    .text_size(crate::ui_scale::px(11.0))
                    .text_color(theme.TEXT_DIM)
                    .truncate()
                    .child(intention.to_owned())
            });

        let mut drawer_section = None;
        if expanded {
            let mut grouped: BTreeMap<Option<u32>, Vec<(usize, &TodoCardItem)>> = BTreeMap::new();
            for (idx, item) in active_items.iter().enumerate() {
                grouped.entry(item.stage).or_default().push((idx, *item));
            }
            let mut list = div()
                .id("pinned-todo-scroll")
                .w_full()
                .min_w_0()
                .max_h(px(210.0))
                .overflow_y_scroll()
                .px_2p5()
                .pt_1p5()
                .pb_1()
                .flex()
                .flex_col()
                .gap_1p5();

            for (stage_idx, (stage, rows)) in grouped.into_iter().enumerate() {
                if let Some(n) = stage {
                    list = list.child(
                        div()
                            .debug_selector(move || format!("pinned-todo-phase-{n}"))
                            .px_1()
                            .pt(px(if stage_idx == 0 { 0.0 } else { 2.0 }))
                            .text_size(crate::ui_scale::px(10.0))
                            .font_weight(gpui::FontWeight::MEDIUM)
                            .text_color(theme.TEXT_FAINT)
                            .child(if zh {
                                format!("阶段 {n}")
                            } else {
                                format!("Phase {n}")
                            }),
                    );
                }
                for (row_idx, (item_idx, item)) in rows.into_iter().enumerate() {
                    let is_active = canonical_todo_status(&item.status) == Some("in_progress");
                    let blocked = item_is_blocked(item);
                    let status = status_label(item, zh);
                    let status_color = if blocked {
                        theme.WARN
                    } else if is_active {
                        theme.ACCENT
                    } else {
                        theme.TEXT_DIM
                    };
                    let mut badge = div()
                        .flex_none()
                        .px_1p5()
                        .py(px(1.0))
                        .rounded_full()
                        .text_size(crate::ui_scale::px(10.0))
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(status_color)
                        .whitespace_nowrap()
                        .child(status)
                        .into_any_element();
                    if let Some(confidence) = todo_confidence_label(item) {
                        badge = div()
                            .id(("pinned-todo-confidence", item_idx))
                            .debug_selector(|| "todo-row-confidence".into())
                            .flex_none()
                            .px_1p5()
                            .py(px(1.0))
                            .rounded_full()
                            .text_size(crate::ui_scale::px(10.0))
                            .font_weight(gpui::FontWeight::MEDIUM)
                            .text_color(status_color)
                            .whitespace_nowrap()
                            .tooltip(move |_, cx| {
                                let label = if zh {
                                    format!("置信度：{confidence}")
                                } else {
                                    format!("Confidence: {confidence}")
                                };
                                cx.new(|_| usage::MeterTooltip(label)).into()
                            })
                            .child(status)
                            .into_any_element();
                    }

                    list = list.child(
                        div()
                            .w_full()
                            .min_w_0()
                            .px_2p5()
                            .py_1()
                            .rounded_full()
                            .bg(theme.surface_pill_bg(is_active))
                            .border_1()
                            .border_color(theme.surface_pill_border(is_active))
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_size(crate::ui_scale::px(11.5))
                                    .text_color(if is_active {
                                        theme.TEXT
                                    } else {
                                        theme.TEXT_DIM
                                    })
                                    .child(text_selection::plain(
                                        self.transcript_selection.clone(),
                                        format!("pinned-todo-task-{stage_idx}-{row_idx}"),
                                        item.content.clone(),
                                        window,
                                        cx,
                                    )),
                            )
                            .child(badge),
                    );
                }
            }

            if let Some(goal) = jcode_desktop_harness::todo_summary::aggregate(&payload.goals) {
                list = list.child(div().px_1().pt_1().child(render_todo_gate_row(&goal)));
            }
            drawer_section = Some(list);
        }

        div()
            .id("pinned-todo-card")
            .debug_selector(|| "pinned-todo-card".into())
            .w_full()
            .min_w_0()
            .rounded(Theme::radius_card())
            .border_1()
            .border_color(theme.surface_float_border())
            .bg(theme.surface_float_bg())
            .flex()
            .flex_col()
            .overflow_hidden()
            .role(gpui::Role::Button)
            .aria_label(if expanded {
                if zh {
                    "收起待办清单"
                } else {
                    "Collapse todo list"
                }
            } else if zh {
                "展开待办清单"
            } else {
                "Expand todo list"
            })
            .cursor_pointer()
            .on_click(cx.listener(|panel, event: &gpui::ClickEvent, _, cx| {
                // 划选拖拽结束也会触发 click 事件，不应误切换折叠状态。
                if let gpui::ClickEvent::Mouse(mouse) = event
                    && (mouse.down.click_count > 1
                        || (mouse.up.position - mouse.down.position).magnitude() > 4.)
                {
                    return;
                }
                panel.todos_expanded = !panel.todos_expanded;
                cx.notify();
            }))
            .children(intention_row)
            .children(drawer_section)
            .child(header_row)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[gpui::test]
    fn pinned_todo_renders_bottom_dock_capsule_and_toggles_drawer(cx: &mut gpui::TestAppContext) {
        let (panel, vcx) = cx.add_window_view(|_, cx| {
            let mut panel = Panel::new(
                "pinned-todo-test".into(),
                None,
                None,
                crate::harness::spawn_inert(),
                cx,
            );
            let snapshot = parse_todo_tool_output(r#"[
                {"name":"Read request","status":"completed","stage":1,"group":"Research","waiting_on":null},
                {"name":"Make βeta selectable","status":"in_progress","phase":2,"lane":"Design","assigned_to":"@self"},
                {"name":"Deploy","status":"pending","stage":3,"group":"Review","requires_user_auth":{"reason":"Sign in"}}
            ] Plan: {"user_intention":"Review the change together","understands_user_intent":"partial"}"#).unwrap();
            *panel.items = vec![Item::Todos(snapshot)];
            panel
        });
        let window = vcx.update(|window, _| window.window_handle());
        vcx.simulate_window_resize(window, gpui::size(px(390.), px(844.)));
        vcx.run_until_parked();
        let compact = vcx.debug_bounds("pinned-todo-card").unwrap();
        let dock = vcx.debug_bounds("composer-dock").unwrap();
        let progress = vcx.debug_bounds("pinned-todo-progress").unwrap();
        assert!(compact.top() >= dock.top());
        assert!(compact.bottom() <= dock.bottom());
        assert!(vcx.debug_bounds("pinned-todo-blocker").is_some());
        assert!(
            vcx.debug_bounds("selectable-text-pinned-todo-summary-1")
                .is_some()
        );
        assert!(vcx.debug_bounds("selectable-text-pinned-todo-summary-0").is_none());
        assert!(
            vcx.debug_bounds("selectable-text-pinned-todo-task-0-0")
                .is_none()
        );
        vcx.simulate_click(progress.center(), gpui::Modifiers::default());
        vcx.run_until_parked();
        assert!(panel.read_with(vcx, |panel, _| panel.todos_expanded));
        assert!(vcx.debug_bounds("selectable-text-pinned-todo-summary-1").is_none());
        assert!(vcx.debug_bounds("selectable-text-pinned-todo-task-0-0").is_some());
        assert!(vcx.debug_bounds("pinned-todo-phase-1").is_none());
        assert!(vcx.debug_bounds("pinned-todo-phase-2").is_some());
        assert!(vcx.debug_bounds("pinned-todo-phase-3").is_some());
        let expanded = vcx.debug_bounds("pinned-todo-card").unwrap();
        assert!(expanded.size.height > compact.size.height);
        let expanded_progress = vcx.debug_bounds("pinned-todo-progress").unwrap();
        vcx.simulate_click(expanded_progress.center(), gpui::Modifiers::default());
        vcx.run_until_parked();
        assert!(!panel.read_with(vcx, |panel, _| panel.todos_expanded));
    }

    fn card(status: &str) -> TodoCardItem {
        serde_json::from_value(serde_json::json!({"content": "task", "status": status})).unwrap()
    }

    #[test]
    fn active_filter_excludes_completed_and_cancelled() {
        for status in ["completed", "complete", "done", "finished", "cancelled", "canceled"] {
            assert!(!is_active_todo(&card(status)), "{status} must be inactive");
        }
        for status in ["pending", "in_progress", "in progress"] {
            assert!(is_active_todo(&card(status)), "{status} must stay active");
        }
        assert!(!has_active_todos(&[]));
        assert!(!has_active_todos(&[card("completed"), card("cancelled")]));
        assert!(has_active_todos(&[card("completed"), card("pending")]));
    }

    #[test]
    fn pinned_progress_uses_full_plan_denominator() {
        let todos = [
            card("completed"),
            card("completed"),
            card("done"),
            card("in_progress"),
            card("pending"),
            card("canceled"),
        ];
        assert_eq!(pinned_progress(&todos), (3, 5));
        assert_eq!(todos.iter().filter(|item| is_active_todo(item)).count(), 2);
        let finished = [card("completed"), card("cancelled")];
        assert_eq!(pinned_progress(&finished), (1, 1));
        assert!(!has_active_todos(&finished));
        assert_eq!(pinned_progress(&[]), (0, 0));
    }
}
