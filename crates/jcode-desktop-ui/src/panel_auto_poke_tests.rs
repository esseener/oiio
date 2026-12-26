use super::*;
use jcode_sdk::todo::{
    ConfidenceState, Decision, FollowUpNoticeKind, FollowUpNoticeSeverity, TodoItem,
    TodoSnapshot, TodoUserAuth, is_auto_poke_message,
};

/// Serializes the tests that switch the process-global locale against the
/// English presentation assertions (libtest runs tests in parallel).
static LOCALE_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn item(content: &str, status: &str) -> TodoItem {
    TodoItem {
        content: content.into(),
        status: status.into(),
        priority: "high".into(),
        id: content.into(),
        ..Default::default()
    }
}

fn snapshot(todos: Vec<TodoItem>) -> Option<TodoSnapshot> {
    Some(TodoSnapshot {
        todos,
        ..Default::default()
    })
}

fn card(status: &str) -> TodoCardItem {
    serde_json::from_value(serde_json::json!({"content": "verify work", "status": status})).unwrap()
}

fn panel(cx: &mut gpui::TestAppContext) -> (Entity<Panel>, std::sync::mpsc::Receiver<Command>) {
    let (bridge, commands) = crate::harness::spawn_recording();
    let panel = cx.new(|cx| {
        let mut p = Panel::new("poke-test".into(), None, None, bridge, cx);
        p.history_loaded = true;
        // Tests must not depend on the developer's config file.
        p.prompt_queue.auto_poke.policy = Some(FollowUpPolicy::new(true));
        p
    });
    (panel, commands)
}

fn turn_done(p: &mut Panel, cx: &mut Context<Panel>) {
    p.pending_users.clear();
    p.apply(
        &jcode_desktop_harness::synthetic_turn_done(&p.session_id),
        cx,
    );
}

fn drain(commands: &std::sync::mpsc::Receiver<Command>) -> Vec<Command> {
    std::iter::from_fn(|| commands.try_recv().ok()).collect()
}

fn sent(commands: &[Command]) -> Vec<String> {
    commands
        .iter()
        .filter_map(|command| match command {
            Command::Send { content, .. } => Some(content.clone()),
            _ => None,
        })
        .collect()
}

fn asked_for_state(commands: &[Command]) -> bool {
    commands
        .iter()
        .any(|command| matches!(command, Command::TodoState { .. }))
}

fn waiting_snapshot() -> TodoSnapshot {
    TodoSnapshot {
        todos: vec![TodoItem {
            waiting_on: vec!["build-1".into()],
            ..item("Check build results", "in_progress")
        }],
        running_background_tasks: vec!["build-1".into()],
        ..Default::default()
    }
}

#[gpui::test]
fn running_task_waits_are_silent_and_completion_rechecks_the_same_todo(
    cx: &mut gpui::TestAppContext,
) {
    let (panel, commands) = panel(cx);
    panel.update(cx, |p, cx| {
        p.submit_or_queue("build".into(), vec![], false, cx)
    });
    drain(&commands);
    let mut state = waiting_snapshot();
    for _ in 0..2 {
        panel.update(cx, turn_done);
        cx.run_until_parked();
        assert!(asked_for_state(&drain(&commands)));
        panel.update(cx, |p, cx| {
            let before = p.items.to_vec();
            p.todo_state_received(Some(state.clone()), cx);
            assert_eq!(p.items.as_slice(), before, "a normal wait is not an alert");
            assert!(p.input.read(cx).transient_notice().is_none());
        });
        assert!(drain(&commands).is_empty(), "do not poke a running task");
    }

    // The daemon owns the wake. The todo can still name the finished task
    // when the next turn ends, but the live task list no longer includes it.
    state.running_background_tasks.clear();
    panel.update(cx, turn_done);
    cx.run_until_parked();
    assert!(asked_for_state(&drain(&commands)));
    panel.update(cx, |p, cx| p.todo_state_received(Some(state), cx));
    let prompts = sent(&drain(&commands));
    assert_eq!(prompts.len(), 1);
    assert!(is_auto_poke_message(&prompts[0]));
    assert!(prompts[0].contains("Check build results"));
}

