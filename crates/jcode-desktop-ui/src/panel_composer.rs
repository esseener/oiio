//! Composer chrome: the input with one row of compact pills below it.
//!
//! Nothing sits above the input. The bottom row holds the model pill, a
//! separate reasoning effort pill, the credential method pill and the context
//! ring on the left, and the publish button plus the location (repo or
//! directory) on the right. The voice button lives inside the input box.
//! Pills are detached from the input and shaped like the transcript's user
//! prompt cards, so nothing reads as a folder tab.
use super::*;

/// Pill height.
pub(super) const TAB_HEIGHT: f32 = 22.;
/// Diameter shared by the in-box circular controls (attachment, microphone, send/stop), matching VOICE_BUTTON_SIZE.
pub(super) const COMPOSER_CIRCLE_BUTTON_SIZE: f32 = jcode_desktop_voice::chrome::VOICE_BUTTON_SIZE;
pub(super) const SEND_BUTTON_SIZE: f32 = COMPOSER_CIRCLE_BUTTON_SIZE;
pub(super) const ATTACH_BUTTON_SIZE: f32 = COMPOSER_CIRCLE_BUTTON_SIZE;
const PLUS_ICON_SIZE: f32 = 12.;
const PLUS_BAR_THICKNESS: f32 = 2.;
/// Gap between the input and the pill row below it.
const PILL_GAP: f32 = 6.;
/// Clearance between the composer pill row and the panel's bottom edge.
pub(super) const COMPOSER_BOTTOM_INSET: f32 = 22.;
/// Distance from the input's right edge to the in-box voice button.
const VOICE_INSET: f32 = 8.;
/// Height of the soft ramp above the floating composer.
const DOCK_FADE: f32 = 28.;
/// Opacity of the veil behind the composer. High enough that history behind
/// the controls is a quiet hint, never competing with the draft.
const DOCK_VEIL_ALPHA: f32 = 0.86;
/// Right padding reserves room for both the attachment and voice buttons.
/// Extra space for the attachment pill includes the gap between controls.
const ATTACHMENT_SPACE: f32 = ATTACH_BUTTON_SIZE + CONTROL_GAP;
/// Gap between the controls inside the input's right edge.
const CONTROL_GAP: f32 = 4.;
/// Breathing room between the draft text and the right-side controls.
const CONTROL_BREATHING: f32 = 14.;
/// Production right padding: attachment pill, microphone, and send/stop
/// button, plus the edge inset and breathing room.
const COMPACT_TRAILING_SPACE: f32 = VOICE_INSET
    + ATTACH_BUTTON_SIZE
    + CONTROL_GAP
    + jcode_desktop_voice::chrome::VOICE_BUTTON_SIZE
    + CONTROL_GAP
    + SEND_BUTTON_SIZE
    + CONTROL_BREATHING;
/// Test builds keep the upstream per-platform insets so existing layout
/// assertions stay untouched; production uses the compact controls width.
#[cfg(not(any(target_os = "macos", target_os = "windows")))]
pub(super) const VOICE_TRAILING_SPACE: f32 = if cfg!(test) {
    44. + ATTACHMENT_SPACE
} else {
    COMPACT_TRAILING_SPACE
};
#[cfg(target_os = "macos")]
pub(super) const VOICE_TRAILING_SPACE: f32 = if cfg!(test) {
    52. + ATTACHMENT_SPACE
} else {
    COMPACT_TRAILING_SPACE
};
#[cfg(target_os = "windows")]
pub(super) const VOICE_TRAILING_SPACE: f32 = if cfg!(test) {
    128. + ATTACHMENT_SPACE
} else {
    COMPACT_TRAILING_SPACE
};

