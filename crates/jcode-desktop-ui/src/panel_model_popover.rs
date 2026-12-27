//! Floating composer model and reasoning-effort selectors.
//!
//! These popovers float above the composer without touching the draft text.
//! They use a self-contained out-of-flow element that positions them in the
//! same frame as the composer, mirroring the prompt input's suggestion popup.
use super::*;
use crate::input::model_menu;
use gpui::{
    AnyElement, AvailableSpace, Bounds, Element, ElementId, GlobalElementId, InspectorElementId,
    LayoutId, MouseButton, Pixels, Point, Position, Size, Style, size,
};

const EDGE: f32 = 8.;
/// One-pixel borders plus compact padding around the popover card.
const CHROME: f32 = 10.;
/// Room for a search field, a provider bar, and about three rows.
const MIN_ABOVE: f32 = 200.;

pub(crate) struct ModelPopoverState {
    pub(crate) search: Entity<PromptInput>,
    /// `None` shows every provider; `Some` filters to that provider key.
    pub(crate) selected_provider: Option<String>,
    pub(crate) scroll: ScrollHandle,
    pub(crate) focus_pending: bool,
}

/// Outcome of a settled real model-list reload, shown beside the refresh pill
/// until it expires.
#[derive(Clone)]
pub(crate) struct ModelsRefreshNotice {
    pub(crate) text: String,
    pub(crate) ok: bool,
    pub(crate) at: Instant,
}

impl ModelsRefreshNotice {
    /// The notice fades on its own: renderers treat anything older as absent,
    /// so no timer needs to chase the panel down.
    pub(crate) fn fresh(&self) -> bool {
        self.at.elapsed() <= Duration::from_secs(5)
    }
}

/// One-line result text for a settled `RefreshModels` round trip.
pub(crate) fn models_refresh_feedback_text(
    ok: bool,
    model_count: usize,
    message: Option<&str>,
) -> String {
    let zh = jcode_desktop_i18n::is_zh();
    if ok {
        return if zh {
            format!("已刷新 · 共 {model_count} 个模型")
        } else {
            format!("Refreshed · {model_count} models")
        };
    }
    if let Some(message) = message.map(str::trim).filter(|value| !value.is_empty()) {
        return message.chars().take(120).collect();
    }
    if zh {
        "刷新失败，请稍后重试".into()
    } else {
        "Refresh failed. Try again shortly.".into()
    }
}

struct PopoverModelRow {
    spec: String,
    raw_model: String,
    title: String,
    provider_key: String,
    provider_label: String,
    auth_label: String,
    logo: &'static str,
    api_method: String,
    supports_swarm: bool,
    current: bool,
}

fn overlay_origin(
    anchor: Point<Pixels>,
    popup: Size<Pixels>,
    viewport: Size<Pixels>,
    gap: Pixels,
) -> Point<Pixels> {
    let fit = |preferred: Pixels, extent: Pixels, limit: Pixels| {
        let margin = px(EDGE).min(((limit - extent) / 2.).max(px(0.)));
        preferred
            .max(margin)
            .min((limit - extent - margin).max(margin))
    };
    point(
        fit(anchor.x, popup.width, viewport.width),
        fit(
            anchor.y - gap - popup.height,
            popup.height,
            viewport.height,
        ),
    )
}

fn available_side(composer: Bounds<Pixels>, viewport: Size<Pixels>, gap: Pixels) -> (bool, Pixels) {
    let above = (composer.top() - gap - px(EDGE)).max(px(0.));
    let below = (viewport.height - composer.bottom() - gap - px(EDGE)).max(px(0.));
    if above >= px(MIN_ABOVE) || above >= below {
        (true, above)
    } else {
        (false, below)
    }
}

/// Same-frame positioning for the composer's out-of-flow popovers.
pub(super) struct ComposerOverlay {
    child: AnyElement,
    gap: Pixels,
}

impl ComposerOverlay {
    pub(super) fn new(child: impl IntoElement, gap: Pixels) -> Self {
        Self {
            child: child.into_any_element(),
            gap,
        }
    }
}

impl IntoElement for ComposerOverlay {
    type Element = Self;
    fn into_element(self) -> Self::Element {
        self
    }
}