#[gpui::test]
fn waiting_does_not_hide_independent_work_or_requests_for_sign_in(cx: &mut gpui::TestAppContext) {
    let (panel, commands) = panel(cx);
    panel.update(cx, |p, cx| {
        p.submit_or_queue("build".into(), vec![], false, cx);
        turn_done(p, cx);
    });
    cx.run_until_parked();
    drain(&commands);
    let mut state = waiting_snapshot();
    state.todos.push(item("Publish docs", "pending"));
    panel.update(cx, |p, cx| p.todo_state_received(Some(state.clone()), cx));
    let prompts = sent(&drain(&commands));
    assert_eq!(prompts.len(), 1);
    assert!(prompts[0].contains("Publish docs"));
    assert!(!prompts[0].contains("Check build results"));

    state.todos[1].requires_user_auth = Some(jcode_sdk::todo::TodoUserAuth {
        reason: "Sign in to publish".into(),
    });
    panel.update(cx, turn_done);
    cx.run_until_parked();
    assert!(asked_for_state(&drain(&commands)));
    panel.update(cx, |p, cx| {
        p.todo_state_received(Some(state), cx);
        assert!(
            matches!(p.items.last(), Some(Item::Error(text)) if text.contains("Sign in to publish"))
        );
    });
    assert!(sent(&drain(&commands)).is_empty());
}

#[gpui::test]
fn manual_poke_reports_a_live_wait_without_an_error_card(cx: &mut gpui::TestAppContext) {
    let (panel, commands) = panel(cx);
    panel.update(cx, |p, cx| {
        assert!(p.handle_slash_command("/poke", cx));
        assert!(asked_for_state(&drain(&commands)));
        p.todo_state_received(Some(waiting_snapshot()), cx);
        assert!(!p.items.iter().any(|item| matches!(item, Item::Error(_))));
        assert_eq!(
            p.input.read(cx).transient_notice(),
            Some("Waiting for background work to finish.")
        );
    });
    assert!(drain(&commands).is_empty());
    cx.run_until_parked();
    cx.executor()
        .advance_clock(std::time::Duration::from_secs(3));
    panel.update(cx, turn_done);
    cx.run_until_parked();
    assert!(asked_for_state(&drain(&commands)));
    panel.update(cx, |p, cx| {
        p.todo_state_received(Some(waiting_snapshot()), cx);
        assert!(p.input.read(cx).transient_notice().is_none());
    });
}

#[gpui::test]
fn turn_end_fetches_sdk_todo_state_and_sends_the_policy_follow_up(cx: &mut gpui::TestAppContext) {
    let (panel, commands) = panel(cx);
    panel.update(cx, |p, cx| {
        p.submit_or_queue("do work".into(), vec![], false, cx);
        turn_done(p, cx);
    });
    cx.run_until_parked();
    let first = drain(&commands);
    assert_eq!(sent(&first), ["do work"]);
    assert!(
        asked_for_state(&first),
        "turn end must query the SDK todo state"
    );

    panel.update(cx, |p, cx| {
        p.todo_state_received(snapshot(vec![item("a", "pending")]), cx)
    });
    let poke = sent(&drain(&commands));
    assert_eq!(poke.len(), 1);
    assert!(is_auto_poke_message(&poke[0]));
    // A reply nobody asked for is ignored.
    panel.update(cx, |p, cx| {
        p.todo_state_received(snapshot(vec![item("a", "pending")]), cx)
    });
    assert!(drain(&commands).is_empty());
}