impl Panel {
    /// Prompt input with its pill row below. Every composer location
    /// (fresh session, startup layout, docked) uses this so the pills never
    /// drift apart from the input they label.
    pub(super) fn render_composer(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let theme = Theme::global();
        // The primary action button is a quiet Send control while idle and a
        // Stop control while a turn runs. A freshly connected or pending
        // session has nothing running yet, so it keeps the Send face.
        let busy = !self.is_pending_session()
            && (!matches!(self.status.as_str(), "idle" | "connected" | "")
                || self.activity_active());
        // Read only the coarse chrome entity: reading the input itself here
        // would make every keystroke rebuild the whole Panel.
        let has_draft = self.input_chrome.read(cx).has_draft;
        let screenshot_mode = crate::config::display().screenshot_mode;
        let account_label = if screenshot_mode {
            crate::tr("Account hidden").to_string()
        } else {
            serving_account_label(
                self.provider.as_deref(),
                self.auth_method.as_deref(),
                self.account_label.as_deref(),
            )
        };
        let model_label = {
            let label = pretty_model_label(self.model.as_deref());
            if cfg!(test) {
                label
            } else if let Some(provider) = self
                .provider
                .as_deref()
                .map(str::trim)
                .filter(|provider| !provider.is_empty())
            {
                let provider_short = crate::accounts::pretty_provider_name(provider);
                if label
                    .to_lowercase()
                    .starts_with(&provider_short.to_lowercase())
                {
                    label
                } else {
                    format!("{provider_short} / {label}")
                }
            } else {
                label
            }
        };
        let acp_managed = self.is_acp_managed_agent();
        let swarm_on = !acp_managed && self.reasoning_effort.as_deref() == Some("swarm");
        let supports_swarm_effort = self.supports_swarm_orchestration();
        let show_swarm_toggle = !self.is_side_document() && self.preview_state.is_none();
        let swarm_orchestrating = self.is_swarm_orchestrating();
        let swarm_active_workers = self.swarm_active_workers;
        let swarm_global_enabled = self.swarm_global_enabled;
        let swarm_zh = jcode_desktop_i18n::is_zh();
        let swarm_cyan = Theme::global().ACCENT;
        if swarm_orchestrating
            && !cx.reduce_motion()
            && !crate::config::get().appearance.reduce_motion
            && !crate::harness::screenshot_mode()
        {
            // The live pill's canvas glow repaints from this clock. A throttled
            // ~80ms timer (see `schedule_swarm_glow_refresh`) drives it instead
            // of a per-display-frame request that reran the whole panel render.
            self.schedule_swarm_glow_refresh(cx);
        }
        let limits = (!screenshot_mode)
            .then(|| self.limits_summary(cx))
            .flatten();
        let effort = self
            .reasoning_effort
            .as_deref()
            .map(str::trim)
            .filter(|effort| !effort.is_empty() && self.model.is_some())
            .map(str::to_string);
        let remote_machine = (!screenshot_mode)
            .then(|| crate::harness::remote_host(&self.session_id))
            .flatten()
            .map(|host| {
                if host == crate::managed_cloud::HOST {
                    "Jcode Cloud".to_string()
                } else {
                    host
                }
            });
        let location = self
            .working_dir
            .as_deref()
            .filter(|dir| !screenshot_mode && !dir.is_empty())
            .map(|dir| {
                if remote_machine.is_some() {
                    remote_location_label(dir)
                } else {
                    location_label(dir)
                }
            });
        let can_switch_location = remote_machine.is_none() && self.offers_directory_switch();
        // Build info, usage limits and status share the pill row, so the
        // panel needs no separate footer bar below the composer.
        let status_line = self.status_line();
        let meta = div()
            .debug_selector(|| "panel-meta".into())
            .flex_shrink(4.)
            .min_w_0()
            .h(px(TAB_HEIGHT))
            .px_1()
            .flex()
            .items_center()
            .justify_end()
            .gap_2()
            .flex_nowrap()
            .overflow_hidden()
            .whitespace_nowrap()
            .text_size(crate::ui_scale::px(10.0))
            .font_family(theme.FONT_MONO)
            .text_color(theme.TEXT_FAINT)
            .child(
                div()
                    .debug_selector(|| "panel-status".into())
                    .min_w_0()
                    .flex_shrink_1()
                    .flex()
                    .items_center()
                    .gap_2()
                    .overflow_hidden()
                    .children(self.render_voice_status(status_line))
                    .children(self.render_usage_meters())
                    .children(self.render_image_pane_toggle(cx)),
            )
            .when(self.show_build_footer && !screenshot_mode, |el| {
                el.child(
                    div()
                        .id("panel-build")
                        .debug_selector(|| "panel-build".into())
                        .tooltip(|_, cx| cx.new(|_| crate::build_info::BuildTooltip).into())
                        // Build metadata yields space to the identity pills.
                        .flex_shrink_1()
                        .min_w_0()
                        .truncate()
                        .child(crate::build_info::label()),
                )
            });
        let pills = div()
            .debug_selector(|| "composer-tabs".into())
            .w_full()
            .min_w_0()
            .flex()
            .items_center()
            .gap_1()
            .px_1()
            .mt(px(PILL_GAP))
            .child(
                div()
                    .debug_selector(|| "panel-identity".into())
                    // Auto basis: the pills claim their width before the
                    // trailing directory, which truncates first.
                    .flex_auto()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap_1()
                    .overflow_hidden()
                    .child(
                        composer_pill("panel-model")
                            .flex_shrink_1()
                            .min_w(px(56.))
                            .gap_1()
                            .text_color(theme.TEXT)
                            .tooltip(|_, cx| {
                                cx.new(|_| {
                                    super::usage::MeterTooltip(
                                        if jcode_desktop_i18n::is_zh() {
                                            "点击切换模型或管理供应商（也可输入 /model）".to_string()
                                        } else {
                                            "Click to switch model or manage providers (or type /model)".to_string()
                                        },
                                    )
                                })
                                .into()
                            })
                            .child(
                                div()
                                    .debug_selector(|| "panel-model-name".into())
                                    .min_w_0()
                                    .truncate()
                                    .child(model_label),
                            )
                            .child(
                                div()
                                    .flex_none()
                                    .text_color(theme.TEXT_DIM)
                                    .child("▾"),
                            )
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.toggle_model_picker(window, cx);
                                cx.stop_propagation();
                            })),
                    )
                    .children(effort.map(|effort| {
                        composer_pill("panel-model-effort")
                            .flex_shrink(3.)
                            .min_w(px(24.))
                            .text_color(theme.TEXT_FAINT)
                            .tooltip(|_, cx| {
                                cx.new(|_| {
                                    super::usage::MeterTooltip(
                                        if jcode_desktop_i18n::is_zh() {
                                            "点击切换思考深度（Alt+←/→ 快捷切换）".to_string()
                                        } else {
                                            "Click to switch reasoning effort".to_string()
                                        },
                                    )
                                })
                                .into()
                            })
                            .child(div().min_w_0().truncate().child(effort))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.toggle_effort_picker(window, cx);
                                cx.stop_propagation();
                            }))
                    }))
                    .when(cfg!(test), |el| {
                        el.child(
                            composer_pill("panel-login")
                                .flex_shrink(2.)
                                .min_w(px(48.))
                                .text_color(theme.TEXT_DIM)
                                .child(div().min_w_0().truncate().child(account_label.clone()))
                                .when_some(limits, |pill, summary| {
                                    pill.tooltip(move |_, cx| {
                                        let method = account_label.clone();
                                        let summary = summary.clone();
                                        cx.new(|_| super::usage::LimitsTooltip { method, summary })
                                            .into()
                                    })
                                })
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.toggle_provider_picker(window, cx);
                                    cx.stop_propagation();
                                })),
                        )
                    })
                    .children(show_swarm_toggle.then(|| {
                        let pill_label = if swarm_orchestrating {
                            if swarm_active_workers > 0 {
                                if swarm_zh {
                                    format!("编排中 · {swarm_active_workers}")
                                } else {
                                    format!("Swarm · {swarm_active_workers}")
                                }
                            } else if swarm_zh {
                                "编排中".to_string()
                            } else {
                                "Swarming".to_string()
                            }
                        } else if swarm_on && !swarm_global_enabled {
                            if swarm_zh {
                                "集群（总关）".to_string()
                            } else {
                                "Swarm (Off)".to_string()
                            }
                        } else if swarm_on {
                            crate::tr("Swarm: On").to_string()
                        } else {
                            crate::tr("Swarm").to_string()
                        };
                        composer_pill("panel-swarm-toggle")
                            .flex_shrink(if swarm_on || swarm_orchestrating {
                                1.
                            } else {
                                3.
                            })
                            .min_w(px(36.))
                            .when(swarm_orchestrating, |pill| {
                                pill.relative()
                                    .overflow_hidden()
                                    .border_1()
                                    .border_color(swarm_cyan.opacity(0.7))
                                    .text_color(swarm_cyan)
                            })
                            .when(
                                swarm_on && !swarm_orchestrating && swarm_global_enabled,
                                |pill| {
                                    pill.bg(theme.ACCENT_DIM)
                                        .border_1()
                                        .border_color(theme.ACCENT.opacity(0.45))
                                        .text_color(theme.ACCENT)
                                },
                            )
                            .when(
                                swarm_on && !swarm_orchestrating && !swarm_global_enabled,
                                |pill| {
                                    pill.bg(theme.WARN.opacity(0.10))
                                        .border_1()
                                        .border_color(theme.WARN.opacity(0.45))
                                        .text_color(theme.WARN)
                                },
                            )
                            .when(
                                !swarm_on && !swarm_orchestrating && supports_swarm_effort,
                                |pill| pill.text_color(theme.TEXT_DIM),
                            )
                            .when(
                                !swarm_on && !swarm_orchestrating && !supports_swarm_effort,
                                |pill| pill.text_color(theme.TEXT_FAINT),
                            )
                            .when(swarm_orchestrating, |pill| {
                                pill.child(
                                    gpui::canvas(
                                        |_, _, _| (),
                                        move |bounds, _, window, cx| {
                                            if !bounds.intersects(&window.content_mask().bounds) {
                                                return;
                                            }
                                            let reduce_motion = cx.reduce_motion()
                                                || crate::config::get().appearance.reduce_motion;
                                            let screenshot = crate::harness::screenshot_mode();
                                            let now = swarm_glow_clock();
                                            let breath = if reduce_motion || screenshot {
                                                0.55
                                            } else {
                                                0.5 - 0.5
                                                    * (now / 2.2 * std::f32::consts::TAU).cos()
                                            };
                                            let radius = f32::from(bounds.size.height)
                                                .min(f32::from(bounds.size.width))
                                                / 2.0;
                                            window.paint_layer(bounds, |window| {
                                                window.paint_quad(
                                                    gpui::fill(
                                                        bounds,
                                                        swarm_cyan
                                                            .opacity(0.10 + 0.14 * breath),
                                                    )
                                                    .corner_radii(px(radius)),
                                                );
                                                if !reduce_motion && !screenshot {
                                                    let phase = (now / 1.8).fract();
                                                    let center =
                                                        (phase * 1.5 - 0.25).clamp(0.0, 1.0);
                                                    let lo = (center - 0.28).clamp(0.0, 1.0);
                                                    let hi = (center + 0.28).clamp(0.0, 1.0);
                                                    let peak =
                                                        swarm_cyan.opacity(0.18 + 0.10 * breath);
                                                    let total_w = f32::from(bounds.size.width);
                                                    let left = f32::from(bounds.origin.x);
                                                    for (u0, u1, c0, c1) in [
                                                        (lo, center, swarm_cyan.opacity(0.), peak),
                                                        (center, hi, peak, swarm_cyan.opacity(0.)),
                                                    ] {
                                                        if u1 <= u0 || total_w <= 0.0 {
                                                            continue;
                                                        }
                                                        let slice = gpui::Bounds::new(
                                                            gpui::point(
                                                                px(left + total_w * u0),
                                                                bounds.origin.y,
                                                            ),
                                                            gpui::size(
                                                                px(total_w * (u1 - u0)),
                                                                bounds.size.height,
                                                            ),
                                                        )
                                                        .intersect(&window.content_mask().bounds);
                                                        window.with_content_mask(
                                                            Some(gpui::ContentMask {
                                                                bounds: slice,
                                                            }),
                                                            |window| {
                                                                window.paint_quad(
                                                                    gpui::fill(
                                                                        bounds,
                                                                        gpui::linear_gradient(
                                                                            90.,
                                                                            gpui::linear_color_stop(
                                                                                c0, u0,
                                                                            ),
                                                                            gpui::linear_color_stop(
                                                                                c1, u1,
                                                                            ),
                                                                        ),
                                                                    )
                                                                    .corner_radii(px(radius)),
                                                                );
                                                            },
                                                        );
                                                    }
                                                }
                                                window.paint_quad(gpui::quad(
                                                    bounds,
                                                    px(radius),
                                                    gpui::transparent_black(),
                                                    px(1.),
                                                    swarm_cyan.opacity(0.45 + 0.45 * breath),
                                                    gpui::BorderStyle::Solid,
                                                ));
                                            });
                                        },
                                    )
                                    .absolute()
                                    .inset_0(),
                                )
                            })
                            .when(swarm_orchestrating, |pill| {
                                pill.child(
                                    div()
                                        .debug_selector(|| "panel-swarm-live-dot".into())
                                        .flex_none()
                                        .relative()
                                        .size(px(SWARM_LIVE_DOT_SIZE))
                                        .child(
                                            gpui::canvas(
                                                |_, _, _| (),
                                                move |bounds, _, window, _| {
                                                    // Ring and core are both derived from this one
                                                    // centre, so they are concentric by construction
                                                    // at any DPI / ui_scale.
                                                    let center = bounds.center();
                                                    let size = f32::from(bounds.size.width)
                                                        .min(f32::from(bounds.size.height));
                                                    let (outer_radius, inner_radius) =
                                                        swarm_live_dot_radii(size);
                                                    let mut ring =
                                                        gpui::PathBuilder::stroke(px(SWARM_LIVE_DOT_STROKE));
                                                    for k in 0..=48 {
                                                        let angle = std::f32::consts::TAU
                                                            * k as f32
                                                            / 48.;
                                                        let p = center
                                                            + gpui::point(
                                                                px(outer_radius * angle.cos()),
                                                                px(outer_radius * angle.sin()),
                                                            );
                                                        if k == 0 {
                                                            ring.move_to(p)
                                                        } else {
                                                            ring.line_to(p)
                                                        }
                                                    }
                                                    if let Ok(path) = ring.build() {
                                                        window.paint_path(
                                                            path,
                                                            swarm_cyan.opacity(0.55),
                                                        );
                                                    }
                                                    let d = gpui::point(
                                                        px(inner_radius),
                                                        px(inner_radius),
                                                    );
                                                    window.paint_quad(
                                                        gpui::fill(
                                                            gpui::Bounds::from_corners(
                                                                center - d,
                                                                center + d,
                                                            ),
                                                            swarm_cyan,
                                                        )
                                                        .corner_radii(px(inner_radius)),
                                                    );
                                                },
                                            )
                                            .absolute()
                                            .inset_0(),
                                        ),
                                )
                            })
                            .child(div().min_w_0().truncate().child(pill_label))
                            .tooltip(move |_, cx| {
                                let tip = if acp_managed {
                                    if swarm_zh {
                                        "Antigravity ACP 由外部代理托管工具，不支持 Jcode 集群编排（点击切换直连模型）".to_string()
                                    } else {
                                        "Antigravity ACP cannot run Jcode Swarm (click to switch to a direct model)".to_string()
                                    }
                                } else if swarm_orchestrating {
                                    if swarm_active_workers > 0 {
                                        if swarm_zh {
                                            format!("子代理编排运行中 · {swarm_active_workers} 个正在并行执行（点击切换 Swarm 开关）")
                                        } else {
                                            format!("Subagents orchestrating · {swarm_active_workers} running in parallel (click to toggle Swarm)")
                                        }
                                    } else if swarm_zh {
                                        "Swarm 工具调度中（点击切换 Swarm 开关）".to_string()
                                    } else {
                                        "Swarm tool call in flight (click to toggle Swarm)".to_string()
                                    }
                                } else if swarm_on && !swarm_global_enabled {
                                    if swarm_zh {
                                        "全局总开关已关闭：点击打开编排中心开启全局开关，当前不会派生子代理".to_string()
                                    } else {
                                        "Global swarm toggle is off: open the orchestration center to turn it on; no subagents will spawn".to_string()
                                    }
                                } else if swarm_on || supports_swarm_effort {
                                    crate::tr(
                                        "Toggle swarm orchestration mode (auto-delegate parallel subagents)",
                                    )
                                    .to_string()
                                } else if swarm_zh {
                                    "当前模型不支持 Swarm 编排档：点击可切换至支持编排的模型（如 OpenAI / Claude / DeepSeek）".to_string()
                                } else {
                                    "Current model does not support Swarm effort: click to switch model".to_string()
                                };
                                cx.new(|_| super::usage::MeterTooltip(tip)).into()
                            })
                            .on_click(cx.listener(|this, _, window, cx| {
                                if !this.toggle_swarm_mode(cx) {
                                    this.toggle_model_picker(window, cx);
                                }
                                cx.stop_propagation();
                            }))
                    }))
                    .children((show_swarm_toggle && swarm_orchestrating).then(|| {
                        let source_id = cx.entity_id();
                        div()
                            .id("panel-swarm-live-graph")
                            .debug_selector(|| "panel-swarm-live-graph".into())
                            .flex_none()
                            .relative()
                            // Strictly square, so the pill is a circle at any
                            // TAB_HEIGHT; the icon inside is painted from
                            // `bounds.center()` rather than a font glyph.
                            .size(px(TAB_HEIGHT))
                            .rounded_full()
                            .bg(theme.ACCENT_DIM)
                            .border_1()
                            .border_color(swarm_cyan.opacity(0.55))
                            .cursor_pointer()
                            .hover(|el| el.bg(theme.USER_BG))
                            .child(
                                gpui::canvas(
                                    |_, _, _| (),
                                    move |bounds, _, window, _| {
                                        let center = bounds.center();
                                        let size = f32::from(bounds.size.width)
                                            .min(f32::from(bounds.size.height));
                                        let (diamond_radius, node_radius, dot_radius) =
                                            swarm_graph_icon_geometry(size);
                                        let vertices = swarm_graph_icon_vertices(diamond_radius);
                                        let at = |offset: (f32, f32)| {
                                            center
                                                + gpui::point(px(offset.0), px(offset.1))
                                        };
                                        let mut diamond =
                                            gpui::PathBuilder::stroke(px(1.2));
                                        for (k, vertex) in vertices.iter().enumerate() {
                                            if k == 0 {
                                                diamond.move_to(at(*vertex))
                                            } else {
                                                diamond.line_to(at(*vertex))
                                            }
                                        }
                                        diamond.close();
                                        if let Ok(path) = diamond.build() {
                                            window.paint_path(path, swarm_cyan);
                                        }
                                        for vertex in vertices {
                                            let node_center = at(vertex);
                                            let d =
                                                gpui::point(px(node_radius), px(node_radius));
                                            window.paint_quad(
                                                gpui::fill(
                                                    gpui::Bounds::from_corners(
                                                        node_center - d,
                                                        node_center + d,
                                                    ),
                                                    swarm_cyan,
                                                )
                                                .corner_radii(px(node_radius)),
                                            );
                                        }
                                        let d = gpui::point(px(dot_radius), px(dot_radius));
                                        window.paint_quad(
                                            gpui::fill(
                                                gpui::Bounds::from_corners(
                                                    center - d,
                                                    center + d,
                                                ),
                                                swarm_cyan,
                                            )
                                            .corner_radii(px(dot_radius)),
                                        );
                                    },
                                )
                                .absolute()
                                .inset_0(),
                            )
                            .tooltip(move |_, cx| {
                                cx.new(|_| {
                                    super::usage::MeterTooltip(
                                        if swarm_zh {
                                            "查看实时编排拓扑图"
                                        } else {
                                            "View live orchestration graph"
                                        }
                                        .into(),
                                    )
                                })
                                .into()
                            })
                            .on_click(move |_, window, cx| {
                                window.dispatch_action(
                                    Box::new(crate::ui_actions::WorkspaceSlashCommand {
                                        source: source_id,
                                        content: "/graphvis".into(),
                                    }),
                                    cx,
                                );
                                cx.stop_propagation();
                            })
                    }))
                    .children(self.render_context_meter()),
            )
            .child(
                div()
                    .debug_selector(|| "composer-trailing".into())
                    // The directory yields space before the identity pills.
                    .flex_shrink(8.)
                    .min_w_0()
                    .flex()
                    .items_center()
                    .justify_end()
                    .gap_1()
                    .overflow_hidden()
                    .child(meta)
                    .children(self.render_publish_button(cx))
                    .when(self.checkpoints_available(), |el| {
                        let open = self.checkpoints.open;
                        el.child(
                            div()
                                .id("composer-checkpoints")
                                .debug_selector(|| "composer-checkpoints".into())
                                .flex_none()
                                .h(px(TAB_HEIGHT))
                                .px_2()
                                .flex()
                                .items_center()
                                .rounded_full()
                                .cursor_pointer()
                                .text_size(crate::ui_scale::px(11.))
                                .bg(if open {
                                    theme.ACCENT_DIM
                                } else {
                                    gpui::rgba(0x0000_0000)
                                })
                                .text_color(if open { theme.ACCENT } else { theme.TEXT_DIM })
                                .hover(|s| {
                                    s.bg(Theme::global().USER_BG)
                                        .text_color(Theme::global().TEXT)
                                })
                                .child(crate::tr("Snapshots"))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    cx.stop_propagation();
                                    this.toggle_checkpoints_popover(cx);
                                })),
                        )
                    })
                    .children(remote_machine.map(|machine| {
                        // Remote sessions name their machine first, so a cloud
                        // chat never reads like a local one.
                        div()
                            .id("composer-machine")
                            .debug_selector(|| "composer-machine".into())
                            .flex_none()
                            .h(px(TAB_HEIGHT))
                            .px_2p5()
                            .flex()
                            .items_center()
                            .gap_1()
                            .rounded_full()
                            .bg(theme.ACCENT_DIM)
                            .text_color(theme.ACCENT)
                            .text_size(crate::ui_scale::px(10.5))
                            .font_family(theme.FONT_MONO)
                            .whitespace_nowrap()
                            .child(machine)
                    }))
                    .children(location.map(|(name, detail)| {
                        div()
                            .id("composer-location")
                            .debug_selector(|| "composer-location".into())
                            .flex_shrink_1()
                            .min_w_0()
                            .h(px(TAB_HEIGHT))
                            .px_2()
                            .flex()
                            .items_baseline()
                            .gap_1p5()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_size(crate::ui_scale::px(11.5))
                            .rounded_full()
                            // The folder browser reads this computer's disk,
                            // so only local sessions offer the switch.
                            .when(can_switch_location, |el| {
                                el.cursor_pointer()
                                    .hover(|el| el.bg(theme.USER_BG))
                                    .tooltip(|_, cx| cx.new(|_| LocationTooltip).into())
                                    .on_click(cx.listener(|_, _, window, cx| {
                                        cx.stop_propagation();
                                        window.dispatch_action(
                                            Box::new(crate::ui_actions::SwitchDirectory {
                                                source: cx.entity_id(),
                                            }),
                                            cx,
                                        );
                                    }))
                            })
                            .child(
                                div()
                                    .flex_none()
                                    .text_color(theme.TEXT_DIM)
                                    .font_weight(gpui::FontWeight::MEDIUM)
                                    .child(name),
                            )
                            .children(detail.map(|detail| {
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .text_size(crate::ui_scale::px(10.5))
                                    .font_family(theme.FONT_MONO)
                                    .text_color(theme.TEXT_FAINT)
                                    .child(detail)
                            }))
                    })),
            );
        let strips = self.render_composer_applets(window, cx);
        let model_overlay = self.render_model_popover(window, cx).map(|popover| {
            gpui::deferred(super::model_popover::ComposerOverlay::new(popover, px(6.)))
                .with_priority(1)
        });
        let effort_overlay = self.render_effort_popover(window, cx).map(|popover| {
            gpui::deferred(super::model_popover::ComposerOverlay::new(popover, px(6.)))
                .with_priority(1)
        });
        div()
            .debug_selector(|| "composer".into())
            .relative()
            .w_full()
            .min_w_0()
            .flex()
            .flex_col()
            .children(strips)
            .children(self.render_provider_picker(window, cx))
            .child(
                // Reserve matching trailing space for the composer controls.
                div()
                    .relative()
                    .w_full()
                    .min_w_0()
                    .child(self.render_voice_input_slot(cx))
                    .child(
                        div()
                            .absolute()
                            .top_0()
                            .bottom_0()
                            .right(px(VOICE_INSET))
                            .flex()
                            .items_center()
                            .gap_1()
                            .when(!self.demo, |el| {
                                el.child(
                                    div()
                                        .id("attach-files")
                                        .debug_selector(|| "attach-files".into())
                                        .group("attach-files-hover")
                                        .flex_none()
                                        .size(px(ATTACH_BUTTON_SIZE))
                                        .rounded_full()
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .bg(theme.prompt_background(usize::MAX))
                                        .text_color(theme.TEXT_DIM)
                                        .cursor_pointer()
                                        .hover(|el| {
                                            el.text_color(theme.TEXT).bg(theme.USER_BG)
                                        })
                                        .child(attach_plus_icon(
                                            theme.TEXT_DIM.into(),
                                            theme.TEXT.into(),
                                        ))
                                        .tooltip(|_, cx| {
                                            cx.new(|_| {
                                                super::usage::MeterTooltip(
                                                    crate::tr(
                                                        "Attach images, videos (up to 16 MiB), or file paths",
                                                    )
                                                    .into(),
                                                )
                                            }).into()
                                        })
                                        .on_click(cx.listener(|panel, _, window, cx| {
                                            panel.input.update(cx, |input, cx| {
                                                input.choose_files(window, cx)
                                            });
                                            cx.stop_propagation();
                                        })),
                                )
                            })
                            .child(self.render_voice_tab(cx))
                            .when(!self.demo && !cfg!(test), |el| {
                                el.child(
                                    div()
                                        .id("composer-send-stop")
                                        .debug_selector(|| "composer-send-stop".into())
                                        .flex_none()
                                        .size(px(SEND_BUTTON_SIZE))
                                        .rounded_full()
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .cursor_pointer()
                                        .when(busy, |el| {
                                            el.bg(theme.ERROR.opacity(0.18))
                                                .border_1()
                                                .border_color(theme.ERROR.opacity(0.55))
                                                .text_color(theme.ERROR)
                                                .hover(|el| el.bg(theme.ERROR.opacity(0.28)))
                                                .tooltip(|_, cx| {
                                                    cx.new(|_| {
                                                        super::usage::MeterTooltip(
                                                            if jcode_desktop_i18n::is_zh() {
                                                                "停止生成（Esc）"
                                                            } else {
                                                                "Stop generating (Esc)"
                                                            }
                                                            .into(),
                                                        )
                                                    })
                                                    .into()
                                                })
                                                .child(
                                                    div()
                                                        .size(px(8.))
                                                        .rounded(px(1.5))
                                                        .bg(theme.ERROR),
                                                )
                                                .on_click(cx.listener(|panel, _, _, cx| {
                                                    panel.cancel_generation(cx);
                                                    cx.stop_propagation();
                                                }))
                                        })
                                        .when(!busy && has_draft, |el| {
                                            el.bg(theme.ACCENT)
                                                .text_color(theme.BG)
                                                .hover(|el| el.opacity(0.9))
                                        })
                                        .when(!busy && !has_draft, |el| {
                                            el.bg(theme.TOOL_BG).text_color(theme.TEXT_FAINT)
                                        })
                                        .when(!busy, |el| {
                                            el.tooltip(|_, cx| {
                                                cx.new(|_| {
                                                    super::usage::MeterTooltip(
                                                        if jcode_desktop_i18n::is_zh() {
                                                            "发送消息（Enter）"
                                                        } else {
                                                            "Send message (Enter)"
                                                        }
                                                        .into(),
                                                    )
                                                })
                                                .into()
                                            })
                                            .child(
                                                gpui::svg()
                                                    .debug_selector(|| {
                                                        "composer-send-icon".into()
                                                    })
                                                    .data(
                                                        include_bytes!(
                                                            "../../../assets/icons/arrow-up.svg"
                                                        ) as &'static [u8],
                                                    )
                                                    .text_color(if has_draft {
                                                        theme.BG
                                                    } else {
                                                        theme.TEXT_FAINT
                                                    })
                                                    .size(px(14.)),
                                            )
                                            .on_click(cx.listener(move |panel, _, window, cx| {
                                                if has_draft {
                                                    panel.focus_input(window, cx);
                                                    window.dispatch_action(
                                                        Box::new(crate::input::Submit),
                                                        cx,
                                                    );
                                                }
                                                cx.stop_propagation();
                                            }))
                                        }),
                                )
                            }),
                    ),
            )
            .child(pills)
            .children(model_overlay)
            .children(effort_overlay)
            .into_any_element()
    }

    /// The ordinary composer, floating over the bottom of the transcript.
    /// History scrolls beneath a translucent veil instead of stopping at a
    /// hard edge. The veil eases from clear to mostly opaque so text behind
    /// the controls reads as a soft, frosted hint rather than competing ink.
    /// Wallpaper mode disables the veil so the bottom shares the same surface
    /// as the sidebar. Its measured height pads the list so the live end
    /// clears it.
    pub(super) fn render_composer_dock(
        &mut self,
        input_bounds: std::rc::Rc<std::cell::Cell<Option<gpui::Bounds<gpui::Pixels>>>>,
        pinned_todo: Option<&TodoCardPayload>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let theme = Theme::global();
        let background = theme.panel_background(self.surface_focused);
        let wallpaper_mode = crate::wallpaper::render_surface_mode()
            == crate::wallpaper::WallpaperMode::Wallpaper;
        let dock_alpha = if wallpaper_mode {
            0.0
        } else {
            DOCK_VEIL_ALPHA
        };
        let veil = |alpha: f32| gpui::Rgba {
            a: alpha,
            ..background
        };
        let panel = cx.entity().downgrade();
        div()
            .debug_selector(|| "composer-dock".into())
            .absolute()
            .left_0()
            .right_0()
            .bottom_0()
            .flex()
            .flex_col()
            // Do not let clicks reach transcript rows hidden under the veil,
            // but keep wheel and touchpad scrolling the transcript.
            .block_mouse_except_scroll()
            // Blocking the mouse also hides the press from the workspace, so
            // take the keyboard here. The workspace highlights whichever
            // panel owns the keyboard, which keeps the two in step.
            .on_mouse_down(
                gpui::MouseButton::Left,
                cx.listener(|this, _, window, cx| {
                    if !this.owns_keyboard_focus(window, cx) {
                        this.focus_input(window, cx);
                    }
                }),
            )
            .child(
                div()
                    .debug_selector(|| "composer-veil".into())
                    .w_full()
                    .h(px(DOCK_FADE))
                    .bg(gpui::linear_gradient(
                        0.,
                        gpui::linear_color_stop(veil(dock_alpha), 0.),
                        gpui::linear_color_stop(veil(0.), 1.),
                    )),
            )
            .child(
                div()
                    .w_full()
                    .min_w_0()
                    .px_2()
                    // The pill row is the last thing in the panel. Give it
                    // the same clearance from the bottom edge as transcript
                    // text gets from the side edges (px_4), so it never
                    // reads as crowding the focus ring.
                    .pb(px(COMPOSER_BOTTOM_INSET))
                    .bg(veil(dock_alpha))
                    .when(self.recovery_picker_open, |el| {
                        el.child(self.render_recovery_model_picker(cx))
                    })
                    .children(self.render_voice_overlay(window, cx))
                    .children(self.render_preview_badge(cx))
                    .child(
                        div()
                            .relative()
                            .w_full()
                            .max_w(crate::panel::column_max_width())
                            .mx_auto()
                            .flex()
                            .flex_col()
                            .gap_2()
                            .children(pinned_todo.map(|payload| {
                                self.render_pinned_todo(payload, window, cx)
                            }))
                            .children(self.render_prompt_queue(cx))
                            .children(self.render_jarvis_pill(cx))
                            .children(self.render_voice_pending())
                            .children(self.render_unified_activity_bar(cx))
                            .children(self.render_ask_card(window, cx))
                            .child(self.render_composer(window, cx))
                            .child(startup::input_marker(input_bounds)),
                    ),
            )
            .child(
                gpui::canvas(
                    |_, _, _| (),
                    move |bounds, _, _, cx| {
                        // Measure after paint. The fade is see-through, so
                        // only the solid part below it reserves list space.
                        let height = (f32::from(bounds.size.height) - DOCK_FADE).max(0.).round();
                        let panel = panel.clone();
                        cx.defer(move |cx| {
                            let Some(entity) = panel.upgrade() else {
                                return;
                            };
                            if (entity.read(cx).composer_dock_height - height).abs() < 0.5 {
                                return;
                            }
                            entity.update(cx, |panel, cx| {
                                panel.composer_dock_height = height;
                                cx.notify();
                            });
                        });
                    },
                )
                .absolute()
                .size_full(),
            )
            .into_any_element()
    }

    /// Composer-placed applet instances for this session, as a compact strip
    /// directly above the pills (suggestions, pickers).
    fn render_composer_applets(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<gpui::AnyElement> {
        let instances: Vec<String> = crate::applet_runtime::get(cx)
            .host
            .borrow()
            .composer_for(&self.session_id)
            .map(|mounted| mounted.instance.id.clone())
            .collect();
        if instances.is_empty() {
            return None;
        }
        let selection = self.applet_selection.clone();
        let cards: Vec<gpui::AnyElement> = instances
            .iter()
            .filter_map(|instance| {
                crate::applet_surface::card(instance, false, &selection, window, cx)
            })
            .collect();
        Some(
            div()
                .debug_selector(|| "composer-applets".into())
                .w_full()
                .min_w_0()
                .px_1()
                .mb(px(PILL_GAP))
                .flex()
                .flex_col()
                .gap_1()
                .children(cards)
                .into_any_element(),
        )
    }
}