impl Element for ComposerOverlay {
    type RequestLayoutState = ();
    type PrepaintState = ();
    fn id(&self) -> Option<ElementId> {
        None
    }
    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }
    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        let mut style = Style::default();
        style.position = Position::Absolute;
        style.size.width = relative(1.).into();
        style.size.height = relative(1.).into();
        (window.request_layout(style, [], cx), ())
    }
    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        let viewport = window.viewport_size();
        let width = bounds
            .size
            .width
            .min((viewport.width - px(2. * EDGE)).max(px(0.)));
        let (above, available) = available_side(bounds, viewport, self.gap);
        let measured = self.child.layout_as_root(
            size(
                AvailableSpace::Definite(width),
                AvailableSpace::Definite(available),
            ),
            window,
            cx,
        );
        let anchor = if above {
            bounds.origin
        } else {
            point(
                bounds.left(),
                bounds.bottom() + self.gap + measured.height + self.gap,
            )
        };
        self.child
            .prepaint_at(overlay_origin(anchor, measured, viewport, self.gap), window, cx);
    }
    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        _: &mut (),
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        self.child.paint(window, cx);
    }
}

fn hidden_providers() -> Vec<String> {
    if cfg!(test) || crate::harness::screenshot_mode() {
        return Vec::new();
    }
    // Cached and fingerprint-checked: safe while rendering.
    jcode_base::config::config().provider.hidden_providers.clone()
}

fn configured_provider_ids() -> Vec<String> {
    if cfg!(test) || crate::harness::screenshot_mode() {
        return Vec::new();
    }
    jcode_base::config::config()
        .providers
        .keys()
        .cloned()
        .collect()
}

fn provider_is_hidden(provider: &str, api_method: &str, hidden: &[String]) -> bool {
    let provider_lower = provider.trim().to_ascii_lowercase();
    let api_lower = api_method.trim().to_ascii_lowercase();
    hidden.iter().any(|raw| {
        let entry = raw.trim().to_ascii_lowercase();
        if entry.is_empty() {
            return false;
        }
        match entry.as_str() {
            "openai" => {
                provider_lower == "openai"
                    || api_lower.starts_with("openai-oauth")
                    || api_lower.starts_with("openai-api")
                    || api_lower == "openai"
            }
            "anthropic" | "claude" => {
                provider_lower == "anthropic"
                    || api_lower.starts_with("claude-")
                    || api_lower == "anthropic"
            }
            "gemini" => {
                provider_lower == "gemini"
                    || api_lower == "code-assist-oauth"
                    || api_lower == "gemini"
            }
            "antigravity" => {
                provider_lower == "antigravity"
                    || api_lower == "acp"
                    || api_lower.starts_with("antigravity")
            }
            "copilot" | "github-copilot" => {
                provider_lower.contains("copilot") || api_lower == "copilot"
            }
            "cursor" => provider_lower == "cursor" || api_lower == "cursor",
            "bedrock" | "aws-bedrock" => {
                provider_lower.contains("bedrock") || api_lower == "bedrock"
            }
            "openrouter" => api_lower == "openrouter",
            "grok" | "grok-build" | "grok_build" => {
                provider_lower == "grok build" || api_lower == "grok-build-acp"
            }
            _ => {
                provider_lower == entry
                    || api_lower == entry
                    || api_lower == format!("openai-compatible:{entry}")
            }
        }
    })
}

fn row_matches(row: &PopoverModelRow, tokens: &[String]) -> bool {
    if tokens.is_empty() {
        return true;
    }
    let haystack = format!(
        "{} {} {} {} {} {}",
        row.spec, row.title, row.raw_model, row.provider_key, row.provider_label, row.api_method
    )
    .to_ascii_lowercase();
    tokens.iter().all(|token| haystack.contains(token))
}

fn provider_order(
    rows: &[PopoverModelRow],
    active: Option<&str>,
    configured: &[String],
) -> Vec<(String, String, usize)> {
    let mut providers: Vec<(String, String, usize)> = Vec::new();
    for row in rows {
        if let Some(existing) = providers
            .iter_mut()
            .find(|(key, _, _)| key.eq_ignore_ascii_case(&row.provider_key))
        {
            existing.2 += 1;
        } else {
            providers.push((row.provider_key.clone(), row.provider_label.clone(), 1));
        }
    }
    let active = active.map(str::trim).filter(|value| !value.is_empty());
    providers.sort_by(|a, b| {
        let a_active = active.is_some_and(|value| a.0.eq_ignore_ascii_case(value));
        let b_active = active.is_some_and(|value| b.0.eq_ignore_ascii_case(value));
        let a_configured = configured.iter().any(|id| id.eq_ignore_ascii_case(&a.0));
        let b_configured = configured.iter().any(|id| id.eq_ignore_ascii_case(&b.0));
        b_active
            .cmp(&a_active)
            .then_with(|| b_configured.cmp(&a_configured))
            .then_with(|| a.1.to_lowercase().cmp(&b.1.to_lowercase()))
            .then_with(|| a.0.cmp(&b.0))
    });
    providers
}