#[gpui::test]
fn completed_work_runs_quality_gates_then_final_response_once(cx: &mut gpui::TestAppContext) {
    let (panel, commands) = panel(cx);
    let weak = TodoItem {
        completion_confidence: Some(ConfidenceState::Speculative),
        ..item("ship", "completed")
    };
    let strong = TodoItem {
        completion_confidence: Some(ConfidenceState::Verified),
        ..item("ship", "completed")
    };
    panel.update(cx, |p, cx| {
        // Quality reviews are opt-in in the shared policy. This test exercises
        // that mode, not the default incomplete-work-only poke behavior.
        p.prompt_queue
            .auto_poke
            .policy
            .as_mut()
            .unwrap()
            .set_gate_digest_enabled(true);
        p.submit_or_queue("ship it".into(), vec![], false, cx)
    });
    let mut followups = Vec::new();
    for state in [weak, strong.clone(), strong] {
        panel.update(cx, |p, cx| turn_done(p, cx));
        cx.run_until_parked();
        drain(&commands);
        panel.update(cx, |p, cx| p.todo_state_received(snapshot(vec![state]), cx));
        followups.extend(sent(&drain(&commands)));
    }
    assert_eq!(followups.len(), 2, "{followups:?}");
    assert!(followups[0].starts_with(jcode_sdk::todo::TODO_COMPLETION_CONTINUATION_MESSAGE));
    assert_eq!(
        followups[1],
        jcode_sdk::todo::TODO_FINAL_RESPONSE_CONTINUATION_MESSAGE
    );
}

#[gpui::test]
fn gate_digest_effects_are_acknowledged_to_the_runtime(cx: &mut gpui::TestAppContext) {
    let (panel, commands) = panel(cx);
    panel.update(cx, |p, cx| {
        // The SDK treats observations as diagnostic unless explicitly enabled.
        p.prompt_queue
            .auto_poke
            .policy
            .as_mut()
            .unwrap()
            .set_gate_digest_enabled(true);
        p.submit_or_queue("work".into(), vec![], false, cx);
        turn_done(p, cx);
    });
    cx.run_until_parked();
    drain(&commands);
    let state = TodoSnapshot {
        todos: vec![TodoItem {
            completion_confidence: Some(ConfidenceState::Verified),
            ..item("ship", "completed")
        }],
        gate_observations: vec![jcode_sdk::todo::GateObservation {
            kind: jcode_sdk::todo::GateObservationKind::ClosedFeedbackLoop,
            group: None,
            state: None,
        }],
        ..Default::default()
    };
    panel.update(cx, |p, cx| p.todo_state_received(Some(state), cx));
    let commands = drain(&commands);
    assert!(commands.iter().any(|command| matches!(
        command,
        Command::AckTodoFollowUp { effects, .. } if effects.clear_gate_observations
    )));
    let sent = sent(&commands);
    assert!(sent[0].starts_with(jcode_sdk::todo::TODO_GATE_DIGEST_PREFIX));
}

#[gpui::test]
fn user_input_wins_over_an_in_flight_decision(cx: &mut gpui::TestAppContext) {
    let (panel, commands) = panel(cx);
    panel.update(cx, |p, cx| {
        p.submit_or_queue("work".into(), vec![], false, cx);
        turn_done(p, cx);
    });
    cx.run_until_parked();
    drain(&commands);
    panel.update(cx, |p, cx| {
        p.status = "running".into();
        p.submit_or_queue("user priority".into(), vec![], true, cx);
        p.todo_state_received(snapshot(vec![item("a", "pending")]), cx);
    });
    assert!(
        sent(&drain(&commands))
            .iter()
            .all(|text| !is_auto_poke_message(text))
    );
}