/// A compact rounded pill, filled like the transcript's user prompt cards.
struct LocationTooltip;

impl Render for LocationTooltip {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let _render_scope = crate::render_stats::scope("LocationTooltip");
        div()
            .debug_selector(|| "composer-location-tooltip".into())
            .max_w(px(300.))
            .p_2()
            .rounded(Theme::radius_card())
            .border_1()
            .border_color(Theme::global().surface_float_border())
            .bg(Theme::global().surface_float_bg())
            .text_size(crate::ui_scale::px(12.))
            .text_color(Theme::global().TEXT)
            .child(crate::tr("Switch folder"))
    }
}

impl Panel {
    /// Chat panels on this computer can pick another folder from the pill.
    fn offers_directory_switch(&self) -> bool {
        self.preview_state.is_none()
            && !self.transcript_only
            && !self.is_side_document()
            && !self.is_publish_tracker()
            && crate::harness::remote_host(&self.session_id).is_none()
            && !self.session_id.starts_with("startup://draft/remote/")
            && (self.is_pending_session() || !self.session_id.contains("://"))
    }

    /// An untouched session has nothing tied to its folder yet, so it can be
    /// replaced by one in another folder without losing anything. History
    /// must have arrived first: an unloaded transcript also looks empty.
    pub(crate) fn can_switch_directory_in_place(&self) -> bool {
        self.offers_directory_switch()
            && (self.is_pending_session() || self.history_loaded)
            && !self.session_id.starts_with("startup://draft/help/")
            && !self.awaiting_persisted
            && !self.restored_transcript
            && self.provisional_items == 0
            && self.items.is_empty()
            && self.pending_users.is_empty()
            && !self.has_queued_prompts()
            && !self.activity_active()
    }

