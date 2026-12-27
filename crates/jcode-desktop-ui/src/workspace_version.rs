//! Workspace-wide version and updater status in the header chrome.
use super::*;
use crate::updates::{ReleaseStatus, UpdateState};

fn is_zh() -> bool {
    jcode_desktop_i18n::is_zh()
}

/// English preserves the upstream copy verbatim; Chinese returns the translation.
fn zh_text(en: &'static str, zh: &'static str) -> &'static str {
    if is_zh() { zh } else { en }
}

fn status_label(
    release: &ReleaseStatus,
    update: &UpdateState,
    source: bool,
) -> (String, Option<&'static str>) {
    match update {
        UpdateState::Checking => (zh_text("Updating…", "正在更新…").to_owned(), None),
        UpdateState::Available { version } => (
            if is_zh() {
                format!("正在下载 {version}…")
            } else {
                format!("Downloading {version}…")
            },
            None,
        ),
        UpdateState::ReadyToRestart { .. } => (
            zh_text("Update ready", "更新已就绪").to_owned(),
            Some(zh_text("Restart", "重启")),
        ),
        UpdateState::Finished { .. } => (zh_text("Update result", "更新结果").to_owned(), None),
        UpdateState::Failed { .. } => (
            zh_text("Update failed", "更新失败").to_owned(),
            Some(zh_text("Retry", "重试")),
        ),
        UpdateState::Idle => match release {
            ReleaseStatus::Unknown | ReleaseStatus::Checking => (
                zh_text("Checking for updates…", "正在检查更新…").to_owned(),
                None,
            ),
            ReleaseStatus::Current { .. } => (
                zh_text("No channel update", "当前渠道已是最新版本").to_owned(),
                None,
            ),
            // A source checkout cannot install a release in place.
            ReleaseStatus::Newer { version } if source => (
                if is_zh() {
                    format!("{version} 已发布")
                } else {
                    format!("{version} released")
                },
                None,
            ),
            ReleaseStatus::Newer { version } => (
                if is_zh() {
                    format!("{version} 可用")
                } else {
                    format!("{version} available")
                },
                Some(zh_text("Update", "更新")),
            ),
            ReleaseStatus::Error { .. } => {
                (zh_text("Unable to check", "无法检查更新").to_owned(), None)
            }
            ReleaseStatus::Source => (zh_text("Development build", "开发版本").to_owned(), None),
        },
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Tone {
    Busy,
    Good,
    News,
    Bad,
}

/// What a check the user just asked for is doing, shown beside the version.
/// `None` when the Restart or Update action already says it.
fn check_feedback(release: &ReleaseStatus, update: &UpdateState) -> Option<(String, Tone)> {
    Some(match update {
        UpdateState::Checking => (zh_text("Checking…", "正在检查…").into(), Tone::Busy),
        UpdateState::Available { version } => (
            if is_zh() {
                format!("正在下载 {version}…")
            } else {
                format!("Downloading {version}…")
            },
            Tone::Busy,
        ),
        UpdateState::ReadyToRestart { .. } => return None,
        UpdateState::Failed { .. } => (zh_text("Update failed", "更新失败").into(), Tone::Bad),
        UpdateState::Finished { .. } | UpdateState::Idle => match release {
            ReleaseStatus::Unknown | ReleaseStatus::Checking => {
                (zh_text("Checking…", "正在检查…").into(), Tone::Busy)
            }
            ReleaseStatus::Current { .. } => (
                zh_text("No channel update", "当前渠道已是最新版本").into(),
                Tone::Good,
            ),
            ReleaseStatus::Newer { version } => (
                if is_zh() {
                    format!("v{version} 已发布")
                } else {
                    format!("v{version} out")
                },
                Tone::News,
            ),
            ReleaseStatus::Error { .. } => {
                (zh_text("Couldn't check", "无法检查").into(), Tone::Bad)
            }
            ReleaseStatus::Source => return None,
        },
    })
}

/// Plain-text update state for the Settings「软件更新与关于」section.
/// No decorative markers: the caller colors the text subtly by `Tone`.
pub(super) fn settings_update_status(
    release: &ReleaseStatus,
    update: &UpdateState,
    source: bool,
) -> (String, Tone) {
    match update {
        UpdateState::Checking => (
            zh_text("Checking for updates…", "正在检查更新…").to_owned(),
            Tone::Busy,
        ),
        UpdateState::Available { version } => (
            if is_zh() {
                format!("正在下载 v{version}…")
            } else {
                format!("Downloading v{version}…")
            },
            Tone::Busy,
        ),
        UpdateState::ReadyToRestart { version } => (
            if is_zh() {
                format!("v{version} 已下载 · 点击「立即重启生效」完成更新")
            } else {
                format!("v{version} downloaded · click Restart to apply update")
            },
            Tone::News,
        ),
        UpdateState::Failed { message } => (message.clone(), Tone::Bad),
        UpdateState::Finished { message }
            if matches!(release, ReleaseStatus::Current { .. }) =>
        {
            let _ = message;
            match release {
                ReleaseStatus::Current { latest } => (
                    if is_zh() {
                        format!("已是最新版本（更新渠道：v{latest}）")
                    } else {
                        format!("You're up to date (update channel: v{latest})")
                    },
                    Tone::Good,
                ),
                _ => unreachable!(),
            }
        }
        UpdateState::Finished { message } => (message.clone(), Tone::Good),
        UpdateState::Idle => match release {
            ReleaseStatus::Unknown | ReleaseStatus::Checking => (
                zh_text("Checking for updates…", "正在检查更新…").to_owned(),
                Tone::Busy,
            ),
            ReleaseStatus::Current { latest } => (
                if is_zh() {
                    format!("已是最新版本（更新渠道：v{latest}）")
                } else {
                    format!("You're up to date (update channel: v{latest})")
                },
                Tone::Good,
            ),
            ReleaseStatus::Newer { version } if source => (
                if is_zh() {
                    format!("v{version} 已发布 · 此源码构建通过 Git 与 Ctrl+R 更新")
                } else {
                    format!("v{version} released · this source build updates through Git and Ctrl+R")
                },
                Tone::News,
            ),
            ReleaseStatus::Newer { version } => (
                if is_zh() {
                    format!("v{version} 已发布 · 点击「立即更新」升级")
                } else {
                    format!("v{version} available · click Update now to upgrade")
                },
                Tone::News,
            ),
            ReleaseStatus::Error { message } => (
                if is_zh() {
                    format!("无法检查更新：{message}")
                } else {
                    format!("Could not check for updates: {message}")
                },
                Tone::Bad,
            ),
            ReleaseStatus::Source => (
                zh_text(
                    "Development build · release status not checked",
                    "开发版本 · 尚未检查发布状态",
                )
                .to_owned(),
                Tone::Busy,
            ),
        },
    }
}

fn visible_feedback() -> Option<(String, Tone)> {
    updates::user_check_visible()
        .then(|| check_feedback(&updates::release_status(), &updates::current()))
        .flatten()
}

const CHAR_WIDTH: f32 = 5.4;

fn label_width(text: &str) -> f32 {
    text.chars()
        .map(|ch| if ch.is_ascii() { CHAR_WIDTH } else { CHAR_WIDTH * 2.0 })
        .sum()
}

/// Size the pill to its short version string, with room for an optional action
/// and the result of a check the user asked for.
pub(super) fn pill_width() -> f32 {
    pill_width_at_scale(crate::ui_scale::scale())
}

pub(super) fn pill_width_at_scale(scale: f32) -> f32 {
    let s = scale.max(0.75);
    let (_, action) = status_label(
        &updates::release_status(),
        &updates::current(),
        updates::is_source_build(),
    );
    let version =
        ((crate::build_info::VERSION.len() + 1) as f32 * CHAR_WIDTH * s + 16.0 * s)
            .clamp(64.0 * s, 132.0 * s);
    let feedback = visible_feedback().map_or(0.0, |(text, _)| (label_width(&text) + 10.0) * s);
    let action_w = action.map_or(0.0, |label| (label_width(label) + 16.0) * s);
    (version + feedback + action_w).ceil()
}

impl Workspace {
    /// Clicking the version pill: check for a newer release right away and
    /// ask the platform updater to check, download, or install whatever is
    /// next. The pill shows the check and its result.
    pub(crate) fn check_and_apply_update() {
        updates::note_user_check();
        updates::check_release_now();
        // A source checkout only reports releases. Ctrl+R or /update rebuild it.
        if updates::is_source_build() {
            return;
        }
        if updates::request_now() == updates::UpdateRequest::Unavailable {
            updates::set(UpdateState::Failed {
                message: zh_text(
                    "Automatic updates are unavailable in this build. Install the latest OiiO release manually.",
                    "此版本暂不支持自动更新。请手动安装最新 OiiO 发行版。",
                )
                .into(),
            });
        }
    }

    fn render_version_pill(
        &mut self,
        width: f32,
        id_suffix: &str,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let release = updates::release_status();
        let update = updates::current();
        let (label, action) = status_label(&release, &update, updates::is_source_build());
        let feedback = visible_feedback();
        let theme = Theme::global();
        let feedback = feedback.map(|(text, tone)| {
            let color = match tone {
                Tone::Busy => theme.ACCENT,
                Tone::Good => theme.OK,
                Tone::News => theme.ACCENT,
                Tone::Bad => theme.ERROR,
            };
            let content = if tone == Tone::Busy {
                let ticker = self.version_pulse.get(
                    &format!("check{id_suffix}"),
                    crate::pulse_text::Kind::PulseText {
                        text: text.into(),
                        period: crate::pulse_text::TOOL_PULSE_PERIOD,
                        curve: version_check_pulse,
                    },
                    cx,
                );
                ticker.into_any_element()
            } else {
                div().child(text).into_any_element()
            };
            div()
                .id(format!("workspace-version-check{id_suffix}"))
                .debug_selector(|| format!("workspace-version-check{id_suffix}"))
                .flex_none()
                .text_color(color)
                .font_family(theme.FONT_MONO)
                .text_size(crate::ui_scale::px(9.0))
                .child(content)
        });
        if feedback.is_none() {
            self.version_pulse.retain(|_| false);
        }
        let detail = match &update {
            UpdateState::Finished { message } if matches!(&release, ReleaseStatus::Current { .. }) => {
                if is_zh() {
                    format!("{message} 单独发布的测试版不在此检查范围内。")
                } else {
                    format!("{message} Betas published separately are not offered by this check.")
                }
            }
            UpdateState::Finished { message } | UpdateState::Failed { message } => message.clone(),
            _ => match &release {
                ReleaseStatus::Error { message } => message.clone(),
                ReleaseStatus::Source => zh_text(
                    "Local source build. Release status cannot establish whether this checkout is current. Use Ctrl+R to rebuild local changes.",
                    "本地源码构建。发布状态无法判断此检出是否为最新版本。使用 Ctrl+R 重新构建本地更改。",
                )
                .into(),
                ReleaseStatus::Current { latest } => {
                    if is_zh() {
                        format!("更新渠道：v{latest}。单独发布的测试版不在此检查范围内。")
                    } else {
                        format!("Update channel: v{latest}. Betas published separately are not offered by this check.")
                    }
                }
                ReleaseStatus::Newer { version } if updates::is_source_build() => {
                    if is_zh() {
                        format!("v{version} 已发布。此源码构建通过 Git 和 Ctrl+R 更新。")
                    } else {
                        format!("v{version} is released. This source build updates through Git and Ctrl+R.")
                    }
                }
                _ => label.clone(),
            },
        };
        div()
            .id(format!("workspace-version{id_suffix}"))
            .debug_selector(|| format!("workspace-version{id_suffix}"))
            .flex_shrink_0()
            .w(px((width - 4.0).max(0.0)))
            .h(crate::ui_scale::px(22.0))
            .overflow_hidden()
            .rounded_full()
            .bg(theme.surface_pill_bg(false))
            .border_1()
            .border_color(theme.surface_pill_border(false))
            .px(crate::ui_scale::px(7.0))
            .flex()
            .items_center()
            .gap(crate::ui_scale::px(4.0))
            .occlude()
            .cursor_pointer()
            .hover(|el| el.bg(theme.surface_pill_bg(true)))
            .on_mouse_down(gpui::MouseButton::Left, |_, window, cx| {
                cx.stop_propagation();
                window.prevent_default();
            })
            .on_click(cx.listener(|_, _, _, cx| {
                cx.stop_propagation();
                Self::check_and_apply_update();
                cx.notify();
            }))
            .tooltip(move |_, cx| {
                cx.new(|_| {
                    live_tabs::TabTooltip(
                        if is_zh() {
                            format!(
                                "{}\n点击检查更新",
                                if detail == label {
                                    label.clone()
                                } else {
                                    format!("{label}\n{detail}")
                                }
                            )
                        } else {
                            format!(
                                "{}\nClick to check for updates",
                                if detail == label {
                                    label.clone()
                                } else {
                                    format!("{label}\n{detail}")
                                }
                            )
                        }
                        .into(),
                    )
                })
                .into()
            })
            .child(
                div()
                    .id(format!("workspace-build{id_suffix}"))
                    .debug_selector(|| format!("workspace-build{id_suffix}"))
                    .min_w_0()
                    .flex_1()
                    .truncate()
                    .font_family(Theme::global().FONT_MONO)
                    .text_size(crate::ui_scale::px(9.0))
                    .text_color(Theme::global().TEXT_DIM)
                    .tooltip(|_, cx| cx.new(|_| crate::build_info::BuildTooltip).into())
                    .child(crate::build_info::version()),
            )
            .children(feedback)
            .when_some(action, |el, action| {
                el.child(
                    div()
                        .id(format!("workspace-update-button{id_suffix}"))
                        .debug_selector(|| format!("workspace-update-button{id_suffix}"))
                        .flex_none()
                        .px(crate::ui_scale::px(5.0))
                        .h(crate::ui_scale::px(16.0))
                        .flex()
                        .items_center()
                        .rounded_full()
                        .bg(Theme::global().ACCENT.opacity(0.12))
                        .text_color(Theme::global().ACCENT)
                        .font_family(Theme::global().FONT_MONO)
                        .text_size(crate::ui_scale::px(9.0))
                        .cursor_pointer()
                        .hover(|el| el.bg(Theme::global().ACCENT.opacity(0.22)))
                        .child(action),
                )
            })
    }

    pub(super) fn render_version_header(
        &mut self,
        left: f32,
        width: f32,
        height: f32,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        div()
            .absolute()
            .left(px(left))
            .top_0()
            .w(px(width))
            .h(px(height))
            .flex()
            .items_center()
            .child(self.render_version_pill(width, "", cx))
            .into_any_element()
    }

    /// 判断 OiiO 更新胶囊是否处于值得提醒的状态（非 Idle 或存在新版本）。
    pub(super) fn oiio_update_capsule_noteworthy() -> bool {
        !matches!(updates::current(), UpdateState::Idle)
            || matches!(updates::release_status(), ReleaseStatus::Newer { .. })
    }

    /// OiiO 更新胶囊的唯一渲染入口：主界面与单面板共用同一实现，
    /// 保证视觉合规一致（`rounded_full` 全圆角、无状态点、无红色边框）、
    /// 文案与点击语义一致（点击走 `check_and_apply_update`）。
    /// 胶囊实例使用独立元素 id 后缀，避免与头部 pill 同帧共存时
    /// ElementId 冲突导致点击失效。
    pub(super) fn render_oiio_update_capsule(
        &mut self,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        self.render_version_pill(pill_width(), "-capsule", cx)
            .into_any_element()
    }

    pub(super) fn render_version_footer(
        &mut self,
        width: f32,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        self.render_version_pill(width, "", cx)
            .absolute()
            .right(px(8.0))
            .bottom(px(3.0))
            .into_any_element()
    }
}

fn version_check_pulse(phase: f32) -> f32 {
    0.6 + 0.4 * (phase * std::f32::consts::TAU).cos()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_status_never_calls_an_unchecked_build_latest() {
        for release in [
            ReleaseStatus::Unknown,
            ReleaseStatus::Checking,
            ReleaseStatus::Source,
            ReleaseStatus::Error {
                message: "offline".into(),
            },
        ] {
            let (label, action) = status_label(&release, &UpdateState::Idle, false);
            assert_ne!(label, "No channel update");
            assert!(action.is_none());
        }
        assert_eq!(
            status_label(
                &ReleaseStatus::Current {
                    latest: "1.0.0".into()
                },
                &UpdateState::Idle,
                false
            ),
            ("No channel update".into(), None)
        );
        let newer = ReleaseStatus::Newer {
            version: "1.1.0".into(),
        };
        assert_eq!(
            status_label(&newer, &UpdateState::Idle, false).1,
            Some("Update")
        );
        assert_eq!(
            status_label(&newer, &UpdateState::Idle, true).1,
            None,
            "a source checkout cannot install a release"
        );
        assert_eq!(status_label(&newer, &UpdateState::Checking, false).1, None);
        assert_eq!(
            status_label(
                &newer,
                &UpdateState::ReadyToRestart {
                    version: "1.1.0".into()
                },
                false
            )
            .1,
            Some("Restart")
        );
    }

    #[test]
    fn a_requested_check_reports_progress_then_its_result() {
        let current = ReleaseStatus::Current {
            latest: "1.0.0".into(),
        };
        assert_eq!(
            check_feedback(&ReleaseStatus::Checking, &UpdateState::Idle),
            Some(("Checking…".into(), Tone::Busy))
        );
        assert_eq!(
            check_feedback(&current, &UpdateState::Checking),
            Some(("Checking…".into(), Tone::Busy))
        );
        assert_eq!(
            check_feedback(&current, &UpdateState::Idle),
            Some(("No channel update".into(), Tone::Good))
        );
        assert_eq!(
            check_feedback(
                &current,
                &UpdateState::Finished {
                    message: "current".into()
                }
            ),
            Some(("No channel update".into(), Tone::Good))
        );
        assert_eq!(
            check_feedback(
                &ReleaseStatus::Newer {
                    version: "1.1.0".into()
                },
                &UpdateState::Idle
            ),
            Some(("v1.1.0 out".into(), Tone::News))
        );
        assert_eq!(
            check_feedback(
                &ReleaseStatus::Error {
                    message: "offline".into()
                },
                &UpdateState::Idle
            )
            .map(|(_, tone)| tone),
            Some(Tone::Bad)
        );
        assert_eq!(
            check_feedback(
                &current,
                &UpdateState::ReadyToRestart {
                    version: "1.1.0".into()
                }
            ),
            None,
            "Restart already says it"
        );
    }
    #[test]
    fn settings_status_covers_every_update_state_without_brand_leaks() {
        let current = ReleaseStatus::Current {
            latest: "0.8.3-cn.24".into(),
        };
        let newer = ReleaseStatus::Newer {
            version: "0.8.3-cn.25".into(),
        };
        // English copy (tests run in the default locale).
        assert_eq!(
            settings_update_status(&ReleaseStatus::Checking, &UpdateState::Idle, false),
            ("Checking for updates…".into(), Tone::Busy)
        );
        assert_eq!(
            settings_update_status(
                &newer,
                &UpdateState::Available {
                    version: "0.8.3-cn.25".into()
                },
                false,
            ),
            ("Downloading v0.8.3-cn.25…".into(), Tone::Busy)
        );
        assert_eq!(
            settings_update_status(
                &newer,
                &UpdateState::ReadyToRestart {
                    version: "0.8.3-cn.25".into()
                },
                false,
            ),
            (
                "v0.8.3-cn.25 downloaded · click Restart to apply update".into(),
                Tone::News
            )
        );
        assert_eq!(
            settings_update_status(&current, &UpdateState::Idle, false),
            (
                "You're up to date (update channel: v0.8.3-cn.24)".into(),
                Tone::Good
            )
        );
        assert_eq!(
            settings_update_status(&newer, &UpdateState::Idle, false),
            (
                "v0.8.3-cn.25 available · click Update now to upgrade".into(),
                Tone::News
            )
        );
        assert_eq!(
            settings_update_status(&newer, &UpdateState::Idle, true).1,
            Tone::News,
            "a source build still reports the released version"
        );
        assert_eq!(
            settings_update_status(
                &ReleaseStatus::Source,
                &UpdateState::Idle,
                true,
            ),
            (
                "Development build · release status not checked".into(),
                Tone::Busy
            )
        );
        assert_eq!(
            settings_update_status(
                &ReleaseStatus::Error {
                    message: "offline".into()
                },
                &UpdateState::Idle,
                false,
            ),
            ("Could not check for updates: offline".into(), Tone::Bad)
        );
        let (failed, tone) = settings_update_status(
            &current,
            &UpdateState::Failed {
                message: "OiiO update failed: offline. Run /update to retry.".into(),
            },
            false,
        );
        assert_eq!(tone, Tone::Bad);
        assert!(!failed.contains("Jcode Desktop"));
    }

    #[gpui::test]
    fn workspace_version_lives_in_header_and_update_button_runs_platform_action(
        cx: &mut gpui::TestAppContext,
    ) {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static REQUESTS: AtomicUsize = AtomicUsize::new(0);
        extern "C" fn check() {
            REQUESTS.fetch_add(1, Ordering::SeqCst);
        }
        let _guard = updates::test_lock();
        updates::clear_test_actions();
        updates::set_release_status(ReleaseStatus::Current {
            latest: "1.0.0".into(),
        });
        let (workspace, vcx) = cx.add_window_view(|_, cx| {
            let mut w = Workspace::for_test(learning::Coach::new(), cx);
            w.push_test_panel("version-header", cx);
            w
        });
        let draw = |vcx: &mut gpui::VisualTestContext| {
            workspace.update(vcx, |_, cx| cx.notify());
            vcx.draw(
                gpui::point(px(0.), px(0.)),
                gpui::size(px(1200.), px(800.)),
                |_, _| div(),
            );
            vcx.run_until_parked();
        };
        draw(vcx);
        let header = vcx
            .debug_bounds("workspace-version")
            .expect("version in header");
        assert!(header.origin.y < px(60.));
        assert_eq!(header.size.height, px(18.0));
        assert!(header.size.width < px(132.0), "idle version stays compact");
        let fps = vcx.debug_bounds("fps-counter").unwrap();
        let build = vcx.debug_bounds("workspace-build").unwrap();
        assert!(header.left() >= fps.right());
        assert!((header.center().y - fps.center().y).abs() < px(1.0));
        assert!(build.size.height <= px(16.0));
        assert!(build.top() >= header.top() && build.bottom() <= header.bottom());
        assert!(vcx.debug_bounds("workspace-version-status").is_none());
        assert!(
            vcx.debug_bounds("panel-build").is_none(),
            "workspace footer must not duplicate version"
        );
        assert!(vcx.debug_bounds("workspace-update-button").is_none());
        updates::set_release_status(ReleaseStatus::Newer {
            version: "1.1.0".into(),
        });
        // SAFETY: the arguments are valid extern "C" callbacks or a NUL-terminated string (or null) that outlive the call, as the export requires.
        unsafe {
            updates::jcode_update_register_actions(check, check);
        }
        draw(vcx);
        let header = vcx.debug_bounds("workspace-version").unwrap();
        let button = vcx
            .debug_bounds("workspace-update-button")
            .expect("new release offers Update");
        let build = vcx.debug_bounds("workspace-build").unwrap();
        assert!(build.right() <= button.left());
        assert!((build.center().y - button.center().y).abs() < px(1.0));
        assert!(button.right() <= header.right());
        assert!(button.origin.y >= header.origin.y);
        assert!(button.bottom() <= header.bottom());
        let before = REQUESTS.load(Ordering::SeqCst);
        vcx.simulate_click(button.center(), gpui::Modifiers::default());
        draw(vcx);
        assert_eq!(REQUESTS.load(Ordering::SeqCst), before + 1);
        assert!(
            vcx.debug_bounds("workspace-update-button").is_none(),
            "busy update cannot be clicked twice"
        );
        assert!(
            vcx.debug_bounds("update-chip").is_none(),
            "workspace uses footer pill, not update overlay"
        );
        // Clicking the version text itself also checks for and applies updates.
        updates::clear_test_actions();
        updates::set_release_status(ReleaseStatus::Current {
            latest: "1.0.0".into(),
        });
        // SAFETY: the arguments are valid extern "C" callbacks or a NUL-terminated string (or null) that outlive the call, as the export requires.
        unsafe {
            updates::jcode_update_register_actions(check, check);
        }
        draw(vcx);
        let build = vcx.debug_bounds("workspace-build").unwrap();
        let compact = vcx.debug_bounds("workspace-version").unwrap().size.width;
        assert!(vcx.debug_bounds("workspace-version-check").is_none());
        let before = REQUESTS.load(Ordering::SeqCst);
        vcx.simulate_click(build.center(), gpui::Modifiers::default());
        draw(vcx);
        assert_eq!(REQUESTS.load(Ordering::SeqCst), before + 1);
        assert_eq!(updates::current(), UpdateState::Checking);
        assert_eq!(updates::release_status(), ReleaseStatus::Checking);
        // The click is visible: the pill grows to show the running check.
        let check = vcx
            .debug_bounds("workspace-version-check")
            .expect("clicking shows the check in progress");
        let header = vcx.debug_bounds("workspace-version").unwrap();
        assert!(header.size.width > compact);
        assert!(check.right() <= header.right());
        // Its result stays visible once the check settles.
        updates::set(UpdateState::Idle);
        updates::set_release_status(ReleaseStatus::Current {
            latest: "1.0.0".into(),
        });
        draw(vcx);
        assert!(vcx.debug_bounds("workspace-version-check").is_some());
        assert_eq!(
            visible_feedback(),
            Some(("No channel update".into(), Tone::Good))
        );
        updates::clear_test_actions();
        updates::set_release_status(ReleaseStatus::Source);
    }

    #[test]
    fn pill_width_scales_linearly_with_ui_scale() {
        let w_100 = pill_width_at_scale(1.0);
        let w_125 = pill_width_at_scale(1.25);
        let w_150 = pill_width_at_scale(1.5);
        assert!(
            w_125 > w_100,
            "1.25x pill width ({w_125}) must exceed 1.0x ({w_100})"
        );
        assert!(
            w_150 > w_125,
            "1.5x pill width ({w_150}) must exceed 1.25x ({w_125})"
        );
        assert!(
            (w_150 / w_100 - 1.5).abs() < 0.08,
            "1.5x/1.0x ratio should stay close to 1.5 (got {})",
            w_150 / w_100
        );
    }
}
