//! Native recovery actions. Route changes never pass through the composer.
use super::*;
use gpui::AnyElement;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RecoveryKind {
    Auth,
    AccessCheck,
    Model,
    Quota,
    Failover,
    Other,
}

fn classification_text(message: &str) -> String {
    if !message.contains('\n') {
        return message.to_ascii_lowercase();
    }
    // Exclude request metadata and troubleshooting hints (such as `model: ...`
    // or `Local endpoint hint: ... selected model is loaded`) so unrelated 400
    // or 503 responses are not misclassified as unavailable-model errors.
    message
        .lines()
        .filter_map(|line| {
            let lower = line.trim().to_ascii_lowercase();
            if lower.starts_with("endpoint:")
                || lower.starts_with("model:")
                || lower.starts_with("auth:")
                || lower.starts_with("local endpoint hint:")
                || lower.starts_with("ollama hint:")
                || lower.starts_with("lm studio hint:")
                || lower.starts_with("hint:")
            {
                None
            } else {
                Some(lower)
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn recovery_kind(message: &str) -> RecoveryKind {
    if jcode_base::provider::parse_failover_prompt_message(message).is_some() {
        return RecoveryKind::Failover;
    }
    let message = classification_text(message);
    if message.contains("no tokens/providers left") {
        return RecoveryKind::Quota;
    }
    if jcode_sdk::turn_retry::model_access_check_failed_lowercase(&message)
        && jcode_sdk::classify_failure(&message, None) == jcode_sdk::FailureKind::Transient
    {
        return RecoveryKind::AccessCheck;
    }
    if [
        "token refresh failed",
        "refresh token was previously rejected",
        "jcode login",
        "refresh_token_invalidated",
        "re-authenticate",
        "invalid_grant",
        "invalid x-api-key",
        "incorrect api key",
        "api key not valid",
        "no refresh token",
        "credentials have been revoked",
        "run /login",
        "unauthorized",
        "authentication",
        "not authenticated",
        "invalid api key",
        "invalid_api_key",
        "api key missing",
        "missing api key",
        "invalid credentials",
        "missing credentials",
        "token expired",
        "expired token",
        "login required",
        "log in",
        "sign in",
        "403 forbidden",
        "http 403",
        "status: 403",
        "status 403",
        "not logged in",
        "http 401",
        "status: 401",
        "status 401",
        "returned 401",
    ]
    .iter()
    .any(|term| message.contains(term))
    {
        RecoveryKind::Auth
    } else if [
        "quota",
        "rate limit",
        "rate_limit",
        "rate-limit",
        "http 429",
        "status: 429",
        "status 429",
        "returned 429",
        "too many requests",
        "insufficient credits",
        "insufficient balance",
        "billing",
        "usage limit",
    ]
    .iter()
    .any(|term| message.contains(term))
    {
        RecoveryKind::Quota
    } else if message.contains("model")
        && [
            "not currently usable",
            "choose another model",
            "not found",
            "not_found",
            "not_supported",
            "deprecated",
            "retired",
            "unavailable",
            "not available",
            "not supported",
            "unsupported",
            "invalid",
            "access",
            "permission",
            "unknown",
            "does not exist",
        ]
        .iter()
        .any(|term| message.contains(term))
    {
        RecoveryKind::Model
    } else {
        RecoveryKind::Other
    }
}

// Provider errors can embed arbitrary CLI commands, nested causes and setup
// instructions. Present a native summary rather than attempting a brittle
// command-by-command rewrite. Copy details retains the complete original.
pub(super) fn native_error_message(message: &str) -> String {
    let zh = jcode_desktop_i18n::is_zh();
    if let Some(offer) = jcode_base::provider::parse_failover_prompt_message(message) {
        if zh {
            return format!(
                "{} 当前不可用。切换到 {} 将重新发送约 {} 个输入 token（约 {} 个字符）。请点击“选择模型”查看并确认路由。尚未切换任何模型。",
                offer.from_label,
                offer.to_label,
                offer.estimated_input_tokens,
                offer.estimated_input_chars,
            );
        }
        return format!(
            "{} is unavailable. Switching to {} would resend about {} input tokens (~{} characters). Choose model to review and confirm a route. No model has been switched.",
            offer.from_label,
            offer.to_label,
            offer.estimated_input_tokens,
            offer.estimated_input_chars,
        );
    }
    match recovery_kind(message) {
        RecoveryKind::AccessCheck => {
            if zh {
                "服务商无法验证模型访问权限。你的模型未发生变化，请稍后重试。"
            } else {
                "The provider couldn't verify model access. Your model hasn't changed. Try again shortly."
            }
        }
        RecoveryKind::Auth => {
            if zh {
                "账户身份验证失败。请重新登录或选择其他模型。"
            } else {
                "Account authentication failed. Log in again or choose another model."
            }
        }
        RecoveryKind::Model => {
            if zh {
                "当前账户无法使用此模型。请选择其他模型。"
            } else {
                "This model is unavailable for the current account. Choose another model."
            }
        }
        RecoveryKind::Quota => {
            if zh {
                "已达到服务商的用量或速率限制。请选择其他模型，或登录其他账户。"
            } else {
                "The provider's usage or rate limit was reached. Choose another model or log in to a different account."
            }
        }
        RecoveryKind::Failover => unreachable!("parsed above"),
        RecoveryKind::Other => {
            let summary = crate::friendly_error::summarize(message);
            if zh {
                let localized = match summary.as_str() {
                    "Can't reach the Jcode runtime." => Some("无法连接到 Jcode 运行时。"),
                    "The Jcode runtime isn't running." => Some("Jcode 运行时未运行。"),
                    "Can't access the Jcode runtime. It may belong to another user." => {
                        Some("无法访问 Jcode 运行时，它可能属于其他用户。")
                    }
                    "Lost connection to the Jcode runtime." => {
                        Some("与 Jcode 运行时的连接已断开。")
                    }
                    "The request timed out." => Some("请求超时。"),
                    _ => None,
                };
                if let Some(localized) = localized {
                    return localized.to_string();
                }
            }
            return summary;
        }
    }
    .to_string()
}

/// A compact pill which copies the complete original text.
pub(super) fn copy_pill(id: &'static str, index: usize, text: String) -> gpui::Stateful<gpui::Div> {
    action_pill(id, index, crate::tr("Copy")).on_click(move |_, _, cx| {
        cx.write_to_clipboard(gpui::ClipboardItem::new_string(text.clone()));
        cx.stop_propagation();
    })
}

fn action_pill(id: &'static str, index: usize, label: &'static str) -> gpui::Stateful<gpui::Div> {
    div()
        .id((id, index))
        .debug_selector(move || id.into())
        .flex_none()
        .px_2p5()
        .py(px(2.))
        .rounded_full()
        .bg(Theme::global().ACCENT_DIM)
        .text_size(crate::ui_scale::px(11.))
        .text_color(Theme::global().TEXT)
        .cursor_pointer()
        .hover(|el| el.opacity(0.8))
        .child(label)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct ResumeSafetyAssessment {
    pub is_remote_ssh: bool,
    pub is_operator_role: bool,
    pub has_shell_or_mutation: bool,
}

impl ResumeSafetyAssessment {
    pub(super) fn needs_safe_verification(self) -> bool {
        self.is_remote_ssh || self.is_operator_role || self.has_shell_or_mutation
    }
}

fn text_has_operator_context(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.contains("role: operator")
        || lower.contains("role=operator")
        || lower.contains("access = \"ops\"")
        || lower.contains("access=\"ops\"")
        || lower.contains("[operator]")
        || text.contains("受控运维")
}

fn is_cmd_boundary(ch: char) -> bool {
    ch.is_whitespace() || matches!(ch, ';' | '|' | '&' | '(' | '`' | '"' | '\'' | '/')
}

fn contains_command_token(haystack: &str, token: &str) -> bool {
    let mut start = 0;
    while let Some(rel) = haystack[start..].find(token) {
        let idx = start + rel;
        let prev_ok = haystack[..idx]
            .chars()
            .next_back()
            .is_none_or(is_cmd_boundary);
        let end = idx + token.len();
        let next_ok = haystack[end..].chars().next().is_none_or(|ch| {
            ch.is_whitespace()
                || matches!(ch, '-' | '/' | ';' | '|' | '&' | ')' | '`' | '"' | '\'' | ':')
        });
        if prev_ok && next_ok {
            return true;
        }
        start = idx + token.len().max(1);
    }
    false
}

fn tool_input_has_non_idempotent_ops(input: &str) -> bool {
    let lower = input.to_ascii_lowercase();
    [
        "rm",
        "del",
        "remove-item",
        "delete",
        "drop",
        "alter",
        "truncate",
        "systemctl",
        "service",
        "restart",
        "reload",
        "stop",
        "start",
        "kill",
        "pkill",
        "deploy",
        "kubectl",
        "docker",
        "ssh",
        "scp",
        "rsync",
        "git push",
        "migrate",
        "apt",
        "yum",
        "pip install",
        "npm publish",
    ]
    .iter()
    .any(|kw| contains_command_token(&lower, kw))
        || [
            "重启",
            "停止",
            "启动",
            "删除",
            "部署",
            "回滚",
            "迁移",
            "重载",
            "杀掉",
            "卸载",
            "数据库变更",
            "写入",
        ]
        .iter()
        .any(|kw| input.contains(kw))
}

fn tool_is_shell_or_mutation(name: &str, input: &str) -> bool {
    let lower_name = name.trim().to_ascii_lowercase();
    let is_exec_or_write = [
        "bash",
        "shell",
        "cmd",
        "powershell",
        "pwsh",
        "exec",
        "terminal",
        "ssh",
        "write",
        "edit",
        "apply_patch",
        "delete",
        "deploy",
        "sql",
        "db",
    ]
    .iter()
    .any(|kw| lower_name.contains(kw));
    is_exec_or_write || tool_input_has_non_idempotent_ops(input)
}

pub(super) fn assess_resume_safety(
    session_id: &str,
    title: &str,
    items: &[Item],
    error_index: usize,
) -> ResumeSafetyAssessment {
    let is_remote_ssh = session_id.trim_start().starts_with("ssh://");
    let mut is_operator_role = session_id.to_ascii_lowercase().contains("operator")
        || text_has_operator_context(title);
    let mut has_shell_or_mutation = false;

    let prefix = &items[..error_index.min(items.len())];
    let turn_start = prefix
        .iter()
        .rposition(|item| matches!(item, Item::User(_)))
        .unwrap_or(0);
    for item in &prefix[turn_start..] {
        match item {
            Item::User(text) | Item::Assistant(text) | Item::Error(text) => {
                if text_has_operator_context(text) {
                    is_operator_role = true;
                }
                if tool_input_has_non_idempotent_ops(text) {
                    has_shell_or_mutation = true;
                }
            }
            Item::Tool { name, input, .. } => {
                if tool_is_shell_or_mutation(name, input) {
                    has_shell_or_mutation = true;
                }
                if text_has_operator_context(input) {
                    is_operator_role = true;
                }
            }
            Item::BackgroundTask { label, summary, .. } => {
                if tool_input_has_non_idempotent_ops(label)
                    || tool_input_has_non_idempotent_ops(summary)
                {
                    has_shell_or_mutation = true;
                }
            }
            _ => {}
        }
    }

    ResumeSafetyAssessment {
        is_remote_ssh,
        is_operator_role,
        has_shell_or_mutation,
    }
}

fn build_resume_prompt_localized(assessment: ResumeSafetyAssessment, zh: bool) -> String {
    if assessment.needs_safe_verification() {
        let mut reasons = Vec::new();
        if zh {
            if assessment.is_remote_ssh {
                reasons.push("远端 ssh:// 会话");
            }
            if assessment.is_operator_role {
                reasons.push("operator 受控运维角色");
            }
            if assessment.has_shell_or_mutation {
                reasons.push("涉及终端命令或非幂等变更");
            }
            let reason_text = reasons.join("、");
            format!(
                "【受控安全恢复（{reason_text}）】上一轮在执行过程中中断。请严格遵循以下安全恢复指令：\n\
                 1. 先以只读方式核查当前本地/远端真实状态以及上一步命令或变更是否已经生效；\n\
                 2. 严禁盲目重复执行已发出的写入、删除、服务启停、部署或数据库变更命令；\n\
                 3. 如确认确实需要补跑高危或非幂等动作，必须先通过 oiio-ask 请求用户明确确认后再执行。"
            )
        } else {
            if assessment.is_remote_ssh {
                reasons.push("remote ssh:// session");
            }
            if assessment.is_operator_role {
                reasons.push("operator controlled-ops role");
            }
            if assessment.has_shell_or_mutation {
                reasons.push("shell command or non-idempotent mutation");
            }
            let reason_text = reasons.join(", ");
            format!(
                "[Safe resume ({reason_text})] The previous turn was interrupted during execution. Follow these safety rules strictly:\n\
                 1. Verify the current local/remote state read-only first and check whether the previous command or change already took effect.\n\
                 2. Do not blindly replay any write, delete, service restart/stop, deployment, or database migration command.\n\
                 3. If a risky or non-idempotent action truly needs to be re-run, ask the user for explicit confirmation via oiio-ask first."
            )
        }
    } else {
        "Continue the task from where you left off. Do not repeat tool calls or edits that already completed.".to_string()
    }
}

pub(super) fn build_resume_prompt(assessment: ResumeSafetyAssessment) -> String {
    build_resume_prompt_localized(assessment, jcode_desktop_i18n::is_zh())
}

fn resume_button_label_localized(assessment: ResumeSafetyAssessment, zh: bool) -> &'static str {
    if assessment.needs_safe_verification() {
        if zh {
            "安全核验后继续"
        } else {
            "Verify then resume"
        }
    } else if zh {
        "继续"
    } else {
        "Resume"
    }
}

fn resume_button_label(assessment: ResumeSafetyAssessment) -> &'static str {
    if assessment.needs_safe_verification() {
        resume_button_label_localized(assessment, jcode_desktop_i18n::is_zh())
    } else {
        crate::tr("Resume")
    }
}

impl Panel {
    fn resume_safety_for(&self, index: usize) -> ResumeSafetyAssessment {
        assess_resume_safety(&self.session_id, &self.title, &self.items, index)
    }

    fn can_resume_error(&self, index: usize, message: &str) -> bool {
        let confirmed_failure = match self.items.get(index) {
            Some(Item::Error(current)) => current == message,
            Some(Item::Stopped(notice)) => {
                notice.shows_error() && !notice.provisional && notice.detail == message
            }
            _ => false,
        };
        let retryable = match jcode_sdk::classify_failure(message, None) {
            jcode_sdk::FailureKind::Transient => true,
            jcode_sdk::FailureKind::RateLimited { retry_after } => {
                retry_after.is_none_or(|wait| wait <= jcode_sdk::turn_retry::MAX_RATE_LIMIT_WAIT)
            }
            jcode_sdk::FailureKind::Permanent => false,
        };
        retryable
            && matches!(self.status.as_str(), "idle" | "connected")
            && !self.activity_active()
            && !self.is_pending_session()
            && self.pending_users.is_empty()
            // Queued user requests take priority over a synthetic continuation.
            && !self.has_queued_prompts()
            && confirmed_failure
            && self.items[index + 1..]
                .iter()
                .all(|item| matches!(item, Item::ResponseStats(_)))
    }

    fn resume_failed_turn(&mut self, index: usize, message: &str, cx: &mut Context<Self>) {
        // Recheck at click time: the runtime may have started retrying since
        // this pill was painted. Never replay the original user payload.
        if self.can_resume_error(index, message) {
            let assessment = self.resume_safety_for(index);
            let prompt = build_resume_prompt(assessment);
            self.submit_or_queue(prompt, Vec::new(), false, cx);
        }
    }

    pub(crate) fn toggle_model_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !cfg!(test) {
            if let Some(dismissed) = self.model_popover_click_dismissed.take()
                && dismissed.elapsed() < Duration::from_millis(350)
            {
                self.model_popover = None;
                self.focus_input(window, cx);
                cx.notify();
                return;
            }
            if self.model_popover.is_some() {
                self.close_model_popover(cx);
            } else {
                self.open_model_popover(cx);
            }
            self.focus_input(window, cx);
            cx.notify();
            return;
        }
        if self.recovery_picker_open {
            self.recovery_picker_open = false;
        } else if self.model_picker_open {
            self.close_model_picker(cx);
        } else {
            self.open_recovery_models(cx);
        }
        self.focus_input(window, cx);
        cx.notify();
    }

    pub(super) fn open_recovery_models(&mut self, cx: &mut Context<Self>) {
        self.login = None;
        if self.available_models.is_empty() {
            self.recovery_picker_open = true;
        } else {
            self.open_model_picker(cx);
        }
        self.focus_pending = true;
        cx.notify();
    }

    pub(super) fn render_recovery_model_picker(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = Theme::global();
        let refreshing = self.models_refreshing;
        let refresh_notice = self.active_models_refresh_notice().cloned();
        div()
            .debug_selector(|| "recovery-model-picker".into())
            .flex_none()
            .flex()
            .flex_col()
            .gap_2()
            .px_3()
            .py_2()
            .rounded(Theme::radius_card())
            .border_1()
            .border_color(theme.surface_float_border())
            .bg(theme.surface_float_bg())
            .text_size(crate::ui_scale::px(12.))
            .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                this.recovery_picker_open = false;
                cx.notify();
            }))
            .child(
                div()
                    .flex()
                    .justify_between()
                    .child(crate::tr("Choose a model"))
                    .child(
                        div()
                            .id("recovery-model-close")
                            .debug_selector(|| "recovery-model-close".into())
                            .cursor_pointer()
                            .child(crate::tr("Close"))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.recovery_picker_open = false;
                                cx.notify();
                            })),
                    ),
            )
            .when(self.available_models.is_empty(), |el| {
                el.child(
                    div()
                        .flex()
                        .gap_2()
                        .child(
                            div()
                                .id("recovery-connect-account")
                                .debug_selector(|| "recovery-connect-account".into())
                                .px_2p5()
                                .py_1()
                                .rounded_full()
                                .bg(theme.surface_pill_bg(false))
                                .border_1()
                                .border_color(theme.surface_pill_border(false))
                                .cursor_pointer()
                                .hover(|el| el.bg(Theme::global().ACCENT_DIM))
                                .child(crate::tr("Connect account"))
                                .on_click(cx.listener(|this, _, _, cx| this.open_login_picker(cx))),
                        )
                        .child(
                            {
                                let mut pill = div()
                                    .id("recovery-refresh-models")
                                    .debug_selector(|| "recovery-refresh-models".into())
                                    .px_2p5()
                                    .py_1()
                                    .rounded_full()
                                    .bg(theme.surface_pill_bg(refreshing))
                                    .border_1()
                                    .border_color(theme.surface_pill_border(refreshing))
                                    .cursor_pointer()
                                    .hover(|el| el.bg(Theme::global().ACCENT_DIM));
                                if refreshing {
                                    pill = pill
                                        .bg(theme.ACCENT_DIM)
                                        .text_color(theme.ACCENT);
                                }
                                pill.child(if refreshing {
                                    crate::tr("Refreshing…")
                                } else {
                                    crate::tr("Refresh choices")
                                })
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.request_models_refresh(cx);
                                }))
                            },
                        ),
                )
                .when(refresh_notice.is_some(), |el| {
                    let notice = refresh_notice.as_ref().expect("checked above");
                    el.child(
                        div()
                            .debug_selector(|| "recovery-refresh-notice".into())
                            .text_size(crate::ui_scale::px(11.))
                            .text_color(if notice.ok { theme.ACCENT } else { theme.ERROR })
                            .child(notice.text.clone()),
                    )
                })
            })
            .into_any_element()
    }

    pub(super) fn render_recovery_error(
        &self,
        index: usize,
        message: &str,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let kind = recovery_kind(message);
        let details = message.to_string();
        let can_resume = self.can_resume_error(index, message);
        let safety = self.resume_safety_for(index);
        let resume_label = resume_button_label(safety);
        div()
            .debug_selector(|| "recovery-error".into())
            .flex()
            .flex_col()
            .gap_2()
            .px_3()
            .py_2()
            .rounded(Theme::radius_card())
            .border_1()
            .border_color(Theme::global().ERROR.opacity(0.32))
            .bg(Theme::global().ERROR_BG)
            .text_size(crate::ui_scale::px(12.))
            .text_color(Theme::global().ERROR)
            .child(text_selection::plain(
                self.transcript_selection.clone(),
                format!("{index}-error"),
                native_error_message(message),
                window,
                cx,
            ))
            .when(can_resume && safety.needs_safe_verification(), |el| {
                el.child(
                    div()
                        .debug_selector(|| "recovery-safe-warning".into())
                        .text_size(crate::ui_scale::px(11.))
                        .text_color(Theme::global().TEXT_DIM)
                        .child(if jcode_desktop_i18n::is_zh() {
                            "检测到远端 SSH、受控运维或命令变更上下文，继续前将强制模型先做只读核查。"
                        } else {
                            "Remote SSH, operator role, or mutating command detected. Resume will require read-only state verification first."
                        }),
                )
            })
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap_1p5()
                    .child(copy_pill("recovery-copy", index, details))
                    .when(can_resume, |el| {
                        let message = message.to_owned();
                        el.child(action_pill("recovery-resume", index, resume_label).on_click(
                            cx.listener(move |this, _, _, cx| {
                                this.resume_failed_turn(index, &message, cx);
                                cx.stop_propagation();
                            }),
                        ))
                    })
                    .when(
                        !matches!(kind, RecoveryKind::Other | RecoveryKind::AccessCheck),
                        |el| {
                            el.child(
                                action_pill("recovery-choose-model", index, crate::tr("Choose model"))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.open_recovery_models(cx);
                                        cx.stop_propagation();
                                    })),
                            )
                        },
                    )
                    .when(
                        matches!(kind, RecoveryKind::Auth | RecoveryKind::Quota),
                        |el| {
                            el.child(action_pill("recovery-login", index, crate::tr("Log in")).on_click(
                                cx.listener(|this, _, _, cx| {
                                    this.open_login_picker(cx);
                                    cx.stop_propagation();
                                }),
                            ))
                        },
                    ),
            )
            .into_any_element()
    }
}