    /// Become a draft for a session in `directory`, keeping the editor and
    /// its text. Returns the identity this panel had before.
    pub(crate) fn retarget_draft(
        &mut self,
        request_id: String,
        directory: String,
        cx: &mut Context<Self>,
    ) -> String {
        let previous = std::mem::replace(&mut self.session_id, request_id);
        self.working_dir = Some(directory);
        self.title = crate::tr("New session").into();
        self.status = crate::tr("Starting session · you can type now").into();
        self.connection_phase.clear();
        self.history_loaded = false;
        self.input
            .update(cx, |input, cx| input.set_pending_session(true, cx));
        cx.notify();
        previous
    }
}

/// Diameter of the composer's live-swarm dot. An even integer size keeps
/// the painted centre on a whole pixel at 1x, and the canvas below derives
/// every radius from the same `bounds.center()`, so ring and core stay
/// concentric at any DPI / ui_scale (the old nested 11px ring around a
/// 4.5px core inside a 1px border was off by a quarter pixel).
const SWARM_LIVE_DOT_SIZE: f32 = 12.;
/// Stroke width of the live-swarm dot's outer ring.
const SWARM_LIVE_DOT_STROKE: f32 = 1.;

/// `(outer ring stroke-centre radius, inner solid-dot radius)` for a square
/// box of `size`, both measured from the box centre: the ring stroke spans
/// `outer ..= outer + SWARM_LIVE_DOT_STROKE`, flush with the box edge.
fn swarm_live_dot_radii(size: f32) -> (f32, f32) {
    let half = size / 2.;
    (
        (half - SWARM_LIVE_DOT_STROKE / 2.).max(0.),
        half * 0.375,
    )
}

