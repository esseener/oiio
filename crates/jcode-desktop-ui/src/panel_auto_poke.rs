//! Desktop-owned continuation of locally submitted work, not attached sessions.
//!
//! The decision itself is the SDK's [`FollowUpPolicy`], the same state machine
//! the TUI runs: incomplete-todo pokes, the long-session review, the deferred
//! quality-gate digest, ownership and completion-confidence gates, and the
//! final-response handoff. Desktop only supplies the turn boundary, fetches
//! the session's todo state through the harness, and renders the notices.
use super::*;
use jcode_sdk::todo::{
    Decision, FollowUpNoticeKind, FollowUpNoticeSeverity, FollowUpPolicy, TodoSnapshot,
};

#[derive(Clone, Copy, Debug, PartialEq)]
enum PokeCheck {
    Automatic,
    Manual,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct AutoPoke {
    /// Created lazily from `features.auto_poke` so a snapshot restore or a
    /// default-constructed queue never silently disables the feature.
    policy: Option<FollowUpPolicy>,
    /// Transcript index of the local request that owns this cycle. Todo cards
    /// before it belong to older requests and must not drive a continuation.
    start_index: Option<usize>,
    /// Only an explicit `/poke` needs feedback about routine waits. Carry its
    /// origin through the asynchronous request, not into subsequent turns.
    ready: Option<PokeCheck>,
    awaiting_state: Option<PokeCheck>,
}

pub(in crate::panel) enum PokeCommand {
    Trigger,
    On,
    Off,
    Status,
}

pub(in crate::panel) fn parse_poke_command(trimmed: &str) -> Option<Result<PokeCommand, String>> {
    match trimmed {
        "/poke" => Some(Ok(PokeCommand::Trigger)),
        "/poke on" => Some(Ok(PokeCommand::On)),
        "/poke off" => Some(Ok(PokeCommand::Off)),
        "/poke status" => Some(Ok(PokeCommand::Status)),
        _ if trimmed.starts_with("/poke ") => Some(Err("Usage: `/poke [on|off|status]`".into())),
        _ => None,
    }
}

impl AutoPoke {
    fn policy(&mut self) -> &mut FollowUpPolicy {
        self.policy.get_or_insert_with(|| {
            FollowUpPolicy::new(jcode_base::config::config().features.auto_poke)
        })
    }

    pub(super) fn start(&mut self, index: usize) {
        self.start_index = Some(index);
        self.ready = None;
        self.awaiting_state = None;
    }

    pub(super) fn observe(&mut self, event: &ApiEvent) {
        match event {
            ApiEvent::TurnDone { .. } => {
                self.ready = self.start_index.map(|_| PokeCheck::Automatic)
            }
            ApiEvent::Error { .. } | ApiEvent::TurnStopped { .. } => self.stop(),
            ApiEvent::SessionStatus { status, .. }
                if matches!(status.as_str(), "cancelled" | "canceled" | "disconnected") =>
            {
                self.stop();
            }
            _ => {}
        }
    }

    pub(super) fn clear_awaiting_state(&mut self) {
        self.awaiting_state = None;
    }