fn logo_svg(logo: &str, size: f32, color: gpui::Rgba) -> AnyElement {
    match crate::accounts::logo(logo) {
        Some(bytes) => gpui::svg()
            .data(bytes)
            .size(px(size))
            .flex_none()
            .text_color(color)
            .into_any_element(),
        None => div()
            .size(px(size))
            .flex_none()
            .flex()
            .items_center()
            .justify_center()
            .text_size(crate::ui_scale::px(size * 0.65))
            .text_color(color)
            .child(crate::accounts::lettermark(logo))
            .into_any_element(),
    }
}

fn effort_popover_label(level: &str) -> String {
    if jcode_desktop_i18n::is_zh() {
        match level {
            "none" => "关闭".to_string(),
            "minimal" => "极简".to_string(),
            "low" => "低 · 快速省流".to_string(),
            "medium" => "中 · 均衡".to_string(),
            "high" => "高 · 深度思考".to_string(),
            "xhigh" => "极高 · 强推理".to_string(),
            "max" => "最大深度".to_string(),
            "persistent" => "持续".to_string(),
            "swarm" => "集群编排 · Swarm".to_string(),
            other => crate::effort::label(other).to_string(),
        }
    } else {
        match level {
            "none" => "None".to_string(),
            "minimal" => "Minimal".to_string(),
            "low" => "Low · fast".to_string(),
            "medium" => "Medium · balanced".to_string(),
            "high" => "High · deep".to_string(),
            "xhigh" => "xHigh · strong".to_string(),
            "max" => "Max".to_string(),
            "persistent" => "Persistent".to_string(),
            "swarm" => "Swarm orchestration".to_string(),
            other => crate::effort::label(other).to_string(),
        }
    }
}

fn provider_pill(
    id: String,
    label: String,
    active: bool,
    provider: Option<String>,
    cx: &mut Context<Panel>,
) -> gpui::Stateful<gpui::Div> {
    let theme = Theme::global();
    let debug_id = id.clone();
    div()
        .id(id)
        .debug_selector(move || debug_id.clone())
        .flex_none()
        .px_2p5()
        .py(px(2.))
        .rounded_full()
        .cursor_pointer()
        .text_size(crate::ui_scale::px(10.5))
        .font_weight(if active {
            FontWeight::SEMIBOLD
        } else {
            FontWeight::NORMAL
        })
        .bg(if active {
            theme.ACCENT_DIM
        } else {
            theme.HEADER_BG
        })
        .text_color(if active { theme.ACCENT } else { theme.TEXT_DIM })
        .hover(|el| el.bg(Theme::global().HEADER_BG).text_color(Theme::global().TEXT))
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |this, _, _, cx| {
                cx.stop_propagation();
                if let Some(state) = this.model_popover.as_mut() {
                    state.selected_provider = provider.clone();
                    state.scroll.set_offset(point(px(0.), px(0.)));
                    cx.notify();
                }
            }),
        )
        .child(label)
}

fn render_model_row(row: &PopoverModelRow, index: usize, cx: &mut Context<Panel>) -> AnyElement {
    let theme = Theme::global();
    let zh = jcode_desktop_i18n::is_zh();
    let spec = row.spec.clone();
    let title = row.title.clone();
    let detail = if row.provider_label.trim().is_empty() {
        row.raw_model.clone()
    } else {
        format!("{} · {}", row.provider_label, row.raw_model)
    };
    let logo = if row.logo.is_empty() {
        div()
            .size(crate::ui_scale::px(16.))
            .flex_none()
            .flex()
            .items_center()
            .justify_center()
            .text_size(crate::ui_scale::px(10.))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(theme.TEXT_DIM)
            .child(crate::accounts::lettermark(&row.provider_label))
            .into_any_element()
    } else {
        logo_svg(
            row.logo,
            16.0,
            if row.current {
                theme.TEXT
            } else {
                theme.TEXT_DIM
            },
        )
    };
    div()
        .id(("model-popover-row", index))
        .debug_selector(move || format!("model-popover-row-{index}"))
        .w_full()
        .min_w_0()
        .flex()
        .items_center()
        .justify_between()
        .gap_2()
        .px_2p5()
        .py_1p5()
        .rounded_full()
        .cursor_pointer()
        .when(row.current, |el| el.bg(theme.ACCENT_DIM))
        .when(!row.current, |el| {
            el.hover(|style| style.bg(Theme::global().HEADER_BG))
        })
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |this, _, window, cx| {
                cx.stop_propagation();
                this.close_model_popover(cx);
                if this.preview_state.is_none() {
                    this.bridge.send(Command::SetModel {
                        session_id: this.session_id.clone(),
                        model: spec.clone(),
                    });
                    this.items.push(Item::Assistant(if jcode_desktop_i18n::is_zh() {
                        format!("正在切换到模型 `{spec}`…")
                    } else {
                        format!("Switching model to `{spec}`…")
                    }));
                }
                this.focus_input(window, cx);
                cx.notify();
            }),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .min_w_0()
                .flex_1()
                .child(logo)
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .min_w_0()
                        .gap(px(1.))
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .text_size(crate::ui_scale::px(12.5))
                                .text_color(theme.TEXT)
                                .when(row.current, |el| el.font_weight(FontWeight::SEMIBOLD))
                                .child(title),
                        )
                        .child(
                            div()
                                .debug_selector(move || format!("model-popover-detail-{index}"))
                                .min_w_0()
                                .truncate()
                                .text_size(crate::ui_scale::px(11.))
                                .text_color(theme.TEXT_FAINT)
                                .child(detail),
                        ),
                ),
        )
        .child(
            div()
                .flex()
                .items_center()
                .flex_none()
                .gap_2()
                .when(row.supports_swarm, |el| {
                    el.child(
                        div()
                            .text_size(crate::ui_scale::px(10.))
                            .text_color(theme.TEXT_FAINT)
                            .child(if zh { "可编排" } else { "Swarm" }),
                    )
                })
                .when(row.current, |el| {
                    el.child(
                        div()
                            .debug_selector(|| "model-popover-current".into())
                            .text_size(crate::ui_scale::px(12.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.ACCENT)
                            .child("✓"),
                    )
                }),
        )
        .into_any_element()
}