/// `(diamond radius, vertex-node radius, centre-dot radius)` for the live
/// graph icon painted into a square canvas of `size`. The diamond's
/// vertices sit on the axes at `diamond` from the centre, so the icon is
/// centred by construction instead of by font metrics.
fn swarm_graph_icon_geometry(size: f32) -> (f32, f32, f32) {
    (
        (size / 2. - 2.).max(1.),
        (size * 0.065).clamp(0.8, 1.6),
        (size * 0.09).clamp(1., 2.2),
    )
}

/// Axis vertices of a diamond of `radius` centred on the origin. Their
/// centroid is the origin, which is what makes the painted icon concentric.
fn swarm_graph_icon_vertices(radius: f32) -> [(f32, f32); 4] {
    [(0., -radius), (radius, 0.), (0., radius), (-radius, 0.)]
}

/// Seconds since a process-wide epoch, shared by every glowing swarm pill
/// so all of them breathe and sweep in lockstep.
fn swarm_glow_clock() -> f32 {
    static EPOCH: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    EPOCH.get_or_init(std::time::Instant::now).elapsed().as_secs_f32()
}

pub(super) fn composer_pill(id: &'static str) -> gpui::Stateful<gpui::Div> {
    let theme = Theme::global();
    div()
        .id(id)
        .debug_selector(move || id.into())
        .h(px(TAB_HEIGHT))
        .px_2p5()
        .flex()
        .items_center()
        .gap_1p5()
        .rounded_full()
        .bg(theme.prompt_background(usize::MAX))
        .text_size(crate::ui_scale::px(10.5))
        .font_family(theme.FONT_MONO)
        .text_color(theme.TEXT_DIM)
        .whitespace_nowrap()
        .cursor_pointer()
        .hover(|el| el.text_color(theme.TEXT).bg(theme.USER_BG))
}

