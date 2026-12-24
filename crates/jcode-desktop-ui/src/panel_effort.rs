//! Reasoning effort switching for a chat panel: `/effort`, the effort pill
//! menu, and the fast increase/decrease keys all funnel through here.
//!
//! A switch is shown immediately (the pill moves on the keypress) and then
//! settled by the runtime: a refusal restores the previous level, and the
//! identity broadcast that follows a success carries the level the provider
//! actually applied.
use super::*;
use crate::effort;

/// An effort request the runtime has not answered yet.
#[derive(Clone, Debug)]
pub(super) struct PendingEffort {
    /// What the pill showed before the first unanswered request.
    previous: Option<String>,
    /// Requests sent and not yet settled, oldest first.
    requested: VecDeque<String>,
}

impl Panel {
    /// Antigravity's ACP route delegates tools to an external agent, so the
    /// model's plain effort ladder does not mean Jcode orchestration runs.
    pub(crate) fn is_acp_managed_agent(&self) -> bool {
        if self
            .auth_method
            .as_deref()
            .is_some_and(|m| m.eq_ignore_ascii_case("acp"))
        {
            return true;
        }
        if self.auth_method.as_deref().is_some_and(|m| !m.is_empty()) {
            return false;
        }
        self.provider
            .as_deref()
            .is_some_and(|p| p.to_ascii_lowercase().contains("antigravity"))
            || self
                .model
                .as_deref()
                .is_some_and(|m| m.to_ascii_lowercase().starts_with("antigravity:"))
    }

    pub(crate) fn supports_swarm_orchestration(&self) -> bool {
        !self.is_acp_managed_agent() && self.effort_ladder().contains(&"swarm")
    }

    pub(crate) fn is_swarm_mode(&self) -> bool {
        !self.is_acp_managed_agent()
            && self.reasoning_effort.as_deref() == Some("swarm")
            && !self.is_side_document()
            && self.preview_state.is_none()
    }

    pub(crate) fn swarm_active_workers(&self) -> usize {
        self.swarm_active_workers
    }

    /// A `swarm` / `subagent` tool call is currently running in this
    /// session. The model invoking the tool is the moment orchestration
    /// actually starts, even before any worker panel reports busy.
    pub(crate) fn has_running_swarm_tool(&self) -> bool {
        !self.is_pending_session()
            && self.preview_state.is_none()
            && self.items.iter().rev().any(|item| {
                matches!(
                    item,
                    Item::Tool {
                        name,
                        done: false,
                        error: None,
                        ..
                    } if matches!(name.as_str(), "swarm" | "subagent")
                )
            })
    }

    /// The model is actually orchestrating right now: subagents are
    /// running, or a swarm tool call is in flight. Merely having Swarm
    /// effort selected (standby) does not count, so no banner, badge or
    /// glow is shown until real parallel work exists.
    pub(crate) fn is_swarm_orchestrating(&self) -> bool {
        !self.is_side_document()
            && self.preview_state.is_none()
            && (self.swarm_active_workers > 0 || self.has_running_swarm_tool())
    }

    /// Windows 任务栏动态进度专用忙碌判定：主会话自身活动，或子智能体
    /// 正在编排运行（活跃 worker / 运行中的 swarm 工具）。与 `is_busy()`
    /// 的原有语义（仅主会话本回合活动）刻意分离，避免主模型等待时
    /// 任务栏动画提前消失；全部结束时两者同为 false，动画立即清除。
    pub(crate) fn is_taskbar_busy(&self) -> bool {
        self.activity_active() || self.is_swarm_orchestrating()
    }

    pub(crate) fn set_swarm_runtime_status(
        &mut self,
        active_workers: usize,
        total_workers: usize,
        global_enabled: bool,
        max_concurrent: usize,
        root_effort: &str,
        cx: &mut Context<Self>,
    ) {
        if self.swarm_active_workers == active_workers
            && self.swarm_total_workers == total_workers
            && self.swarm_global_enabled == global_enabled
            && self.swarm_max_concurrent == max_concurrent
            && self.swarm_root_effort == root_effort
        {
            return;
        }
        let active_changed = self.swarm_active_workers != active_workers;
        self.swarm_active_workers = active_workers;
        self.swarm_total_workers = total_workers;
        self.swarm_global_enabled = global_enabled;
        self.swarm_max_concurrent = max_concurrent;
        self.swarm_root_effort = root_effort.to_string();
        if active_changed {
            // The top session tab mirrors the orchestrating state, and it
            // lives in the workspace view, not this panel.
            cx.refresh_windows();
        }
        cx.notify();
    }