impl Panel {
    /// Enter the in-flight state for a real model-list reload. Returns `false`
    /// when a reload is already running, so rapid clicks cannot queue a second
    /// daemon round trip.
    pub(crate) fn begin_models_refresh(&mut self, cx: &mut Context<Self>) -> bool {
        if self.models_refreshing {
            return false;
        }
        self.models_refreshing = true;
        self.models_refresh_notice = None;
        cx.notify();
        true
    }

    /// The refresh pills' shared action: one `Command::RefreshModels` per
    /// settled round trip, with visible loading state until then.
    pub(crate) fn request_models_refresh(&mut self, cx: &mut Context<Self>) -> bool {
        if !self.begin_models_refresh(cx) {
            return false;
        }
        self.bridge.send(Command::RefreshModels {
            session_id: self.session_id.clone(),
        });
        true
    }

    /// Settle a refresh round trip. The refreshed `RuntimeInfo` has already
    /// been applied by the time this runs, so pickers show the new catalog
    /// under the outcome line.
    pub(crate) fn models_refresh_settled(
        &mut self,
        ok: bool,
        model_count: usize,
        message: Option<String>,
        cx: &mut Context<Self>,
    ) {
        self.models_refreshing = false;
        self.models_refresh_notice = Some(ModelsRefreshNotice {
            text: models_refresh_feedback_text(ok, model_count, message.as_deref()),
            ok,
            at: Instant::now(),
        });
        cx.notify();
    }

    pub(crate) fn active_models_refresh_notice(&self) -> Option<&ModelsRefreshNotice> {
        self.models_refresh_notice.as_ref().filter(|notice| notice.fresh())
    }