    /// A stop, failure, or cancel ends the cycle until the next local request.
    pub(super) fn stop(&mut self) {
        self.start_index = None;
        self.ready = None;
        self.awaiting_state = None;
        if let Some(policy) = &mut self.policy {
            policy.reset_cycle();
        }
    }
}

/// Snapshot from the latest todo card, for runtimes without `todo_state`.
/// Lacks deferred gate observations and the review clock, so only the poke,
/// ownership, confidence, and final-response gates can run.
fn snapshot_from_card(payload: TodoCardPayload) -> TodoSnapshot {
    TodoSnapshot {
        todos: payload
            .todos
            .into_iter()
            .map(|todo| jcode_sdk::todo::TodoItem {
                id: todo.content.clone(),
                content: todo.content,
                status: todo.status,
                priority: "medium".into(),
                group: todo.group,
                confidence: todo.confidence,
                completion_confidence: todo.completion_confidence,
                blocked_by: todo.blocked_by,
                ..Default::default()
            })
            .collect(),
        plan: jcode_sdk::todo::TodoPlan {
            user_intention: payload.plan.user_intention,
            understands_user_intent: payload.plan.understands_user_intent,
            ..Default::default()
        },
        goals: payload.goals,
        ..Default::default()
    }
}

/// User-facing one-liner for a synthetic continuation message. This is the
/// real send-stage rendering path (`Decision::send` puts its notice in
/// `follow_up.notice`, which the desktop does not render; the message
/// reaches the transcript as a user item and is summarized here), so the
/// kernel's English summary strings are localized through the dictionary.
pub(in crate::panel) fn auto_poke_notice_text(message: &str) -> String {
    match jcode_sdk::todo::auto_poke_display_summary(message) {
        Some(summary) => localize_auto_poke_summary(summary),
        // The incomplete-todo poke is already short and its count is useful.
        None => format!("👉 {}", message.trim()),
    }
}

/// Localize one `auto_poke_display_summary` output line.
fn localize_auto_poke_summary(summary: &str) -> String {
    if jcode_desktop_i18n::is_zh() {
        jcode_desktop_i18n::lookup_zh(summary)
            .unwrap_or(summary)
            .to_string()
    } else {
        summary.to_string()
    }
}

/// How a follow-up decision's notice should be surfaced in the transcript.
/// `Silent` decisions produce no item at all (the pinned todo / status line
/// already say the panel is waiting on a running task).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum FollowUpNoticePresentation {
    Info(String),
    Warning(String),
}

/// Classify `decision.notice` before anything reaches the transcript.
/// Empty/whitespace notices never produce an item, even when the typed
/// classification is the `(Other, Silent)` default pair.
pub(super) fn followup_notice_presentation(
    decision: &Decision,
) -> Option<FollowUpNoticePresentation> {
    let notice = decision.notice.as_deref()?.trim();
    if notice.is_empty() {
        return None;
    }
    let severity = decision
        .notice_classification()
        .map(|(_, severity)| severity)
        .unwrap_or(FollowUpNoticeSeverity::Info);
    let localize = |notice: &str| {
        localize_followup_notice(decision, notice, jcode_desktop_i18n::is_zh())
    };
    match severity {
        FollowUpNoticeSeverity::Silent => None,
        FollowUpNoticeSeverity::Info => Some(FollowUpNoticePresentation::Info(localize(notice))),
        FollowUpNoticeSeverity::Warning => {
            Some(FollowUpNoticePresentation::Warning(localize(notice)))
        }
    }
}

/// Substitute `{}` placeholders in a localized template, in order.
fn format_template(template: &str, args: &[&str]) -> String {
    let mut out = template.to_string();
    for arg in args {
        out = out.replacen("{}", arg, 1);
    }
    out
}

/// Localize a kernel follow-up notice for the transcript.
///
/// Kernel notices are dynamic English: `Auto-poke skipped: {content}: needs
/// your authorization: {detail}. ...`. A whole-string dictionary lookup can
/// never match those, so rebuild the sentence from its typed parts: the
/// notice kind selects the static/residual handling, known reason markers
/// become localized templates with the todo content and detail kept as
/// parameters, and the `Auto-poke skipped:` prefix always comes from the
/// localized template (never residual English). Unknown tails keep their
/// detail text under the localized prefix. English locale returns the
/// notice verbatim.
fn localize_followup_notice(decision: &Decision, notice: &str, zh: bool) -> String {
    if !zh {
        return notice.to_string();
    }
    let kind = decision.notice_classification().map(|(kind, _)| kind);
    if kind == Some(FollowUpNoticeKind::CircuitBreaker) {
        // Static prose notice with a whole-string dictionary entry.
        return jcode_desktop_i18n::lookup_zh(notice)
            .unwrap_or(notice)
            .to_string();
    }
    let Some(reason) = notice.strip_prefix("Auto-poke skipped:") else {
        return jcode_desktop_i18n::lookup_zh(notice)
            .unwrap_or(notice)
            .to_string();
    };
    let reason = reason.trim();
    // Fully static reasons (auto-poke off, unchanged delivery gap) have
    // whole-string dictionary entries.
    let body = match jcode_desktop_i18n::lookup_zh(reason) {
        Some(zh_reason) => zh_reason.to_string(),
        None => reason
            .split(". ")
            .map(|entry| localize_blocker_entry(entry.trim()))
            .collect::<Vec<_>>()
            .join("。"),
    };
    format_template(zh_template("Auto-poke skipped: {}"), &[&body])
}