    /// Levels the serving model accepts.
    pub(super) fn effort_ladder(&self) -> Vec<&'static str> {
        effort::ladder_for_route(
            self.provider.as_deref(),
            self.auth_method.as_deref(),
            self.model.as_deref(),
        )
    }

    /// Keep the composer's `/effort` menu on the serving model's ladder.
    /// Deferred: `/effort` runs inside the composer's own submit callback.
    pub(super) fn sync_effort_menu(&self, cx: &mut Context<Self>) {
        let ladder = self.effort_ladder();
        let current = self.reasoning_effort.clone();
        let input = self.input.clone();
        cx.defer(move |cx| {
            input.update(cx, |input, cx| input.set_effort_state(ladder, current, cx))
        });
    }

    /// Validate and send one effort change. Returns false, after reporting
    /// why in the transcript, when the level is not offered.
    pub(super) fn request_effort(&mut self, level: &str, cx: &mut Context<Self>) -> bool {
        if self.is_side_document() || self.preview_state.is_some() {
            return false;
        }
        let ladder = self.effort_ladder();
        if ladder.is_empty() {
            self.items.push(Item::Error(format!(
                "Reasoning effort is not available for {}.",
                self.model.as_deref().unwrap_or("this model")
            )));
            return false;
        }
        let Some(level) = ladder.iter().copied().find(|candidate| *candidate == level) else {
            self.items.push(Item::Error(format!(
                "Usage: `/effort <{}>`",
                ladder.join("|")
            )));
            return false;
        };
        let pending = self.pending_effort.get_or_insert_with(|| PendingEffort {
            previous: self.reasoning_effort.clone(),
            requested: VecDeque::new(),
        });
        pending.requested.push_back(level.to_string());
        self.reasoning_effort = Some(level.to_string());
        self.bridge.send(Command::SessionOperation {
            session_id: self.session_id.clone(),
            operation: SessionOperation::SetEffort(level.to_string()),
        });
        self.sync_effort_menu(cx);
        cx.refresh_windows();
        cx.notify();
        true
    }

    /// Flip swarm orchestration from the composer pill. Models that offer a
    /// `swarm` effort rung switch through the effort protocol and return true.
    /// Models without that rung explain why and return false, so the caller can
    /// open the model picker instead of sending a no-op runtime command.
    pub(super) fn toggle_swarm_mode(&mut self, cx: &mut Context<Self>) -> bool {
        if self.is_acp_managed_agent() {
            let notice = if jcode_desktop_i18n::is_zh() {
                "Antigravity ACP 通道由外部代理托管工具，不支持 Jcode 集群编排；请切换 OpenAI / Claude 等直连模型"
                    .to_string()
            } else {
                "Antigravity ACP delegates tools to the external agent and cannot run Jcode Swarm. Switch to a direct model such as OpenAI or Claude."
                    .to_string()
            };
            self.effort_notice(notice, cx);
            return false;
        }
        if self.is_side_document() || self.preview_state.is_some() {
            return false;
        }
        let ladder = self.effort_ladder();
        if ladder.contains(&"swarm") {
            if self.reasoning_effort.as_deref() == Some("swarm") {
                let target = if ladder.contains(&"high") {
                    "high"
                } else if ladder.contains(&"medium") {
                    "medium"
                } else {
                    ladder
                        .iter()
                        .copied()
                        .find(|level| *level != "swarm")
                        .unwrap_or("high")
                };
                if self.request_effort(target, cx) {
                    let notice = if jcode_desktop_i18n::is_zh() {
                        format!("已切回常规模式（{}）", effort::label(target))
                    } else {
                        format!("Effort: {}", effort::label(target))
                    };
                    self.effort_notice(notice, cx);
                }
            } else if self.request_effort("swarm", cx) {
                let notice = if jcode_desktop_i18n::is_zh() {
                    "已开启集群编排模式（Swarm）".to_string()
                } else {
                    "Swarm mode enabled".to_string()
                };
                self.effort_notice(notice, cx);
            }
            true
        } else {
            let notice = if jcode_desktop_i18n::is_zh() {
                "当前模型不支持 Swarm 编排档，请先选择一个支持编排的模型（如 OpenAI / Claude）"
                    .to_string()
            } else {
                "Current model does not support Swarm effort. Choose a model that supports effort levels."
                    .to_string()
            };
            self.effort_notice(notice, cx);
            false
        }
    }

    /// One rung up (`direction > 0`) or down, from the fast effort keys.
    pub(super) fn step_effort(&mut self, direction: i8, cx: &mut Context<Self>) {
        let ladder = self.effort_ladder();
        if ladder.is_empty() {
            self.effort_notice("Reasoning effort not available for this model".into(), cx);
            return;
        }
        match effort::step(&ladder, self.reasoning_effort.as_deref(), direction) {
            Some(next) => {
                if self.request_effort(next, cx) {
                    self.effort_notice(format!("Effort: {}", effort::label(next)), cx);
                }
            }
            None => {
                let current = self
                    .reasoning_effort
                    .as_deref()
                    .map(effort::label)
                    .unwrap_or("default");
                let end = if direction > 0 {
                    "strongest"
                } else {
                    "weakest"
                };
                self.effort_notice(format!("Effort: {current} (already {end})"), cx);
            }
        }
    }

    /// A quiet confirmation under the composer, like the TUI status notice.
    fn effort_notice(&mut self, notice: String, cx: &mut Context<Self>) {
        let input = self.input.clone();
        cx.defer(move |cx| input.update(cx, |input, cx| input.set_transient_notice(notice, cx)));
    }

    /// The runtime answered one effort request.
    pub(crate) fn effort_settled(
        &mut self,
        effort: &str,
        error: Option<&str>,
        cx: &mut Context<Self>,
    ) {
        let Some(pending) = self.pending_effort.as_mut() else {
            if let Some(error) = error {
                self.items.push(Item::Error(format!(
                    "Failed to set effort `{effort}`: {error}"
                )));
            }
            cx.notify();
            return;
        };
        if let Some(index) = pending.requested.iter().position(|level| level == effort) {
            pending.requested.remove(index);
        }
        let settled = pending.requested.is_empty();
        if let Some(error) = error {
            self.items.push(Item::Error(format!(
                "Failed to set effort `{effort}`: {error}"
            )));
            crate::sounds::play(crate::sounds::Cue::Error, cx);
            if settled {
                // Nothing newer is in flight, so the pill must return to the
                // level the provider is still using.
                self.reasoning_effort = pending.previous.clone();
            }
        }
        if settled {
            self.pending_effort = None;
        }
        self.sync_effort_menu(cx);
        cx.refresh_windows();
        cx.notify();
    }

    /// Identity reported an effort. While requests are in flight, an older
    /// broadcast must not snap the pill back between rapid keypresses.
    pub(super) fn identity_effort(&mut self, reported: Option<String>) {
        match &mut self.pending_effort {
            Some(pending) => {
                // Remember the runtime's truth for a later refusal, but keep
                // showing the newest request.
                pending.previous = reported;
            }
            None => self.reasoning_effort = reported,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::harness::Command;
    use std::sync::mpsc::Receiver;

    fn setup<'a>(
        cx: &'a mut gpui::TestAppContext,
        provider: &str,
        model: &str,
        effort: Option<&str>,
    ) -> (
        Entity<Panel>,
        &'a mut gpui::VisualTestContext,
        Receiver<Command>,
    ) {
        cx.update(crate::input::bind_keys);
        let (bridge, commands) = crate::harness::spawn_recording();
        let (workspace, vcx) = cx.add_window_view(|_, cx| {
            let mut workspace =
                crate::workspace::Workspace::for_test(crate::learning::Coach::new(), cx);
            workspace.set_test_bridge(bridge);
            workspace.push_test_panel("session-a", cx);
            workspace
        });
        let mut panel = None;
        workspace.update(vcx, |workspace, _| panel = workspace.test_panel(0));
        let panel = panel.expect("test panel exists");
        panel.update(vcx, |panel, cx| {
            panel.apply(
                &ApiEvent::ModelInfo {
                    session_id: "session-a".into(),
                    provider: Some(provider.into()),
                    model: Some(model.into()),
                    reasoning_effort: effort.map(str::to_string),
                    auth_method: None,
                    account_label: None,
                },
                cx,
            );
        });
        vcx.update(|window, cx| {
            let handle = panel.read(cx).input.read(cx).focus_handle.clone();
            window.focus(&handle, cx);
        });
        vcx.run_until_parked();
        (panel, vcx, commands)
    }

    fn sent_efforts(commands: &Receiver<Command>) -> Vec<String> {
        commands
            .try_iter()
            .filter_map(|command| match command {
                Command::SessionOperation {
                    operation: SessionOperation::SetEffort(effort),
                    ..
                } => Some(effort),
                _ => None,
            })
            .collect()
    }

    fn effort_of(panel: &Entity<Panel>, vcx: &mut gpui::VisualTestContext) -> Option<String> {
        panel.read_with(vcx, |panel, _| panel.reasoning_effort.clone())
    }

    /// The configured chords (Alt+Left/Right by default) step one rung at a
    /// time from the focused composer, stop at the ends, and update the pill
    /// immediately without waiting for the runtime.
    #[gpui::test]
    fn fast_effort_keys_step_the_ladder_from_the_composer(cx: &mut gpui::TestAppContext) {
        let keys = crate::effort::EffortKeys::from_config();
        let (Some(up), Some(down)) = (keys.increase.first(), keys.decrease.first()) else {
            return; // Effort keys disabled in this user's config.
        };
        let (panel, vcx, commands) = setup(cx, "openai", "gpt-5.6-sol", Some("high"));

        vcx.simulate_keystrokes(up);
        vcx.run_until_parked();
        assert_eq!(effort_of(&panel, vcx).as_deref(), Some("xhigh"));
        vcx.simulate_keystrokes(up);
        vcx.simulate_keystrokes(down);
        vcx.simulate_keystrokes(down);
        vcx.run_until_parked();
        assert_eq!(effort_of(&panel, vcx).as_deref(), Some("high"));
        assert_eq!(sent_efforts(&commands), ["xhigh", "max", "xhigh", "high"]);
        assert_eq!(
            panel.read_with(vcx, |panel, cx| panel
                .input
                .read(cx)
                .transient_notice()
                .map(str::to_string)),
            Some("Effort: High".into())
        );
        assert_eq!(
            panel.read_with(vcx, |panel, cx| panel.input.read(cx).content.to_string()),
            "",
            "effort keys must not type or move text in the composer"
        );
    }

    #[gpui::test]
    fn fast_effort_keys_stop_at_the_strongest_level(cx: &mut gpui::TestAppContext) {
        let keys = crate::effort::EffortKeys::from_config();
        let Some(up) = keys.increase.first() else {
            return;
        };
        let (panel, vcx, commands) = setup(cx, "anthropic", "claude-sonnet-4-6", None);
        let top = *panel
            .read_with(vcx, |panel, _| panel.effort_ladder())
            .last()
            .unwrap();
        panel.update(vcx, |panel, _| panel.reasoning_effort = Some(top.into()));
        vcx.simulate_keystrokes(up);
        vcx.run_until_parked();
        assert_eq!(effort_of(&panel, vcx).as_deref(), Some(top));
        assert!(
            sent_efforts(&commands).is_empty(),
            "nothing to send at the top"
        );
        assert!(
            panel
                .read_with(vcx, |panel, cx| panel
                    .input
                    .read(cx)
                    .transient_notice()
                    .map(str::to_string))
                .is_some_and(|notice| notice.contains("already strongest"))
        );
    }

    /// A refused request restores the level the provider is still using, and
    /// an identity broadcast between rapid presses does not snap the pill back.
    #[gpui::test]
    fn a_refusal_restores_the_previous_effort(cx: &mut gpui::TestAppContext) {
        let (panel, vcx, commands) = setup(cx, "openai", "gpt-5.6-sol", Some("medium"));
        panel.update(vcx, |panel, cx| {
            assert!(panel.request_effort("high", cx));
            assert!(panel.request_effort("xhigh", cx));
            // The first change's broadcast arrives while xhigh is in flight.
            panel.apply(
                &ApiEvent::ModelInfo {
                    session_id: "session-a".into(),
                    provider: Some("openai".into()),
                    model: Some("gpt-5.6-sol".into()),
                    reasoning_effort: Some("high".into()),
                    auth_method: None,
                    account_label: None,
                },
                cx,
            );
            assert_eq!(panel.reasoning_effort.as_deref(), Some("xhigh"));
            panel.effort_settled("high", None, cx);
            panel.effort_settled("xhigh", Some("not supported"), cx);
            assert_eq!(panel.reasoning_effort.as_deref(), Some("high"));
            assert!(matches!(panel.items.last(), Some(Item::Error(error)) if error.contains("not supported")));
            // Settled: later identity is authoritative again.
            panel.apply(
                &ApiEvent::ModelInfo {
                    session_id: "session-a".into(),
                    provider: Some("openai".into()),
                    model: Some("gpt-5.6-sol".into()),
                    reasoning_effort: None,
                    auth_method: None,
                    account_label: None,
                },
                cx,
            );
            assert_eq!(panel.reasoning_effort, None);
        });
        assert_eq!(sent_efforts(&commands), ["high", "xhigh"]);
    }

    /// `/effort` offers and accepts only the serving model's levels.
    #[gpui::test]
    fn slash_effort_follows_the_serving_model(cx: &mut gpui::TestAppContext) {
        let (panel, vcx, commands) = setup(cx, "anthropic", "claude-sonnet-4-6", Some("high"));
        vcx.simulate_input("/effort minimal");
        vcx.simulate_keystrokes("enter");
        vcx.run_until_parked();
        assert!(
            sent_efforts(&commands).is_empty(),
            "Claude has no minimal level"
        );
        assert!(panel.read_with(vcx, |panel, _| matches!(
            panel.items.last(),
            Some(Item::Error(error)) if error.contains("low|medium|high")
        )));

        panel.update(vcx, |panel, cx| {
            panel
                .input
                .update(cx, |input, cx| input.set_content(String::new(), cx))
        });
        vcx.simulate_input("/effort Low");
        vcx.simulate_keystrokes("enter");
        vcx.run_until_parked();
        assert_eq!(sent_efforts(&commands), ["low"]);
        assert_eq!(effort_of(&panel, vcx).as_deref(), Some("low"));
    }

    /// The pill menu opens on the current level, so Enter keeps it.
    #[gpui::test]
    fn effort_menu_opens_on_the_current_level(cx: &mut gpui::TestAppContext) {
        let (panel, vcx, commands) = setup(cx, "openai", "gpt-5.6-sol", Some("xhigh"));
        vcx.update(|window, cx| {
            panel.update(cx, |panel, cx| panel.toggle_effort_picker(window, cx))
        });
        vcx.run_until_parked();
        vcx.simulate_keystrokes("down enter");
        vcx.run_until_parked();
        assert_eq!(sent_efforts(&commands), ["max"]);
        assert_eq!(
            panel.read_with(vcx, |panel, cx| panel.input.read(cx).content.to_string()),
            "",
            "the menu closes after choosing"
        );
    }

    /// Swarm has three faces: single-agent, Swarm standby, and the model
    /// actually orchestrating. Only the last one lights the composer's
    /// live dot and topology shortcut plus the top-tab badge, and it all
    /// goes dark again when the workers and the swarm tool finish.
    #[gpui::test]
    fn swarm_indicator_lights_only_while_actually_orchestrating(
        cx: &mut gpui::TestAppContext,
    ) {
        let (panel, vcx, commands) = setup(cx, "openai", "gpt-5.6-sol", Some("high"));
        const DARK: [&str; 4] = [
            "panel-swarm-banner",
            "panel-swarm-live-dot",
            "panel-swarm-live-graph",
            "live-session-tab-0-swarm",
        ];
        let assert_dark = |vcx: &mut gpui::VisualTestContext, phase: &str| {
            for selector in DARK {
                assert!(
                    vcx.debug_bounds(selector).is_none(),
                    "{phase}: {selector} must stay dark"
                );
            }
        };
        vcx.run_until_parked();
        assert_dark(vcx, "single-agent mode");

        // Standby: Swarm effort is on, but nothing is orchestrating yet.
        panel.update(vcx, |panel, cx| {
            assert!(panel.toggle_swarm_mode(cx));
            panel.set_swarm_runtime_status(0, 0, true, 3, "xhigh", cx);
            assert!(panel.is_swarm_mode());
            assert!(!panel.is_swarm_orchestrating());
        });
        vcx.run_until_parked();
        assert_dark(vcx, "swarm standby");
        assert!(
            vcx.debug_bounds("panel-swarm-toggle").is_some(),
            "standby keeps the quiet swarm toggle pill"
        );

        // Orchestrating via live worker counts.
        panel.update(vcx, |panel, cx| {
            panel.set_swarm_runtime_status(2, 3, true, 3, "xhigh", cx);
            assert!(panel.is_swarm_orchestrating());
        });
        vcx.run_until_parked();
        assert!(
            vcx.debug_bounds("panel-swarm-banner").is_none(),
            "the old banner above the composer must never come back"
        );
        for selector in [
            "panel-swarm-live-dot",
            "panel-swarm-live-graph",
            "live-session-tab-0-swarm",
        ] {
            let bounds = vcx
                .debug_bounds(selector)
                .unwrap_or_else(|| panic!("expected rendered bounds for {selector}"));
            assert!(
                f32::from(bounds.size.width) > 0.0 && f32::from(bounds.size.height) > 0.0,
                "{selector} should have non-zero size"
            );
            // Both live indicators are circles painted from their bounds
            // centre, so their boxes must stay square at any scale.
            if matches!(selector, "panel-swarm-live-dot" | "panel-swarm-live-graph") {
                assert!(
                    (f32::from(bounds.size.width) - f32::from(bounds.size.height)).abs() < 0.5,
                    "{selector} must be square (circular), got {bounds:?}"
                );
            }
        }

        // Orchestrating via a running swarm tool alone (no worker yet).
        panel.update(vcx, |panel, cx| {
            panel.set_swarm_runtime_status(0, 3, true, 3, "xhigh", cx);
            panel.items.push(Item::Tool {
                call_id: "swarm-call".into(),
                name: "swarm".into(),
                input: "{}".into(),
                output: String::new(),
                done: false,
                error: None,
            });
            assert!(panel.has_running_swarm_tool());
            assert!(panel.is_swarm_orchestrating());
            cx.notify();
        });
        vcx.run_until_parked();
        for selector in [
            "panel-swarm-live-dot",
            "panel-swarm-live-graph",
            "live-session-tab-0-swarm",
        ] {
            assert!(
                vcx.debug_bounds(selector).is_some(),
                "a running swarm tool alone must light {selector}"
            );
        }

        // Everything finishes: back to quiet standby, toggle still there.
        panel.update(vcx, |panel, cx| {
            if let Some(Item::Tool { done, .. }) = panel.items.iter_mut().last() {
                *done = true;
            }
            panel.set_swarm_runtime_status(0, 0, true, 3, "xhigh", cx);
            assert!(!panel.is_swarm_orchestrating());
            cx.notify();
        });
        vcx.run_until_parked();
        assert_dark(vcx, "orchestration finished");

        panel.update(vcx, |panel, cx| {
            assert!(panel.toggle_swarm_mode(cx));
        });
        assert_eq!(sent_efforts(&commands), ["swarm", "high"]);
    }

    /// 任务栏进度必须跟随子智能体：主会话 idle 但 worker / swarm 工具
    /// 运行中仍保持 busy；全部结束后立即归零。`is_busy()` 语义不变。
    #[gpui::test]
    fn taskbar_busy_tracks_subagents_while_main_session_is_idle(
        cx: &mut gpui::TestAppContext,
    ) {
        let (panel, vcx, _commands) = setup(cx, "openai", "gpt-5.6-sol", Some("high"));
        panel.update(vcx, |panel, cx| {
            // 全 idle：两者皆 false。
            assert!(!panel.is_busy());
            assert!(!panel.is_taskbar_busy());

            // 主会话忙碌：两者皆 true。
            panel.status = "thinking".into();
            assert!(panel.is_busy());
            assert!(panel.is_taskbar_busy());
            panel.status = "idle".into();
            assert!(!panel.is_busy());
            assert!(!panel.is_taskbar_busy());

            // 主会话 idle、子智能体 worker 运行中：is_busy 不变，
            // 任务栏保持 busy。
            panel.set_swarm_runtime_status(2, 3, true, 3, "xhigh", cx);
            assert!(panel.is_swarm_orchestrating());
            assert!(!panel.is_busy(), "is_busy keeps main-session semantics");
            assert!(panel.is_taskbar_busy());

            // worker 计数归零但 swarm 工具仍在运行：继续 busy。
            panel.set_swarm_runtime_status(0, 3, true, 3, "xhigh", cx);
            panel.items.push(Item::Tool {
                call_id: "taskbar-swarm-call".into(),
                name: "swarm".into(),
                input: "{}".into(),
                output: String::new(),
                done: false,
                error: None,
            });
            assert!(!panel.is_busy());
            assert!(panel.is_taskbar_busy());

            // 全部结束：立即归零。
            if let Some(Item::Tool { done, .. }) = panel.items.iter_mut().last() {
                *done = true;
            }
            panel.set_swarm_runtime_status(0, 0, true, 3, "xhigh", cx);
            assert!(!panel.is_swarm_orchestrating());
            assert!(!panel.is_busy());
            assert!(!panel.is_taskbar_busy());
        });
    }
}