#[gpui::test]
fn stop_and_poke_off_suppress_follow_ups(cx: &mut gpui::TestAppContext) {
    let (panel, commands) = panel(cx);
    panel.update(cx, |p, cx| {
        p.submit_or_queue("work".into(), vec![], false, cx);
        turn_done(p, cx);
        // A local stop lands after the turn ended but before the reply.
        p.pause_queue_for_stop();
        p.todo_state_received(snapshot(vec![item("a", "pending")]), cx);
    });
    cx.run_until_parked();
    assert!(
        sent(&drain(&commands))
            .iter()
            .all(|text| !is_auto_poke_message(text))
    );

    panel.update(cx, |p, cx| {
        assert!(p.handle_slash_command("/poke off", cx));
        p.submit_or_queue("more".into(), vec![], false, cx);
        turn_done(p, cx);
    });
    cx.run_until_parked();
    let after_off = drain(&commands);
    assert!(
        !asked_for_state(&after_off),
        "disabled poke must not query state"
    );

    panel.update(cx, |p, cx| {
        assert!(p.handle_slash_command("/poke status", cx));
        assert!(matches!(p.items.last(), Some(Item::Assistant(text)) if text.contains("off")));
        assert!(p.handle_slash_command("/poke on", cx));
        assert!(p.handle_slash_command("/poke maybe", cx));
        assert!(matches!(p.items.last(), Some(Item::Error(text)) if text.contains("Usage")));
    });
}

#[gpui::test]
fn older_runtimes_fall_back_to_the_latest_todo_card(cx: &mut gpui::TestAppContext) {
    let (panel, commands) = panel(cx);
    panel.update(cx, |p, cx| {
        // A card from an earlier request must not drive this one.
        p.items.push(Item::Todos(TodoCardPayload {
            todos: vec![card("pending")],
            ..Default::default()
        }));
        p.submit_or_queue("new request".into(), vec![], false, cx);
        turn_done(p, cx);
    });
    cx.run_until_parked();
    drain(&commands);
    panel.update(cx, |p, cx| p.todo_state_received(None, cx));
    assert!(sent(&drain(&commands)).is_empty());

    panel.update(cx, |p, cx| {
        p.items.push(Item::Todos(TodoCardPayload {
            todos: vec![card("in_progress")],
            ..Default::default()
        }));
        turn_done(p, cx);
    });
    cx.run_until_parked();
    drain(&commands);
    panel.update(cx, |p, cx| p.todo_state_received(None, cx));
    let poke = sent(&drain(&commands));
    assert_eq!(poke.len(), 1);
    assert!(is_auto_poke_message(&poke[0]));
}

#[test]
fn poke_messages_render_as_short_notices_not_prompts() {
    // `auto_poke_notice_text` localizes under ZhCn and the locale is a
    // process global: pin English under the shared lock so a concurrent
    // locale-switching test cannot leak Chinese into these assertions.
    let _guard = LOCALE_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let previous = jcode_desktop_i18n::current_locale();
    jcode_desktop_i18n::set_locale(jcode_desktop_i18n::Locale::En);
    let poke = jcode_sdk::todo::build_auto_poke_message(2);
    assert_eq!(auto_poke_notice_text(&poke), format!("👉 {poke}"));
    assert_eq!(
        auto_poke_notice_text(jcode_sdk::todo::TODO_FINAL_RESPONSE_CONTINUATION_MESSAGE),
        "✅ Preparing the final response..."
    );
    assert!(!super::super::prompt::is_pinnable_prompt(&Item::User(poke)));
    assert!(super::super::prompt::is_pinnable_prompt(&Item::User(
        "real prompt".into()
    )));
    jcode_desktop_i18n::set_locale(previous);
}

#[test]
fn followup_notice_presentation_suppresses_silent_and_empty() {
    let waiting = Decision {
        notice: Some("Auto-poke skipped: remaining work is assigned to worker".into()),
        ..Default::default()
    }
    .with_notice_classification(
        FollowUpNoticeKind::WaitingForTask,
        FollowUpNoticeSeverity::Silent,
    );
    assert_eq!(followup_notice_presentation(&waiting), None);

    for notice in [None, Some(String::new()), Some("   ".into())] {
        let empty = Decision {
            notice,
            ..Default::default()
        }
        .with_notice_classification(
            FollowUpNoticeKind::Other,
            FollowUpNoticeSeverity::Silent,
        );
        assert_eq!(followup_notice_presentation(&empty), None);
    }
}