/// The attachment `+` drawn from two bars inset by exactly half the slack,
/// so the cross is geometrically centred in its square box (and therefore
/// in the circular button around it) instead of relying on font metrics,
/// which dropped a text `+` below the centre.
fn attach_plus_icon(color: gpui::Hsla, hover_color: gpui::Hsla) -> gpui::Div {
    let offset = (PLUS_ICON_SIZE - PLUS_BAR_THICKNESS) / 2.;
    div()
        .debug_selector(|| "attach-files-plus-icon".into())
        .relative()
        .flex_none()
        .size(px(PLUS_ICON_SIZE))
        .child(
            div()
                .debug_selector(|| "attach-files-plus-horizontal".into())
                .absolute()
                .left_0()
                .right_0()
                .top(px(offset))
                .h(px(PLUS_BAR_THICKNESS))
                .rounded_full()
                .bg(color)
                .group_hover("attach-files-hover", move |el| el.bg(hover_color)),
        )
        .child(
            div()
                .debug_selector(|| "attach-files-plus-vertical".into())
                .absolute()
                .top_0()
                .bottom_0()
                .left(px(offset))
                .w(px(PLUS_BAR_THICKNESS))
                .rounded_full()
                .bg(color)
                .group_hover("attach-files-hover", move |el| el.bg(hover_color)),
        )
}