    fn model_popover_rows(&self, cx: &App) -> Vec<PopoverModelRow> {
        let routes = self.input_chrome.read(cx).available_routes.clone();
        let details = model_menu::from_routes(&routes);
        let hidden = hidden_providers();
        let mut specs: Vec<String> = if routes.is_empty() {
            self.available_models.clone()
        } else {
            details.keys().cloned().collect()
        };
        specs.sort();
        specs.dedup();
        if !details.is_empty() {
            model_menu::rank(&mut specs, &details);
        }
        let current_spec =
            model_menu::current_spec(self.model.as_deref(), &specs, &details).map(str::to_string);
        let mut rows = Vec::new();
        for spec in specs {
            let detail = details.get(&spec);
            let raw_model = detail.map_or_else(|| spec.clone(), |detail| detail.model.clone());
            let provider_key = detail
                .map(|detail| {
                    let provider = detail.provider.trim();
                    if provider.is_empty() {
                        detail.api_method.trim()
                    } else {
                        provider
                    }
                })
                .filter(|provider| !provider.is_empty())
                .map(str::to_string)
                .or_else(|| {
                    self.provider
                        .as_deref()
                        .map(str::trim)
                        .filter(|provider| !provider.is_empty())
                        .map(str::to_string)
                })
                .unwrap_or_else(|| "default".to_string());
            let api_method = detail.map_or_else(String::new, |detail| detail.api_method.clone());
            if provider_is_hidden(&provider_key, &api_method, &hidden) {
                continue;
            }
            let (provider_label, auth_label, logo, supports_swarm, title) =
                if let Some(detail) = detail {
                    let parts = model_menu::header_parts(&spec, &details);
                    let is_acp = detail.api_method.eq_ignore_ascii_case("acp");
                    let supports_swarm = !is_acp
                        && crate::effort::ladder_for_route(
                            Some(&detail.provider),
                            Some(&detail.api_method),
                            Some(&detail.model),
                        )
                        .contains(&"swarm");
                    (
                        parts.provider.clone(),
                        parts.auth.label().to_string(),
                        model_menu::model_logo(&spec, &details),
                        supports_swarm,
                        model_menu::pretty_title(&spec, &details),
                    )
                } else {
                    let provider = self.provider.as_deref().unwrap_or_default();
                    let provider_label = if provider.trim().is_empty() {
                        crate::tr("Other models").to_string()
                    } else {
                        crate::accounts::pretty_provider_name(provider)
                    };
                    let supports_swarm = crate::effort::ladder(
                        self.provider.as_deref(),
                        Some(spec.as_str()),
                    )
                    .contains(&"swarm");
                    let pretty = jcode_provider_core::model_names::pretty_picker_model_name(&spec);
                    let title = if pretty.is_empty() {
                        spec.clone()
                    } else {
                        pretty
                    };
                    (
                        provider_label,
                        crate::tr("Connected").to_string(),
                        "",
                        supports_swarm,
                        title,
                    )
                };
            rows.push(PopoverModelRow {
                current: current_spec.as_deref() == Some(spec.as_str()),
                spec,
                raw_model,
                title,
                provider_key,
                provider_label,
                auth_label,
                logo,
                api_method,
                supports_swarm,
            });
        }
        rows
    }

    pub(super) fn open_model_popover(&mut self, cx: &mut Context<Self>) {
        self.effort_popover_open = false;
        self.recovery_picker_open = false;
        self.model_picker_open = false;
        self.model_popover_click_dismissed = None;
        self.effort_popover_click_dismissed = None;
        if self.login.is_some() {
            self.close_login_picker(cx);
        }
        if self.model_popover.is_some() {
            cx.notify();
            return;
        }
        let change = cx.weak_entity();
        let cancel = cx.weak_entity();
        let placeholder = if jcode_desktop_i18n::is_zh() {
            "搜索模型或供应商…"
        } else {
            "Search models or providers…"
        };
        let search = cx.new(|cx| {
            let mut search = PromptInput::new(cx, placeholder, |_, _, _, _| {})
                .without_command_completion()
                .with_on_overlay_cancel(move |app| {
                    let restored = cancel.update(app, |panel, cx| {
                        panel.close_model_popover(cx);
                        Some(panel.input_focus_handle(cx))
                    });
                    if let Ok(Some(focus)) = &restored
                        && let Some(window) = app.active_window()
                    {
                        let _ = window.update(app, |_, window, cx| focus.focus(window, cx));
                    }
                    restored.is_ok()
                })
                .with_on_change(move |_, app| {
                    let _ = change.update(app, |panel, cx| {
                        if let Some(state) = panel.model_popover.as_ref() {
                            state.scroll.set_offset(point(px(0.), px(0.)));
                        }
                        cx.notify();
                    });
                });
            search.set_submission_enabled(false, cx);
            search
        });
        self.model_popover = Some(ModelPopoverState {
            search,
            selected_provider: None,
            scroll: ScrollHandle::new(),
            focus_pending: true,
        });
        cx.notify();
    }

    pub(crate) fn close_model_popover(&mut self, cx: &mut Context<Self>) {
        if self.model_popover.take().is_some() {
            cx.notify();
        }
    }