/// Chinese template for a dictionary key, falling back to the key itself.
/// Uses `lookup_zh` directly so the `zh` branch does not depend on the
/// process-global locale (unit tests exercise it under the English test
/// locale).
fn zh_template(key: &'static str) -> &'static str {
    jcode_desktop_i18n::lookup_zh(key).unwrap_or(key)
}

/// Localize one `{content}: {known reason}` blocker entry; unknown entries
/// keep their original detail text.
fn localize_blocker_entry(entry: &str) -> String {
    const MARKERS: &[(&str, &str)] = &[
        (
            ": needs your authorization: ",
            "{}: needs your authorization: {}",
        ),
        (
            ": goal cannot be completed: ",
            "{}: goal cannot be completed: {}",
        ),
    ];
    for &(marker, template_key) in MARKERS {
        if let Some((content, detail)) = entry.split_once(marker) {
            let content = content.trim();
            let detail = detail.trim().trim_end_matches('.');
            if !content.is_empty() {
                return format_template(zh_template(template_key), &[content, detail]);
            }
        }
    }
    entry.trim_end_matches('.').to_string()
}

impl Panel {
    fn auto_poke_blocked(&self) -> bool {
        self.prompt_queue.paused
            || self.prompt_queue.waiting_for_connection
            || !self.prompt_queue.prompts.is_empty()
            || !self.pending_users.is_empty()
            || self.status != "idle"
            || self.activity_active()
            || !self.history_loaded
            || self.is_pending_session()
    }

    /// Turn boundary: ask the harness for the session's todo state.
    pub(super) fn send_auto_poke(&mut self, _cx: &mut Context<Self>) {
        let poke = &mut self.prompt_queue.auto_poke;
        let Some(check) = poke.ready.take() else {
            return;
        };
        if poke.start_index.is_none() || poke.awaiting_state.is_some() {
            return;
        }
        if self.auto_poke_blocked() || !self.prompt_queue.auto_poke.policy().is_enabled() {
            return;
        }
        self.prompt_queue.auto_poke.awaiting_state = Some(check);
        self.note_todo_state_requested();
        self.bridge.send(Command::TodoState {
            session_id: self.session_id.clone(),
        });
    }

    pub(crate) fn clear_awaiting_auto_poke(&mut self) {
        self.prompt_queue.auto_poke.clear_awaiting_state();
    }

    pub(crate) fn awaiting_todo_state(&self) -> bool {
        self.prompt_queue.auto_poke.awaiting_state.is_some()
            || self.prompt_queue.auto_poke.ready.is_some()
    }

    /// The harness answered a todo-state request. Always refresh the pinned
    /// card from an authoritative snapshot, then run auto-poke only when a
    /// turn-boundary check requested it.
    pub(crate) fn todo_state_received(
        &mut self,
        state: Option<TodoSnapshot>,
        cx: &mut Context<Self>,
    ) {
        let requested_seen_todo_end = match self.pending_todo_state_ends.pop_front() {
            Some(PendingTodoStateRequest::Discarded) => return,
            Some(PendingTodoStateRequest::Active(seen_todo_end)) => Some(seen_todo_end),
            None => None,
        };
        if let Some(snapshot) = state.as_ref() {
            self.apply_authoritative_todo_at(snapshot, requested_seen_todo_end, cx);
        }
        let poke = &mut self.prompt_queue.auto_poke;
        let Some(check) = poke.awaiting_state.take() else {
            return;
        };
        let Some(start) = poke.start_index else {
            return;
        };
        // The user typed, queued, or restarted work while the state was in
        // flight. Their input goes first.
        if self.auto_poke_blocked() {
            return;
        }
        let snapshot = state.unwrap_or_else(|| {
            snapshot_from_card(
                self.items
                    .get(start..)
                    .unwrap_or_default()
                    .iter()
                    .rev()
                    .find_map(|item| match item {
                        Item::Todos(payload) => Some(payload.clone()),
                        Item::Tool {
                            name,
                            output,
                            done: true,
                            error: None,
                            ..
                        } if is_todo_tool_name(name) => parse_todo_tool_output(output),
                        _ => None,
                    })
                    .unwrap_or_default(),
            )
        });
        let decision = self.prompt_queue.auto_poke.policy().decide(&snapshot);
        if !decision.effects.is_empty() {
            self.bridge.send(Command::AckTodoFollowUp {
                session_id: self.session_id.clone(),
                effects: decision.effects,
            });
        }
        let waiting_on_live_work =
            jcode_desktop_harness::todo_summary::only_waiting_on_live_work(&snapshot);
        let notice = if waiting_on_live_work && decision.notice.is_some() {
            if check == PokeCheck::Manual {
                self.input.update(cx, |input, cx| {
                    input.set_transient_notice(
                        jcode_desktop_i18n::tr("Waiting for background work to finish.").into(),
                        cx,
                    );
                });
            }
            None
        } else {
            followup_notice_presentation(&decision)
        };
        if let Some(follow_up) = decision.follow_up {
            // Keep the cycle state. This is not a new user request.
            self.send_prompt(follow_up.message, Vec::new(), cx);
        }
        match notice {
            Some(FollowUpNoticePresentation::Info(text)) => {
                self.items.push(Item::Notice {
                    text,
                    warning: false,
                });
            }
            Some(FollowUpNoticePresentation::Warning(text)) => {
                self.items.push(Item::Notice {
                    text,
                    warning: true,
                });
            }
            None => {}
        }
        cx.notify();
    }

    /// A synthetic continuation, shown as the short notice the TUI uses rather
    /// than the model-facing instructions. Selectable like other notices.
    pub(in crate::panel) fn render_auto_poke_notice(
        &self,
        index: usize,
        text: &str,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let theme = Theme::global();
        div()
            .debug_selector(|| "auto-poke-notice".into())
            .flex()
            .items_center()
            .px_3()
            .py_1()
            .rounded_full()
            .bg(theme.HEADER_BG)
            .text_size(crate::ui_scale::px(11.))
            .text_color(theme.TEXT_DIM)
            .child(text_selection::plain(
                self.transcript_selection.clone(),
                format!("{index}-auto-poke"),
                auto_poke_notice_text(text),
                window,
                cx,
            ))
            .into_any_element()
    }

    /// Compact capsule for a classified follow-up notice. Info is neutral;
    /// Warning is a soft amber pill. Neither is an error: no status dot, no
    /// accent bar, and no copy/recovery actions.
    pub(in crate::panel) fn render_followup_notice(
        &self,
        index: usize,
        text: &str,
        warning: bool,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let theme = Theme::global();
        div()
            .debug_selector(|| {
                if warning {
                    "followup-warning-notice".into()
                } else {
                    "followup-info-notice".into()
                }
            })
            .flex()
            .items_center()
            .px_3()
            .py_1()
            .rounded_full()
            .bg(if warning {
                gpui::hsla(0.09, 0.72, 0.52, 0.16)
            } else {
                gpui::Hsla::from(theme.HEADER_BG)
            })
            .text_size(crate::ui_scale::px(11.))
            .text_color(if warning { theme.TEXT } else { theme.TEXT_DIM })
            .child(text_selection::plain(
                self.transcript_selection.clone(),
                format!("{index}-followup-notice"),
                text.to_owned(),
                window,
                cx,
            ))
            .into_any_element()
    }

    pub(in crate::panel) fn handle_poke_command(
        &mut self,
        command: PokeCommand,
        cx: &mut Context<Self>,
    ) {
        let message = match command {
            PokeCommand::On | PokeCommand::Trigger => {
                self.prompt_queue.auto_poke.policy().enable();
                if matches!(command, PokeCommand::Trigger) && !self.auto_poke_blocked() {
                    self.prompt_queue.auto_poke.start(self.items.len());
                    self.prompt_queue.auto_poke.ready = Some(PokeCheck::Manual);
                    self.send_auto_poke(cx);
                    "Auto-poke on. Checking todos now.".to_string()
                } else {
                    "Auto-poke on. Unfinished todos and quality checks continue automatically after each response. `/poke off` to stop.".to_string()
                }
            }
            PokeCommand::Off => {
                self.prompt_queue.auto_poke.policy().disable();
                self.prompt_queue.auto_poke.stop();
                "Auto-poke off for this session. `/poke on` to resume.".to_string()
            }
            PokeCommand::Status => format!(
                "Auto-poke is {} for this session.",
                if self.prompt_queue.auto_poke.policy().is_enabled() {
                    "on"
                } else {
                    "off"
                }
            ),
        };
        self.items.push(Item::Assistant(message));
    }
}

#[cfg(test)]
#[path = "panel_auto_poke_tests.rs"]
mod tests;