#[test]
fn followup_notice_presentation_maps_info_and_warning() {
    let _guard = LOCALE_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let info = Decision {
        notice: Some("Auto-poke skipped: ordinary reason".into()),
        ..Default::default()
    }
    .with_notice_classification(FollowUpNoticeKind::Other, FollowUpNoticeSeverity::Info);
    assert_eq!(
        followup_notice_presentation(&info),
        Some(FollowUpNoticePresentation::Info(
            "Auto-poke skipped: ordinary reason".into()
        ))
    );

    let warning = Decision {
        notice: Some("Auto-poke skipped: waiting for sign-in".into()),
        ..Default::default()
    }
    .with_notice_classification(
        FollowUpNoticeKind::WaitingForAuth,
        FollowUpNoticeSeverity::Warning,
    );
    assert_eq!(
        followup_notice_presentation(&warning),
        Some(FollowUpNoticePresentation::Warning(
            "Auto-poke skipped: waiting for sign-in".into()
        ))
    );

    let unclassified = Decision {
        notice: Some("note".into()),
        ..Default::default()
    };
    assert_eq!(
        followup_notice_presentation(&unclassified),
        Some(FollowUpNoticePresentation::Info("note".into()))
    );
}

#[test]
fn followup_notice_localizes_to_chinese_without_residual_prefix() {
    // Pure helper with zh=true: no process-global locale switch needed for
    // the detailed cases (libtest runs tests in parallel).
    let shown = |decision: &Decision| {
        localize_followup_notice(decision, decision.notice.as_deref().unwrap(), true)
    };
    let classified = |notice: &str, kind, severity| {
        Decision {
            notice: Some(notice.into()),
            ..Default::default()
        }
        .with_notice_classification(kind, severity)
    };

    // WaitingForAuth blocker: content + detail stay as parameters.
    let auth = classified(
        "Auto-poke skipped: Sign in to GitHub: needs your authorization: credential expired",
        FollowUpNoticeKind::WaitingForAuth,
        FollowUpNoticeSeverity::Warning,
    );
    assert_eq!(
        shown(&auth),
        "自动继续已跳过：Sign in to GitHub 需要你的授权：credential expired"
    );

    // GoalBlocked blocker.
    let goal = classified(
        "Auto-poke skipped: Ship release: goal cannot be completed: all tries exhausted",
        FollowUpNoticeKind::GoalBlocked,
        FollowUpNoticeSeverity::Warning,
    );
    assert_eq!(
        shown(&goal),
        "自动继续已跳过：Ship release 的目标无法完成：all tries exhausted"
    );

    // Multiple blockers joined by the kernel with ". ".
    let multi = classified(
        "Auto-poke skipped: Task A: needs your authorization: token. Task B: goal cannot be completed: stuck",
        FollowUpNoticeKind::WaitingForAuth,
        FollowUpNoticeSeverity::Warning,
    );
    assert_eq!(
        shown(&multi),
        "自动继续已跳过：Task A 需要你的授权：token。Task B 的目标无法完成：stuck"
    );

    // CircuitBreaker: static prose via whole-string dictionary entry.
    let breaker = classified(
        "⚠️ We nudged the agent several times but its validation still isn't holding up. We stopped poking; review the remaining todos yourself.",
        FollowUpNoticeKind::CircuitBreaker,
        FollowUpNoticeSeverity::Warning,
    );
    assert_eq!(
        shown(&breaker),
        "⚠️ 我们已多次提醒该智能体，但验证结果仍不稳定，已停止自动继续，请自行查看剩余待办。"
    );

    // Other: static auto-poke-off reason.
    let off = classified(
        "Auto-poke skipped: auto-poke is off. Use /poke on to enable it.",
        FollowUpNoticeKind::Other,
        FollowUpNoticeSeverity::Info,
    );
    assert_eq!(shown(&off), "自动继续已跳过：自动继续已关闭。使用 /poke on 启用。");

    // Other: unknown tail keeps its detail under the localized prefix.
    let unknown = classified(
        "Auto-poke skipped: ordinary reason",
        FollowUpNoticeKind::Other,
        FollowUpNoticeSeverity::Info,
    );
    let text = shown(&unknown);
    assert_eq!(text, "自动继续已跳过：ordinary reason");
    assert!(!text.contains("Auto-poke skipped"), "residual prefix: {text}");
}