    pub(super) fn render_model_popover(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if let Some(state) = self.model_popover.as_mut()
            && state.focus_pending
        {
            state.focus_pending = false;
            let handle = state.search.focus_handle(cx);
            handle.focus(window, cx);
        }
        let (selected_provider, search, scroll, query) = {
            let state = self.model_popover.as_ref()?;
            (
                state.selected_provider.clone(),
                state.search.clone(),
                state.scroll.clone(),
                state.search.read(cx).content.trim().to_ascii_lowercase(),
            )
        };
        let zh = jcode_desktop_i18n::is_zh();
        let theme = Theme::global();
        let refreshing = self.models_refreshing;
        let refresh_notice = self.active_models_refresh_notice().cloned();
        let rows = self.model_popover_rows(cx);
        let total = rows.len();
        let providers = provider_order(&rows, self.provider.as_deref(), &configured_provider_ids());
        let tokens: Vec<String> = query.split_whitespace().map(str::to_string).collect();
        let filtered: Vec<&PopoverModelRow> = rows
            .iter()
            .filter(|row| {
                selected_provider
                    .as_deref()
                    .is_none_or(|provider| row.provider_key.eq_ignore_ascii_case(provider))
                    && row_matches(*row, &tokens)
            })
            .collect();
        let header = div()
            .flex()
            .items_center()
            .justify_between()
            .gap_2()
            .px_3()
            .pt_3()
            .pb_1()
            .child(
                div()
                    .flex()
                    .items_baseline()
                    .gap_2()
                    .min_w_0()
                    .child(
                        div()
                            .text_size(crate::ui_scale::px(13.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.TEXT)
                            .child(if zh { "选择模型" } else { "Select model" }),
                    )
                    .child(
                        div()
                            .text_size(crate::ui_scale::px(10.5))
                            .text_color(theme.TEXT_FAINT)
                            .child(if zh {
                                format!("{total} 个模型")
                            } else {
                                format!("{total} models")
                            }),
                    ),
            )
            .child(
                div()
                    .id("model-popover-close")
                    .debug_selector(|| "model-popover-close".into())
                    .flex_none()
                    .size(crate::ui_scale::px(20.))
                    .rounded_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .text_size(crate::ui_scale::px(13.))
                    .text_color(theme.TEXT_DIM)
                    .hover(|el| el.bg(Theme::global().HEADER_BG).text_color(Theme::global().TEXT))
                    .child("×")
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, window, cx| {
                            cx.stop_propagation();
                            this.close_model_popover(cx);
                            this.focus_input(window, cx);
                        }),
                    ),
            );
        let search_row = div().px_3().pb_2().child(search.clone());
        let filter_bar = (providers.len() >= 2).then(|| {
            let mut bar = div()
                .debug_selector(|| "model-popover-providers".into())
                .flex()
                .flex_wrap()
                .items_center()
                .gap(px(4.))
                .px_3()
                .pb_2();
            bar = bar.child(provider_pill(
                "model-popover-provider-all".to_string(),
                format!("{} ({total})", if zh { "全部" } else { "All" }),
                selected_provider.is_none(),
                None,
                cx,
            ));
            for (index, (key, label, count)) in providers.iter().enumerate() {
                let active = selected_provider
                    .as_deref()
                    .is_some_and(|selected| selected.eq_ignore_ascii_case(key));
                bar = bar.child(provider_pill(
                    format!("model-popover-provider-{index}"),
                    format!("{label} ({count})"),
                    active,
                    Some(key.clone()),
                    cx,
                ));
            }
            bar
        });
        let content: AnyElement = if filtered.is_empty() {
            if total == 0 {
                div()
                    .debug_selector(|| "model-popover-empty".into())
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap_2()
                    .px_3()
                    .py_5()
                    .text_size(crate::ui_scale::px(12.))
                    .text_color(theme.TEXT_DIM)
                    .child(if zh {
                        "暂无可用模型"
                    } else {
                        "No models available"
                    })
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                {
                                    let mut pill = super::composer::composer_pill(
                                        "model-popover-empty-refresh",
                                    );
                                    if refreshing {
                                        pill = pill.bg(theme.ACCENT_DIM).text_color(theme.ACCENT);
                                    }
                                    pill.child(if refreshing {
                                        if zh { "刷新中…" } else { "Refreshing…" }
                                    } else if zh {
                                        "刷新模型列表"
                                    } else {
                                        "Refresh models"
                                    })
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        cx.stop_propagation();
                                        this.request_models_refresh(cx);
                                    }))
                                },
                            )
                            .child(
                                super::composer::composer_pill("model-popover-empty-manage")
                                    .child(if zh {
                                        "管理模型与供应商 →"
                                    } else {
                                        "Manage models & providers →"
                                    })
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        cx.stop_propagation();
                                        this.close_model_popover(cx);
                                        cx.emit(OpenModelProvidersSettings);
                                        this.focus_input(window, cx);
                                    })),
                            ),
                    )
                    .into_any_element()
            } else {
                div()
                    .debug_selector(|| "model-popover-no-matches".into())
                    .px_3()
                    .py_5()
                    .text_size(crate::ui_scale::px(12.))
                    .text_color(theme.TEXT_FAINT)
                    .child(if zh {
                        "没有匹配的模型"
                    } else {
                        "No matching models"
                    })
                    .into_any_element()
            }
        } else {
            let list_max_h = if self.startup_layout.is_some() {
                px(160.)
            } else {
                px(300.)
            };
            let mut list = div()
                .id("model-popover-list")
                .debug_selector(|| "model-popover-list".into())
                .flex()
                .flex_col()
                .flex_1()
                .gap(px(2.))
                .w_full()
                .min_h_0()
                .max_h(list_max_h)
                .overflow_hidden()
                .track_scroll(&scroll)
                .pl_2()
                .pr(px(crate::scrollbar::GUTTER))
                .on_scroll_wheel(cx.listener(
                    |this, event: &gpui::ScrollWheelEvent, window, cx| {
                        if crate::ui_scale::is_zoom_modifier(event.modifiers) { return; }
                        let Some(handle) = this
                            .model_popover
                            .as_ref()
                            .map(|state| state.scroll.clone())
                        else {
                            return;
                        };
                        let max = f32::from(handle.max_offset().y).max(0.0);
                        let dy = f32::from(event.delta.pixel_delta(window.line_height()).y);
                        let old = f32::from(handle.offset().y);
                        let next = (old + dy).clamp(-max, 0.0);
                        if (next - old).abs() > 0.01 {
                            handle.set_offset(point(px(0.0), px(next)));
                            cx.notify();
                        }
                        cx.stop_propagation();
                    },
                ));
            let grouped = selected_provider.is_none() && tokens.is_empty();
            let mut rendered = 0usize;
            if grouped {
                for (key, _, _) in &providers {
                    let group_rows: Vec<&PopoverModelRow> = filtered
                        .iter()
                        .copied()
                        .filter(|row| row.provider_key.eq_ignore_ascii_case(key))
                        .collect();
                    let Some(first) = group_rows.first() else {
                        continue;
                    };
                    let header_label = if first.auth_label.trim().is_empty() {
                        first.provider_label.clone()
                    } else {
                        format!("{} · {}", first.provider_label, first.auth_label)
                    };
                    let debug_key = key.clone();
                    list = list.child(
                        div()
                            .debug_selector(move || format!("model-popover-group-{debug_key}"))
                            .flex_none()
                            .px_2()
                            .pt_2()
                            .pb_1()
                            .text_size(crate::ui_scale::px(10.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.TEXT_FAINT)
                            .child(header_label),
                    );
                    for row in group_rows {
                        list = list.child(render_model_row(row, rendered, cx));
                        rendered += 1;
                    }
                }
            } else {
                for row in filtered.iter().copied() {
                    list = list.child(render_model_row(row, rendered, cx));
                    rendered += 1;
                }
            }
            div()
                .relative()
                .w_full()
                .flex_1()
                .min_h_0()
                .flex()
                .flex_col()
                .child(list)
                .child(crate::scrollbar::vertical_with_track(
                    &scroll,
                    "model-popover-scrollbar",
                ))
                .into_any_element()
        };
        let footer = div()
            .flex()
            .items_center()
            .justify_between()
            .gap_2()
            .px_3()
            .py_2()
            .border_t_1()
            .border_color(theme.PANEL_BORDER)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        {
                            let mut pill =
                                super::composer::composer_pill("model-popover-refresh");
                            if refreshing {
                                pill = pill.bg(theme.ACCENT_DIM).text_color(theme.ACCENT);
                            }
                            pill.child(if refreshing {
                                crate::tr("Refreshing…")
                            } else {
                                crate::tr("Refresh")
                            })
                            .on_click(cx.listener(|this, _, _, cx| {
                                cx.stop_propagation();
                                this.request_models_refresh(cx);
                            }))
                        },
                    )
                    .when(refresh_notice.is_some(), |el| {
                        let notice = refresh_notice.as_ref().expect("checked above");
                        el.child(
                            div()
                                .debug_selector(|| "model-popover-refresh-notice".into())
                                .text_size(crate::ui_scale::px(10.5))
                                .text_color(if notice.ok { theme.ACCENT } else { theme.ERROR })
                                .child(notice.text.clone()),
                        )
                    }),
            )
            .child(
                super::composer::composer_pill("model-popover-manage-providers")
                    .child(if zh {
                        "管理模型与供应商 →"
                    } else {
                        "Manage models & providers →"
                    })
                    .on_click(cx.listener(|this, _, window, cx| {
                        cx.stop_propagation();
                        this.close_model_popover(cx);
                        cx.emit(OpenModelProvidersSettings);
                        this.focus_input(window, cx);
                    })),
            );
        let mut card = div()
            .id("composer-model-popover")
            .debug_selector(|| "composer-model-popover".into())
            .w(px(460.))
            .max_w_full()
            .max_h_full()
            .flex()
            .flex_col()
            .rounded(Theme::radius_card())
            .bg(theme.surface_float_bg())
            .border_1()
            .border_color(theme.surface_float_border())
            .shadow_lg()
            .occlude()
            .on_mouse_down_out(cx.listener(|this, _, window, cx| {
                this.model_popover_click_dismissed = Some(Instant::now());
                this.close_model_popover(cx);
                this.focus_input(window, cx);
            }))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(header)
            .child(search_row);
        if let Some(bar) = filter_bar {
            card = card.child(bar);
        }
        card = card.child(content).child(footer);
        Some(card.into_any_element())
    }

    pub(super) fn render_effort_popover(
        &mut self,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if !self.effort_popover_open {
            return None;
        }
        let theme = Theme::global();
        let zh = jcode_desktop_i18n::is_zh();
        let ladder = self.effort_ladder();
        let current = self.reasoning_effort.clone();
        let mut rows = div().flex().flex_col().gap(px(2.));
        for (index, level) in ladder.iter().copied().enumerate() {
            let active = current.as_deref() == Some(level);
            rows = rows.child(
                div()
                    .id(("effort-popover-row", index))
                    .debug_selector(move || format!("effort-popover-row-{index}"))
                    .w_full()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .px_2p5()
                    .py_1p5()
                    .rounded_full()
                    .cursor_pointer()
                    .text_size(crate::ui_scale::px(12.))
                    .text_color(if active { theme.ACCENT } else { theme.TEXT })
                    .when(active, |el| el.bg(theme.ACCENT_DIM))
                    .when(!active, |el| {
                        el.hover(|style| style.bg(Theme::global().HEADER_BG))
                    })
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, window, cx| {
                            cx.stop_propagation();
                            this.effort_popover_open = false;
                            this.request_effort(level, cx);
                            this.focus_input(window, cx);
                            cx.notify();
                        }),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .child(effort_popover_label(level)),
                    )
                    .when(active, |el| {
                        el.child(
                            div()
                                .debug_selector(|| "effort-popover-current".into())
                                .flex_none()
                                .text_size(crate::ui_scale::px(12.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme.ACCENT)
                                .child("✓"),
                        )
                    }),
            );
        }
        if ladder.is_empty() {
            rows = rows.child(
                div()
                    .px_2()
                    .py_2()
                    .text_size(crate::ui_scale::px(11.5))
                    .text_color(theme.TEXT_FAINT)
                    .child(if zh {
                        "当前模型不支持思考深度调节"
                    } else {
                        "Reasoning effort is not available for this model"
                    }),
            );
        }
        let card = div()
            .id("composer-effort-popover")
            .debug_selector(|| "composer-effort-popover".into())
            .w(px(230.))
            .max_w_full()
            .max_h_full()
            .flex()
            .flex_col()
            .gap_1()
            .p_2()
            .rounded(Theme::radius_card())
            .bg(theme.surface_float_bg())
            .border_1()
            .border_color(theme.surface_float_border())
            .shadow_lg()
            .occlude()
            .on_mouse_down_out(cx.listener(|this, _, window, cx| {
                this.effort_popover_click_dismissed = Some(Instant::now());
                this.effort_popover_open = false;
                this.focus_input(window, cx);
                cx.notify();
            }))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(
                div()
                    .px_1()
                    .pb_1()
                    .text_size(crate::ui_scale::px(10.5))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme.TEXT_FAINT)
                    .child(if zh { "思考深度" } else { "Reasoning effort" }),
            )
            .child(rows);
        Some(card.into_any_element())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn magpie_row() -> PopoverModelRow {
        PopoverModelRow {
            spec: "magpie:agy-cli/gemini-4-neon".into(),
            raw_model: "agy-cli/gemini-4-neon".into(),
            title: "Gemini 4 Neon".into(),
            provider_key: "magpie".into(),
            provider_label: "Magpie".into(),
            auth_label: String::new(),
            logo: "",
            api_method: "openai-compatible:magpie".into(),
            supports_swarm: false,
            current: false,
        }
    }

    #[test]
    fn row_matches_searches_spec_provider_and_slash_model_ids() {
        let row = magpie_row();
        for token in ["magpie", "gemini-4-neon", "agy-cli/gemini-4-neon", "magpie:agy-cli"] {
            assert!(row_matches(&row, &[token.to_string()]), "{token}");
        }
        assert!(row_matches(
            &row,
            &["magpie".to_string(), "gemini-4-neon".to_string()]
        ));
        assert!(!row_matches(
            &row,
            &["gemini-4-neon".to_string(), "atlas".to_string()]
        ));
    }

    #[test]
    fn refresh_feedback_text_reports_counts_and_errors() {
        let ok = models_refresh_feedback_text(true, 27, None);
        assert!(ok.contains("27"), "{ok}");
        let err = models_refresh_feedback_text(false, 0, Some("daemon offline"));
        assert_eq!(err, "daemon offline");
        assert!(!models_refresh_feedback_text(false, 0, None).is_empty());
    }
}