#[cfg(test)]
mod recovery_kind_tests {
    use super::*;

    #[test]
    fn aggregate_failover_exhaustion_maps_to_quota() {
        let message = "No tokens/providers left: no usable provider right now. Anthropic/OpenAI usage may be exhausted and GitHub Copilot is not authenticated or currently unavailable. Use `/usage` to check limits and `/login <provider>` to re-authenticate.";
        assert_eq!(recovery_kind(message), RecoveryKind::Quota);
        assert_ne!(recovery_kind(message), RecoveryKind::Auth);
    }

    #[test]
    fn genuine_auth_errors_still_map_to_auth() {
        for message in [
            "401 Unauthorized",
            "invalid api key",
            "token expired",
            "403 Forbidden: invalid credentials",
        ] {
            assert_eq!(recovery_kind(message), RecoveryKind::Auth, "{message}");
        }
    }

    #[test]
    fn safe_resume_detects_remote_ssh_operator_and_bash_mutations() {
        let plain_items = vec![
            Item::User("Summarize README".into()),
            Item::Error("timeout".into()),
        ];
        let plain = assess_resume_safety("session_local", "Notes", &plain_items, 1);
        assert!(!plain.needs_safe_verification());
        assert!(build_resume_prompt(plain).contains("Continue the task from where you left off"));

        let ssh = assess_resume_safety("ssh://prod-box/session_1", "Deploy", &plain_items, 1);
        assert!(ssh.is_remote_ssh);
        assert!(ssh.needs_safe_verification());
        let ssh_prompt = build_resume_prompt_localized(ssh, true);
        assert!(ssh_prompt.contains("只读方式核查"));
        assert!(ssh_prompt.contains("严禁盲目重复执行"));
        assert!(ssh_prompt.contains("oiio-ask"));
        assert!(!ssh_prompt.contains('—'));
        assert_eq!(resume_button_label_localized(ssh, true), "安全核验后继续");
        assert_eq!(resume_button_label_localized(ssh, false), "Verify then resume");

        let ssh_prompt_en = build_resume_prompt_localized(ssh, false);
        assert!(ssh_prompt_en.contains("Verify the current local/remote state read-only"));
        assert!(ssh_prompt_en.contains("Do not blindly replay"));
        assert!(ssh_prompt_en.contains("oiio-ask"));
        assert!(!ssh_prompt_en.contains('—'));

        let operator_items = vec![
            Item::User("[operator] 请检查并重启 nginx".into()),
            Item::Error("connection reset".into()),
        ];
        let op = assess_resume_safety("session_op", "受控运维排查", &operator_items, 1);
        assert!(op.is_operator_role);
        assert!(op.has_shell_or_mutation);
        assert!(op.needs_safe_verification());

        let tool_items = vec![
            Item::User("Fix service".into()),
            Item::Tool {
                call_id: "call_1".into(),
                name: "bash".into(),
                input: "systemctl restart app".into(),
                output: String::new(),
                done: false,
                error: None,
            },
            Item::Error("stream interrupted".into()),
        ];
        let tool = assess_resume_safety("session_local", "Ops", &tool_items, 2);
        assert!(tool.has_shell_or_mutation);
        assert!(tool.needs_safe_verification());
        assert!(build_resume_prompt_localized(tool, true).contains("服务启停"));
    }

    #[test]
    fn non_idempotent_ops_boundary_avoids_ordinary_english_false_positives() {
        for benign in [
            "Please confirm model platform settings",
            "Check restart_count and platform_id",
            "Explain the model deletion policy without running commands",
            "Update docs for start_time and stop_reason fields",
        ] {
            assert!(
                !tool_input_has_non_idempotent_ops(benign),
                "unexpected false positive for: {benign}"
            );
        }
        // Note: "deletion" has no standalone "delete" word, while real commands match.
        for risky in [
            "rm -rf /tmp/cache",
            "echo ok && rm -f a.txt",
            "del /s /q dist",
            "systemctl restart nginx",
            "docker rm old-app",
            "/usr/bin/rm /tmp/x",
            "ssh://prod-box/session_1",
            "重启 nginx 服务",
        ] {
            assert!(
                tool_input_has_non_idempotent_ops(risky),
                "expected match for: {risky}"
            );
        }
    }
}

#[cfg(test)]
#[path = "panel_recovery_tests.rs"]
mod tests;