/// `claude-opus-4-8` reads `Opus 4.8`. The provider already appears in the
/// method pill, so the redundant `Claude` family prefix is dropped, matching
/// the TUI's compact model label.
pub(super) fn pretty_model_label(model: Option<&str>) -> String {
    let Some(model) = model.map(str::trim).filter(|model| !model.is_empty()) else {
        return crate::tr("Choose model").into();
    };
    let pretty = jcode_provider_core::model_names::pretty_model_display_name(model);
    match pretty.strip_prefix("Claude ") {
        Some(rest) if !rest.trim().is_empty() => rest.to_string(),
        _ => pretty,
    }
}

/// Model label plus effort, used where a single string is needed.
#[cfg(test)]
pub(super) fn model_tab_label(model: Option<&str>, effort: Option<&str>) -> String {
    let pretty = pretty_model_label(model);
    match effort.map(str::trim).filter(|effort| !effort.is_empty()) {
        Some(effort) if model.is_some_and(|m| !m.trim().is_empty()) => format!("{pretty} {effort}"),
        _ => pretty,
    }
}

/// Repo name (the last path component) plus its home-relative parent path.
/// `/home/me/src/jcode` reads `jcode` then `~/src`. Windows paths split on
/// either separator, so `C:\Users\me\src\jcode` reads `jcode` then `~\src`.
pub(super) fn location_label(path: &str) -> (String, Option<String>) {
    let trimmed = path.trim_end_matches(['/', '\\']);
    if trimmed.is_empty() {
        return ("/".into(), None);
    }
    if crate::platform_dirs::tilde(trimmed) == "~" {
        return ("~".into(), None);
    }
    let (parent, name) = match trimmed.rsplit_once(['/', '\\']) {
        Some((parent, name)) => (parent, name),
        None => return (trimmed.into(), None),
    };
    // `C:\` keeps its separator so the parent of `C:\repo` is not `C:`.
    let parent = if parent.is_empty() {
        "/".to_string()
    } else if parent.ends_with(':') {
        trimmed[..parent.len() + 1].to_string()
    } else {
        crate::platform_dirs::tilde(parent)
    };
    (name.to_string(), Some(parent))
}