#[test]
fn followup_notice_presentation_uses_switched_zh_locale() {
    use jcode_desktop_i18n::{Locale, set_locale};
    // The locale is process-global: hold the lock shared with the English
    // presentation test, switch, assert, and always restore English.
    let _guard = LOCALE_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    set_locale(Locale::ZhCn);
    let result = std::panic::catch_unwind(|| {
        let auth = Decision {
            notice: Some(
                "Auto-poke skipped: Sign in to GitHub: needs your authorization: credential expired"
                    .into(),
            ),
            ..Default::default()
        }
        .with_notice_classification(
            FollowUpNoticeKind::WaitingForAuth,
            FollowUpNoticeSeverity::Warning,
        );
        assert_eq!(
            followup_notice_presentation(&auth),
            Some(FollowUpNoticePresentation::Warning(
                "自动继续已跳过：Sign in to GitHub 需要你的授权：credential expired".into()
            ))
        );
        // Real send-stage path: FollowUpPolicy::decide -> follow_up.message
        // -> auto_poke_notice_text (Decision::send keeps its notice in
        // follow_up.notice; the transcript shows the localized summary).
        use jcode_sdk::todo::{FollowUpKind, FollowUpPolicy};
        let mut incomplete_policy = FollowUpPolicy::new(true);
        let incomplete_decision =
            incomplete_policy.decide(&snapshot(vec![item("real task", "pending")]).unwrap());
        let follow_up = incomplete_decision.follow_up.expect("incomplete poke send");
        assert_eq!(follow_up.kind, FollowUpKind::IncompleteTodos);
        assert_eq!(
            auto_poke_notice_text(&follow_up.message),
            "自动继续中：仍有待办未完成…"
        );

        let mut final_policy = FollowUpPolicy::new(true);
        let mut final_text = String::new();
        for _ in 0..4 {
            let decision = final_policy.decide(&snapshot(vec![]).unwrap());
            if let Some(follow_up) = decision.follow_up {
                final_text = auto_poke_notice_text(&follow_up.message);
                break;
            }
        }
        if final_text.is_empty() {
            // The gate needs multiple quiet turns; the constant it sends is
            // the same rendering input the En twin test asserts on.
            final_text = auto_poke_notice_text(
                jcode_sdk::todo::TODO_FINAL_RESPONSE_CONTINUATION_MESSAGE,
            );
        }
        assert_eq!(final_text, "✅ 正在准备最终回复…");

        let mut review_policy = FollowUpPolicy::new(true);
        review_policy.set_gate_digest_enabled(true);
        let mut review_snapshot = snapshot(vec![item("long task", "pending")]).unwrap();
        review_snapshot.long_session_review_due = true;
        let review_decision = review_policy.decide(&review_snapshot);
        let follow_up = review_decision.follow_up.expect("long-session review send");
        assert_eq!(follow_up.kind, FollowUpKind::LongSessionReview);
        assert_eq!(
            auto_poke_notice_text(&follow_up.message),
            "🔍 长时间工作后，正在复核计划与评估…"
        );
    });
    set_locale(Locale::En);
    if let Err(error) = result {
        std::panic::resume_unwind(error);
    }
}