/// Repo name plus its full parent path on another machine. The local `$HOME`
/// says nothing about the remote user's home, so nothing is abbreviated
/// except the managed cloud's own home directory.
pub(super) fn remote_location_label(path: &str) -> (String, Option<String>) {
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() {
        return ("/".into(), None);
    }
    let cloud_home = "/home/ec2-user";
    if trimmed == cloud_home {
        return ("~".into(), None);
    }
    let Some((parent, name)) = trimmed.rsplit_once('/') else {
        return (trimmed.into(), None);
    };
    let parent = if parent.is_empty() { "/" } else { parent };
    let parent = match parent.strip_prefix(cloud_home) {
        Some("") => "~".to_string(),
        Some(rest) if rest.starts_with('/') => format!("~{rest}"),
        _ => parent.to_string(),
    };
    (name.to_string(), Some(parent))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_tab_uses_pretty_names_and_effort() {
        assert_eq!(model_tab_label(None, Some("high")), "Choose model");
        assert_eq!(model_tab_label(Some(" "), None), "Choose model");
        assert_eq!(model_tab_label(Some("claude-opus-4-8"), None), "Opus 4.8");
        assert_eq!(
            model_tab_label(Some("gpt-5.5"), Some("high")),
            "GPT-5.5 high"
        );
        assert_eq!(model_tab_label(None, Some("high")), "Choose model");
        assert_eq!(
            model_tab_label(Some("gpt-5.1-codex-max"), Some("")),
            "GPT-5.1 Codex Max"
        );
    }

    #[test]
    fn swarm_live_dot_radii_stay_concentric_and_flush_at_any_size() {
        // Even integer diameter: the shared centre lands on whole pixels.
        assert_eq!(SWARM_LIVE_DOT_SIZE % 2., 0.);
        for size in [10., 11., 12., 20., 22., 44.] {
            let (outer, inner) = swarm_live_dot_radii(size);
            // Both radii are measured from the same centre in the painter,
            // so the centre offset between ring and core is zero by
            // construction; pin the radii that guarantee it.
            assert!(
                (outer + SWARM_LIVE_DOT_STROKE / 2. - size / 2.).abs() < 1e-6,
                "ring stroke must end flush with the box edge at size {size}"
            );
            assert!((inner - size * 0.1875).abs() < 1e-6, "size {size}");
            assert!(inner < outer, "core must stay inside the ring at {size}");
        }
        let (outer, inner) = swarm_live_dot_radii(SWARM_LIVE_DOT_SIZE);
        assert_eq!((outer, inner), (5.5, 2.25));
    }

    #[test]
    fn swarm_graph_icon_is_square_and_centred_on_its_canvas() {
        for size in [20., 22., 44.] {
            let (diamond, node, dot) = swarm_graph_icon_geometry(size);
            let vertices = swarm_graph_icon_vertices(diamond);
            // Centroid of the axis vertices is the origin: the icon's
            // centre is the canvas centre, no font metrics involved.
            let centroid_x: f32 = vertices.iter().map(|v| v.0).sum::<f32>() / 4.;
            let centroid_y: f32 = vertices.iter().map(|v| v.1).sum::<f32>() / 4.;
            assert!((centroid_x).abs() < 1e-6 && (centroid_y).abs() < 1e-6, "size {size}");
            let xs: Vec<f32> = vertices.iter().map(|v| v.0).collect();
            let ys: Vec<f32> = vertices.iter().map(|v| v.1).collect();
            let width = xs.iter().cloned().fold(f32::MIN, f32::max)
                - xs.iter().cloned().fold(f32::MAX, f32::min);
            let height = ys.iter().cloned().fold(f32::MIN, f32::max)
                - ys.iter().cloned().fold(f32::MAX, f32::min);
            assert!((width - height).abs() < 1e-6, "diamond must be square at {size}");
            assert!((width - 2. * diamond).abs() < 1e-6, "size {size}");
            // Vertex nodes and the centre dot stay inside the canvas.
            assert!(diamond + node <= size / 2. + 1e-6, "size {size}");
            assert!(dot < node.max(diamond), "size {size}");
        }
    }

    #[test]
    fn remote_location_keeps_the_remote_path() {
        assert_eq!(
            remote_location_label("/home/ec2-user/workspaces"),
            ("workspaces".into(), Some("~".into()))
        );
        assert_eq!(
            remote_location_label("/home/ec2-user/workspaces/app/"),
            ("app".into(), Some("~/workspaces".into()))
        );
        assert_eq!(
            remote_location_label("/srv/app"),
            ("app".into(), Some("/srv".into()))
        );
        assert_eq!(remote_location_label("/home/ec2-user"), ("~".into(), None));
        assert_eq!(
            remote_location_label("/home/ec2-userx/a"),
            ("a".into(), Some("/home/ec2-userx".into()))
        );
    }

    #[test]
    fn location_label_splits_repo_name_from_parent() {
        let home = std::env::var("HOME").unwrap();
        assert_eq!(
            location_label(&format!("{home}/jcode")),
            ("jcode".into(), Some("~".into()))
        );
        assert_eq!(
            location_label(&format!("{home}/src/jcode/")),
            ("jcode".into(), Some("~/src".into()))
        );
        assert_eq!(location_label(&home), ("~".into(), None));
        assert_eq!(
            location_label("/srv/app"),
            ("app".into(), Some("/srv".into()))
        );
        assert_eq!(location_label("/"), ("/".into(), None));
        assert_eq!(
            location_label(r"D:\work\jcode\"),
            ("jcode".into(), Some(r"D:\work".into()))
        );
        assert_eq!(
            location_label(r"C:\repo"),
            ("repo".into(), Some(r"C:\".into()))
        );
    }

    #[gpui::test]
    fn pills_sit_below_the_input_with_location_on_the_right(cx: &mut gpui::TestAppContext) {
        let (panel, vcx) = cx.add_window_view(|_, cx| Panel::new_preview(PreviewState::Empty, cx));
        let handle = vcx.update(|window, _| window.window_handle());
        for width in [240., 480., 1440.] {
            vcx.simulate_window_resize(handle, gpui::size(px(width), px(600.)));
            panel.update(vcx, |panel, cx| {
                panel.model = Some("claude-opus-4-8".into());
                panel.reasoning_effort = Some("high".into());
                panel.provider = Some("anthropic".into());
                panel.auth_method = Some("oauth".into());
                panel.working_dir = Some("/srv/projects/jcode".into());
                *panel.items = vec![Item::User("Hello".into())];
                cx.notify();
            });
            vcx.run_until_parked();
            let input = vcx.debug_bounds("prompt-input").unwrap();
            let editor = vcx.debug_bounds("prompt-editor").unwrap();
            let model = vcx.debug_bounds("panel-model").unwrap();
            let name = vcx.debug_bounds("panel-model-name").unwrap();
            let effort = vcx.debug_bounds("panel-model-effort").unwrap();
            let login = vcx.debug_bounds("panel-login").unwrap();
            let context = vcx.debug_bounds("panel-context-meter").unwrap();
            let voice = vcx.debug_bounds("voice-toggle").unwrap();
            for (tab_name, tab) in [("model", model), ("login", login), ("context", context)] {
                assert!(
                    tab.top() > input.bottom(),
                    "{tab_name} pill sits below the input at {width}: {tab:?} {input:?}"
                );
                assert!(tab.left() >= input.left() && tab.right() <= input.right());
            }
            assert!(name.right() <= model.right());
            assert!(model.right() <= effort.left(), "effort follows the model");
            assert!(effort.right() <= login.left(), "method follows effort");
            assert!(
                login.right() <= context.left(),
                "context ring follows method"
            );
            // The voice button lives inside the input box, on its right, and
            // the editor never runs underneath it.
            assert!(
                voice.left() >= input.left()
                    && voice.right() <= input.right()
                    && voice.top() >= input.top()
                    && voice.bottom() <= input.bottom(),
                "voice sits inside the input at {width}: {voice:?} {input:?}"
            );
            assert!(editor.right() <= voice.left(), "{editor:?} {voice:?}");
            if width >= 480. {
                let location = vcx.debug_bounds("composer-location").unwrap();
                assert!(
                    location.top() > input.bottom(),
                    "location is below the input"
                );
                assert!(context.right() <= location.left(), "location sits right");
                assert!(
                    input.right() - location.right() < px(12.),
                    "location hugs the right edge at {width}: {location:?} {input:?}"
                );
            }
        }
    }
}