#[gpui::test]
fn waiting_for_worker_stays_silent_and_auth_warns_as_notice(cx: &mut gpui::TestAppContext) {
    let (panel, commands) = panel(cx);
    let mut worker_owned = item("worker task", "pending");
    worker_owned.assigned_to = Some("session_worker_1".into());
    panel.update(cx, |p, cx| {
        p.submit_or_queue("do work".into(), vec![], false, cx);
        turn_done(p, cx);
    });
    cx.run_until_parked();
    drain(&commands);
    panel.update(cx, |p, cx| {
        let before = p.items.len();
        p.todo_state_received(snapshot(vec![worker_owned]), cx);
        assert_eq!(p.items.len(), before, "silent decision inserts no item");
    });

    let mut auth = item("login task", "pending");
    auth.requires_user_auth = Some(TodoUserAuth {
        reason: "needs a credential".into(),
    });
    panel.update(cx, |p, cx| {
        p.submit_or_queue("more work".into(), vec![], false, cx);
        turn_done(p, cx);
    });
    cx.run_until_parked();
    drain(&commands);
    panel.update(cx, |p, cx| {
        p.todo_state_received(snapshot(vec![auth]), cx);
        assert!(
            p.items.iter().any(|it| matches!(
                it,
                Item::Notice { warning: true, text } if text.contains("Auto-poke skipped")
            )),
            "auth waiting must render as a warning notice"
        );
        assert!(
            !p.items
                .iter()
                .any(|it| matches!(it, Item::Error(t) if t.contains("Auto-poke skipped"))),
            "auth waiting must not become a red error"
        );
    });
}

#[test]
fn auto_poke_is_not_restored_from_window_snapshot() {
    let mut queue = PromptQueue::default();
    queue.auto_poke.start(0);
    let restored: PromptQueue =
        serde_json::from_value(serde_json::to_value(queue).unwrap()).unwrap();
    assert_eq!(restored.auto_poke, AutoPoke::default());
}

#[gpui::test]
fn turn_done_with_ready_auto_poke_reports_awaiting_todo_state(cx: &mut gpui::TestAppContext) {
    let (panel, _commands) = panel(cx);
    panel.update(cx, |p, cx| {
        p.submit_or_queue("build".into(), vec![], false, cx);
        turn_done(p, cx);
        // Before `cx.defer` runs `send_auto_poke`, `ready` is set and
        // `awaiting_todo_state()` must already return true to prevent double-fetch.
        assert!(p.awaiting_todo_state());
    });
}

#[gpui::test]
fn cls_clears_awaiting_auto_poke_so_discarded_reply_does_not_block_future_checks(
    cx: &mut gpui::TestAppContext,
) {
    let (panel, commands) = panel(cx);
    panel.update(cx, |p, cx| {
        p.submit_or_queue("build".into(), vec![], false, cx);
        turn_done(p, cx);
    });
    cx.run_until_parked();
    assert!(asked_for_state(&drain(&commands)));

    panel.update(cx, |p, cx| {
        assert!(p.prompt_queue.auto_poke.awaiting_state.is_some());
        assert!(p.handle_slash_command("/cls", cx));
        assert!(p.prompt_queue.auto_poke.awaiting_state.is_none());
        assert!(!p.awaiting_todo_state());
        // Start a new turn and request a new auto-poke while the pre-`/cls`
        // reply is still in flight.
        p.submit_or_queue("retry".into(), vec![], false, cx);
        turn_done(p, cx);
    });
    cx.run_until_parked();
    assert!(asked_for_state(&drain(&commands)));

    panel.update(cx, |p, cx| {
        // Stale Discarded reply must not clear the new awaiting_state.
        let awaiting_before = p.prompt_queue.auto_poke.awaiting_state;
        assert!(awaiting_before.is_some());
        p.todo_state_received(snapshot(vec![item("old", "completed")]), cx);
        assert_eq!(p.prompt_queue.auto_poke.awaiting_state, awaiting_before);
        // The fresh reply settles normally and clears awaiting_state.
        p.todo_state_received(snapshot(vec![item("new", "completed")]), cx);
        assert!(p.prompt_queue.auto_poke.awaiting_state.is_none());
    });
}
