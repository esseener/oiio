//! Compact, truthful context and credential quota meters for the session footer.
use super::*;
use crate::accounts::{Account, UsageLimit};

#[derive(Default)]
pub(crate) struct StatusAccounts(pub Vec<Account>);
impl gpui::Global for StatusAccounts {}

pub(crate) struct MeterTooltip(pub(crate) String);
impl Render for MeterTooltip {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let _render_scope = crate::render_stats::scope("MeterTooltip");
        let theme = Theme::global();
        div()
            .px_3()
            .py_2()
            .max_w(px(380.))
            .rounded(Theme::radius_card())
            .bg(theme.surface_float_bg())
            .border_1()
            .border_color(theme.surface_float_border())
            .text_size(crate::ui_scale::px(11.))
            .text_color(theme.TEXT_DIM)
            .child(self.0.clone())
    }
}

/// Subscription quota shown when hovering the composer's method pill.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum LimitsSummary {
    Limits(Vec<UsageLimit>),
    Unavailable(String),
}

/// Hover card for the method pill: the credential name plus one bar per
/// quota window with its reset time.
pub(crate) struct LimitsTooltip {
    pub(crate) method: String,
    pub(crate) summary: LimitsSummary,
}

impl Render for LimitsTooltip {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let _render_scope = crate::render_stats::scope("LimitsTooltip");
        let theme = Theme::global();
        let body: Vec<gpui::AnyElement> = match &self.summary {
            LimitsSummary::Unavailable(reason) => vec![
                div()
                    .max_w(px(320.))
                    .text_color(theme.TEXT_DIM)
                    .child(if jcode_desktop_i18n::is_zh() {
                        format!("用量限制不可用，原因：{reason}。")
                    } else {
                        format!("Usage limits unavailable because {reason}.")
                    })
                    .into_any_element(),
            ],
            LimitsSummary::Limits(limits) => limits
                .iter()
                .enumerate()
                .map(|(index, limit)| limit_row(index, limit, &theme))
                .collect(),
        };
        div()
            .debug_selector(|| "panel-limits-tooltip".into())
            .px_3()
            .py_2()
            .min_w(px(220.))
            .rounded(Theme::radius_card())
            .bg(theme.surface_float_bg())
            .border_1()
            .border_color(theme.surface_float_border())
            .text_size(crate::ui_scale::px(11.))
            .flex()
            .flex_col()
            .gap_1p5()
            .child(
                div()
                    .text_color(theme.TEXT)
                    .font_weight(gpui::FontWeight::MEDIUM)
                    .child(self.method.clone()),
            )
            .children(body)
    }
}

fn limit_row(index: usize, limit: &UsageLimit, theme: &Theme) -> gpui::AnyElement {
    let used = limit
        .usage_percent
        .is_finite()
        .then(|| limit.usage_percent.clamp(0., 100.));
    let value = used
        .map(|used| format!("{used:.0}%"))
        .unwrap_or_else(|| crate::tr("not reported").into());
    div()
        .debug_selector(move || format!("panel-limit-{index}"))
        .flex()
        .flex_col()
        .gap_0p5()
        .child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .text_color(theme.TEXT_DIM)
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .child(limit.name.clone()),
                )
                .child(div().flex_none().font_family(theme.FONT_MONO).child(value)),
        )
        .children(used.map(|used| {
            div()
                .w_full()
                .h(px(4.))
                .rounded_full()
                .overflow_hidden()
                .bg(theme.progress_track_bg())
                .child(
                    div()
                        .h_full()
                        .w(relative(used / 100.))
                        .rounded_full()
                        .bg(theme.progress_fill_bg()),
                )
        }))
        .children(limit.reset_in.as_ref().map(|reset| {
            div()
                .text_size(crate::ui_scale::px(10.))
                .text_color(theme.TEXT_FAINT)
                .child(if jcode_desktop_i18n::is_zh() {
                    format!("{reset} 后重置")
                } else {
                    format!("Resets in {reset}")
                })
        }))
        .into_any_element()
}

fn usage_color(used: f32, theme: &Theme) -> gpui::Rgba {
    if used >= 90. {
        theme.ERROR
    } else if used >= 70. {
        theme.WARN
    } else {
        theme.ACCENT
    }
}

/// Filled annulus segment from 12 o'clock, clockwise, `fraction` of a turn.
fn ring_path(
    center: gpui::Point<gpui::Pixels>,
    outer: f32,
    inner: f32,
    fraction: f32,
) -> Option<gpui::Path<gpui::Pixels>> {
    let fraction = fraction.clamp(0., 1.);
    if fraction <= 0. {
        return None;
    }
    let at = |r: f32, t: f32| {
        let angle = t * std::f32::consts::TAU - std::f32::consts::FRAC_PI_2;
        center + gpui::point(px(r * angle.cos()), px(r * angle.sin()))
    };
    let mut builder = gpui::PathBuilder::fill();
    if fraction >= 0.999 {
        // Two half arcs per circle: a single full-turn arc is degenerate.
        builder.move_to(at(outer, 0.));
        builder.arc_to(
            gpui::point(px(outer), px(outer)),
            px(0.),
            false,
            true,
            at(outer, 0.5),
        );
        builder.arc_to(
            gpui::point(px(outer), px(outer)),
            px(0.),
            false,
            true,
            at(outer, 0.),
        );
        builder.close();
        builder.move_to(at(inner, 0.));
        builder.arc_to(
            gpui::point(px(inner), px(inner)),
            px(0.),
            false,
            false,
            at(inner, 0.5),
        );
        builder.arc_to(
            gpui::point(px(inner), px(inner)),
            px(0.),
            false,
            false,
            at(inner, 0.),
        );
        builder.close();
    } else {
        let large = fraction > 0.5;
        builder.move_to(at(outer, 0.));
        builder.arc_to(
            gpui::point(px(outer), px(outer)),
            px(0.),
            large,
            true,
            at(outer, fraction),
        );
        builder.line_to(at(inner, fraction));
        builder.arc_to(
            gpui::point(px(inner), px(inner)),
            px(0.),
            large,
            false,
            at(inner, 0.),
        );
        builder.close();
    }
    builder.build().ok()
}

/// Circular context gauge: a faint full track with a colored used arc.
fn context_ring(used: Option<f32>) -> gpui::AnyElement {
    const SIZE: f32 = 13.;
    let theme = Theme::global();
    let used = used.filter(|p| p.is_finite()).map(|p| p.clamp(0., 100.));
    div()
        .debug_selector(|| "panel-context-ring".into())
        .flex_none()
        .size(px(SIZE))
        .child(
            gpui::canvas(
                |_, _, _| (),
                move |bounds, _, window, _| {
                    let center = bounds.center();
                    let outer = SIZE / 2.;
                    let inner = outer - 2.6;
                    if let Some(track) = ring_path(center, outer, inner, 1.) {
                        window.paint_path(track, theme.INLINE_CODE_BG);
                    }
                    if let Some(used) = used
                        && let Some(arc) = ring_path(center, outer, inner, used / 100.)
                    {
                        window.paint_path(arc, usage_color(used, &theme));
                    }
                },
            )
            .size_full(),
        )
        .into_any_element()
}

/// USD with cents above a dollar and more precision for small sessions.
fn format_cost(usd: f64) -> String {
    if usd >= 1. {
        format!("${usd:.2}")
    } else if usd >= 0.01 {
        format!("${usd:.3}")
    } else if usd > 0. {
        "<$0.01".into()
    } else {
        "$0.00".into()
    }
}

/// Activity-ledger source key for a per-token (API key) route, or `None` for
/// subscription routes that show quota limits instead.
fn metered_source_key(provider: Option<&str>, auth: Option<&str>) -> Option<String> {
    let provider = provider?.trim().to_ascii_lowercase();
    if provider.is_empty() {
        return None;
    }
    let auth_text = auth
        .map(|auth| auth.trim().to_ascii_lowercase())
        .unwrap_or_default();
    // Subscription routes never fabricate a USD bill, whatever the
    // provider label says: OAuth, ChatGPT, and named subscription
    // credentials all bill against quota instead.
    if auth_text.contains("oauth")
        || auth_text.contains("chatgpt")
        || auth_text.contains("subscription")
    {
        return None;
    }
    let api_key =
        auth_text == "api key" || auth_text.contains("api-key") || auth_text.contains("api_key");
    Some(match provider.as_str() {
        "anthropic" | "claude" if api_key => "claude:api-key".into(),
        "anthropic-api" | "claude-api" => "claude:api-key".into(),
        "openai" if api_key => "openai:api-key".into(),
        "openai-api" => "openai:api-key".into(),
        "gemini" if api_key => "gemini".into(),
        "gemini-api" => "gemini".into(),
        "openrouter" | "bedrock" | "azure" | "azure-openai" => provider,
        other => {
            let id = other.strip_prefix("openai-compatible:").unwrap_or(other);
            // Named OpenAI-compatible relays report the bare profile id as
            // the provider (`magpie`) with the route id as the credential
            // (`openai-compatible:magpie`), or a custom API credential.
            // Any such non-subscription credential (subscription tokens
            // already returned above) is a per-token route; a missing
            // credential is not evidence of one (`copilot` + `None`).
            let compatible = other.starts_with("openai-compatible:")
                || auth_text.contains("openai-compatible");
            let custom_credential = !auth_text.is_empty()
                && (api_key
                    || auth_text.contains("api")
                    || auth_text.contains("compatible")
                    || auth_text.contains("key")
                    || auth_text.contains("token")
                    || auth_text.contains("bearer")
                    || auth_text == id
                    || auth_text.strip_prefix("openai-compatible:") == Some(id));
            if !api_key && !compatible && !custom_credential {
                return None;
            }
            if jcode_base::model_pricing::models_dev_provider_id(id).is_some() {
                id.to_string()
            } else {
                format!("openai-compatible:{id}")
            }
        }
    })
}

/// Price one stats row under an explicit route, or `None` when the route
/// is a subscription or the model has no list price.
fn stats_api_cost_usd(
    source: Option<&str>,
    model: Option<&str>,
    stats: &response_stats::ResponseStats,
) -> Option<f64> {
    jcode_base::provider::pricing::metered_usage_cost_usd(
        source?,
        model?,
        stats.input_tokens.unwrap_or(0),
        stats.output_tokens.unwrap_or(0),
        stats.cache_read_tokens.unwrap_or(0),
        stats.cache_creation_tokens.unwrap_or(0),
    )
}

/// Never substitute another credential's limits (e.g. ChatGPT for an API key).
fn active_account<'a>(
    accounts: &'a [Account],
    provider: Option<&str>,
    auth: Option<&str>,
) -> Option<&'a Account> {
    let provider = provider?;
    // Runtime identity arrives asynchronously. Ambiguous auth is not OAuth.
    if auth.is_none()
        && matches!(
            provider.trim().to_ascii_lowercase().as_str(),
            "openai" | "anthropic" | "claude" | "gemini"
        )
    {
        return None;
    }
    let id = crate::accounts::credential_id(provider, auth);
    accounts
        .iter()
        .find(|account| account.id == id)
        .or_else(|| {
            let prefixed = format!("magpie:{id}");
            accounts
                .iter()
                .find(|account| account.is_relay_quota_only() && account.id == prefixed)
        })
}

#[cfg(test)]
fn active_limits<'a>(
    accounts: &'a [Account],
    provider: Option<&str>,
    auth: Option<&str>,
) -> Option<&'a [UsageLimit]> {
    active_account(accounts, provider, auth).and_then(Account::active_limits)
}

impl Panel {
    /// Rebuild the O(1) session-cost cache from item rows (history
    /// replay/restore). Rows without a frozen cost are priced once under
    /// the current route and stamped, so later model switches never
    /// reprice them.
    pub(super) fn rebuild_cached_api_cost(&mut self) {
        let source = metered_source_key(self.provider.as_deref(), self.auth_method.as_deref());
        let model = self.model.clone();
        let mut total = 0.;
        let mut turns = 0;
        for item in self.items.iter_mut() {
            let Item::ResponseStats(stats) = item else {
                continue;
            };
            if stats.cost_usd.is_none() {
                stats.cost_usd =
                    stats_api_cost_usd(source.as_deref(), model.as_deref(), stats);
            }
            if let Some(cost) = stats.cost_usd {
                total += cost;
                turns += 1;
            }
        }
        self.cached_api_cost_usd = total;
        self.cached_api_cost_turns = turns;
        self.cached_api_cost_valid = true;
    }

    /// Freeze one just-finished turn's cost under the route serving it
    /// right now and fold it into the cache. Callers pass the stats
    /// before pushing the footer item.
    pub(super) fn accumulate_turn_api_cost(
        &mut self,
        stats: &mut response_stats::ResponseStats,
    ) {
        if !self.cached_api_cost_valid {
            self.rebuild_cached_api_cost();
        }
        if stats.cost_usd.is_none() {
            let source =
                metered_source_key(self.provider.as_deref(), self.auth_method.as_deref());
            let model = self.model.clone();
            stats.cost_usd = stats_api_cost_usd(source.as_deref(), model.as_deref(), stats);
        }
        if let Some(cost) = stats.cost_usd {
            self.cached_api_cost_usd += cost;
            self.cached_api_cost_turns += 1;
        }
        self.cached_api_cost_valid = true;
    }

    /// Drop all frozen spend (cleared conversation view).
    pub(super) fn reset_cached_api_cost(&mut self) {
        self.cached_api_cost_usd = 0.;
        self.cached_api_cost_turns = 0;
        self.cached_api_cost_valid = true;
    }

    /// Estimated session spend on per-token routes. Frozen per-turn costs
    /// accumulated into the cache at turn completion, so this is an O(1)
    /// read and a mid-session model switch never reprices earlier turns.
    /// `None` on subscription routes or when the model cannot be priced.
    pub(super) fn session_api_cost(&self) -> Option<(f64, usize)> {
        if self.cached_api_cost_valid {
            if self.cached_api_cost_turns > 0 {
                return Some((self.cached_api_cost_usd, self.cached_api_cost_turns));
            }
            // No priced turns frozen yet: keep the honest $0.00-vs-quota
            // split with an O(1) pricing probe (no item walk).
            let source =
                metered_source_key(self.provider.as_deref(), self.auth_method.as_deref())?;
            let model = self.model.as_deref()?;
            jcode_base::provider::pricing::metered_usage_cost_usd(&source, model, 0, 0, 0, 0)?;
            return Some((self.cached_api_cost_usd, self.cached_api_cost_turns));
        }
        // Cache not built yet (restored/external transcript replacement):
        // one pricing pass over frozen row costs, falling back to the
        // current route for rows history never priced. Paths that own
        // `&mut self` rebuild the cache at replacement time instead.
        let source =
            metered_source_key(self.provider.as_deref(), self.auth_method.as_deref())?;
        let model = self.model.as_deref()?;
        jcode_base::provider::pricing::metered_usage_cost_usd(&source, model, 0, 0, 0, 0)?;
        let mut total = 0.;
        let mut turns = 0;
        for item in &self.items {
            let Item::ResponseStats(stats) = item else {
                continue;
            };
            let Some(cost) = stats
                .cost_usd
                .or_else(|| stats_api_cost_usd(Some(&source), Some(model), stats))
            else {
                continue;
            };
            total += cost;
            turns += 1;
        }
        Some((total, turns))
    }

    /// Context window ring plus percentage. Sits in the composer's bottom row
    /// right after the credential method pill.
    pub(super) fn render_context_meter(&self) -> Option<gpui::AnyElement> {
        if self.model.is_none() && self.provider.is_none() {
            return None;
        }
        let theme = Theme::global();
        let window = self
            .context_window
            .or_else(|| self.model.as_deref().and_then(context_window_for_model));
        let used = self.context_tokens;
        let percent = used
            .zip(window)
            .map(|(used, window)| (used as f64 / window as f64 * 100.) as f32);
        // Unknown usage shows only the empty ring, never a placeholder dash.
        let label = percent.map(|percent| format!("{:.0}%", percent.min(100.)));
        let detail = context_usage_label(self.model.as_deref(), self.context_tokens)
            .map(|label| {
                if jcode_desktop_i18n::is_zh() {
                    format!("上下文窗口：{label}。模型容量为估算值。用量反映最近一次报告的请求。")
                } else {
                    format!("Context window: {label}. Model capacity is an estimate. Usage reflects the latest reported request.")
                }
            })
            .unwrap_or_else(|| crate::tr("Context usage is not reported yet.").into());
        Some(
            div()
                .id("panel-context-meter")
                .debug_selector(|| "panel-context-meter".into())
                .flex_none()
                .flex()
                .items_center()
                .gap_1()
                .h(crate::ui_scale::px(22.))
                .px_1()
                .text_size(crate::ui_scale::px(10.5))
                .font_family(theme.FONT_MONO)
                .text_color(theme.TEXT_DIM)
                .tooltip(move |_, cx| cx.new(|_| MeterTooltip(detail.clone())).into())
                .child(context_ring(percent))
                .children(label)
                .into_any_element(),
        )
    }

    pub(super) fn render_usage_meters(&self) -> Option<gpui::Div> {
        if self.model.is_none() && self.provider.is_none() {
            return None;
        }
        let theme = Theme::global();
        let mut row = div()
            .debug_selector(|| "panel-usage".into())
            .flex()
            .min_w_0()
            .items_center()
            .gap_2()
            .flex_nowrap()
            .overflow_hidden();
        // Subscription quota lives in the method pill's hover card. Only
        // per-token spend stays inline.
        if let Some((cost, turns)) = self.session_api_cost() {
            let detail = if jcode_desktop_i18n::is_zh() {
                format!(
                    "{}：本次会话估算的 API 花费，按 {} 次已报告响应的标价计算。非账单。",
                    serving_account_label(
                        self.provider.as_deref(),
                        self.auth_method.as_deref(),
                        self.account_label.as_deref()
                    ),
                    turns,
                )
            } else {
                format!(
                    "{}: estimated API spend for this session, priced from {turns} reported response{} at list rates. Not a bill.",
                    serving_account_label(
                        self.provider.as_deref(),
                        self.auth_method.as_deref(),
                        self.account_label.as_deref()
                    ),
                    if turns == 1 { "" } else { "s" },
                )
            };
            row = row.child(
                div()
                    .id("panel-api-cost")
                    .debug_selector(|| "panel-api-cost".into())
                    .flex_none()
                    .h(crate::ui_scale::px(22.))
                    .flex()
                    .items_center()
                    .text_color(theme.TEXT_DIM)
                    .tooltip(move |_, cx| cx.new(|_| MeterTooltip(detail.clone())).into())
                    .child(format_cost(cost)),
            );
        }
        Some(row)
    }

    /// Quota for the active subscription credential or discovered Magpie relay,
    /// for the method pill's hover card. `None` on per-token routes or when
    /// nothing is known.
    pub(super) fn limits_summary(&self, cx: &App) -> Option<LimitsSummary> {
        if self.model.is_none() && self.provider.is_none() {
            return None;
        }
        // Local account snapshots cannot describe credentials on a remote host.
        let account = if crate::harness::remote_host(&self.session_id).is_none() {
            cx.try_global::<StatusAccounts>().and_then(|snapshot| {
                active_account(
                    &snapshot.0,
                    self.provider.as_deref(),
                    self.auth_method.as_deref(),
                )
            })
        } else {
            None
        };
        if let Some(account) = account.filter(|account| account.is_relay_quota_only()) {
            if let Some(report) = account.report_for_model(self.model.as_deref()) {
                if !report.limits.is_empty() {
                    return Some(LimitsSummary::Limits(report.limits.clone()));
                }
                if let Some(reason) = report.usage_error() {
                    return Some(LimitsSummary::Unavailable(reason.to_string()));
                }
            }
            let limits = account.active_limits();
            if let Some(limits) = limits.filter(|limits| !limits.is_empty()) {
                return Some(LimitsSummary::Limits(limits.to_vec()));
            }
            return None;
        }
        // Per-token routes have no quota.
        if metered_source_key(self.provider.as_deref(), self.auth_method.as_deref()).is_some() {
            return None;
        }
        let limits = account.and_then(Account::active_limits);
        if let Some(limits) = limits.filter(|limits| !limits.is_empty()) {
            return Some(LimitsSummary::Limits(limits.to_vec()));
        }
        // A subscription login whose quota fetch failed says so rather than
        // silently omitting its meters.
        account
            .and_then(Account::active_report)
            .and_then(crate::accounts::UsageReport::usage_error)
            .map(|reason| LimitsSummary::Unavailable(reason.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[gpui::test]
    fn context_meter_uses_prompt_occupancy_not_billing_totals(cx: &mut gpui::TestAppContext) {
        let (_, vcx) = cx.add_window_view(|_, cx| {
            let mut workspace =
                crate::workspace::Workspace::for_test(crate::learning::Coach::new(), cx);
            workspace.push_test_panel("usage-session", cx);
            workspace.test_panel(0).unwrap().update(cx, |panel, cx| {
                for (provider, input, read, write, expected) in [
                    ("openai", 100_000, Some(28_000), None, 100_000),
                    ("anthropic", 10_000, Some(80_000), Some(5_000), 95_000),
                    ("openai", 5_000, None, None, 5_000),
                ] {
                    panel.provider = Some(provider.into());
                    panel.apply(
                        &ApiEvent::TokenUsage {
                            session_id: "usage-session".into(),
                            input,
                            output: 8_000,
                            cache_read_input: read,
                            prompt_tokens: None,
                            cache_creation_input: write,
                            cache_write_ttls: None,
                            pricing: None,
                            effective_budget: None,
                        },
                        cx,
                    );
                    assert_eq!(panel.context_tokens, Some(expected));
                }
            });
            workspace
        });
        vcx.run_until_parked();
    }

    #[test]
    fn active_limits_match_credentials_not_model_family() {
        let mut accounts = crate::accounts::parse(r#"{"providers":[{"id":"openai","status":"available"},{"id":"openai-api","status":"available"},{"id":"openrouter","status":"available"}]}"#).unwrap();
        accounts[0].limits.push(UsageLimit {
            name: "5 hour".into(),
            usage_percent: 25.,
            reset_in: Some("2h".into()),
        });
        assert_eq!(
            active_limits(&accounts, Some("openai"), Some("oauth"))
                .unwrap()
                .len(),
            1
        );
        assert!(
            active_limits(&accounts, Some("openai"), Some("api key"))
                .unwrap()
                .is_empty()
        );
        assert!(
            active_limits(&accounts, Some("openrouter"), Some("api key"))
                .unwrap()
                .is_empty()
        );
        assert!(active_limits(&accounts, Some("openai"), None).is_none());
        assert!(active_limits(&accounts, None, None).is_none());
    }

    #[gpui::test]
    fn status_rows_wrap_with_bounded_height_and_visible_controls(cx: &mut gpui::TestAppContext) {
        let (workspace, vcx) = cx.add_window_view(|_, cx| {
            let mut workspace =
                crate::workspace::Workspace::for_test(crate::learning::Coach::new(), cx);
            workspace.push_test_panel("fixed-status-row", cx);
            workspace
        });
        let panel = workspace.read_with(vcx, |workspace, _| workspace.test_panel(0).unwrap());
        let handle = vcx.update(|window, _| window.window_handle());
        for width in [1440., 640., 400., 320.] {
            vcx.simulate_window_resize(handle, gpui::size(px(width), px(600.)));
            for populated in [false, true] {
                for status in [
                    "idle",
                    "running_tools",
                    "disconnected with a long status message",
                ] {
                    panel.update(vcx, |panel, cx| {
                        panel.model = populated.then(|| "a-very-long-model-name".repeat(4));
                        panel.provider = populated.then(|| "openai".into());
                        panel.auth_method = populated.then(|| "oauth".into());
                        panel.working_dir = Some("/a/very/long/working/directory".repeat(4));
                        panel.reasoning_effort = Some("high".into());
                        panel.status = status.into();
                        cx.notify();
                    });
                    vcx.run_until_parked();
                    let row = vcx.debug_bounds("panel-meta").expect("status row");
                    // Three bounded groups may wrap, but long metadata/status
                    // text must never create unbounded footer height.
                    assert!(
                        row.size.height >= px(22.) && row.size.height <= px(90.),
                        "width={width}, status={status}: {row:?}"
                    );
                    for selector in ["panel-build", "panel-status", "panel-usage"] {
                        if let Some(child) = vcx.debug_bounds(selector) {
                            assert!(child.top() >= row.top(), "{selector}: {child:?}");
                            assert!(child.bottom() <= row.bottom(), "{selector}: {child:?}");
                        }
                    }
                }
            }
        }
    }

    #[gpui::test]
    fn footer_meters_paint_and_follow_credential_switches(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            let mut accounts = crate::accounts::parse(r#"{"providers":[{"id":"openai","status":"available"},{"id":"openai-api","status":"available"}]}"#).unwrap();
            accounts[0].limits = vec![
                UsageLimit { name: "5 hour".into(), usage_percent: 25., reset_in: Some("2h".into()) },
                UsageLimit { name: "Weekly".into(), usage_percent: 75., reset_in: Some("3d".into()) },
            ];
            cx.set_global(StatusAccounts(accounts));
        });
        let (workspace, vcx) = cx.add_window_view(|_, cx| {
            let mut workspace =
                crate::workspace::Workspace::for_test(crate::learning::Coach::new(), cx);
            workspace.push_test_panel("usage-session", cx);
            let panel = workspace.test_panel(0).unwrap();
            panel.update(cx, |panel, _| {
                panel.provider = Some("openai".into());
                panel.auth_method = Some("oauth".into());
                panel.model = Some("gpt-5.6-sol".into());
                panel.context_tokens = Some(100_000);
            });
            workspace
        });
        vcx.run_until_parked();
        let bounds = vcx.debug_bounds("panel-context-meter").unwrap();
        assert!(bounds.size.width > px(0.) && bounds.size.height > px(0.));
        // Quota bars live in the method pill's hover card, not the pill row.
        assert!(vcx.debug_bounds("panel-limit-0").is_none());
        let summary = workspace.update(vcx, |workspace, cx| {
            workspace.test_panel(0).unwrap().read(cx).limits_summary(cx)
        });
        let Some(LimitsSummary::Limits(limits)) = summary else {
            panic!("expected limits, got {summary:?}");
        };
        assert_eq!(limits.len(), 2);
        let handle = vcx.update(|window, _| window.window_handle());
        vcx.simulate_window_resize(handle, gpui::size(px(640.), px(480.)));
        vcx.run_until_parked();
        let context = vcx.debug_bounds("panel-context-meter").unwrap();
        let login = vcx.debug_bounds("panel-login").unwrap();
        assert!(vcx.debug_bounds("panel-model").unwrap().size.width > px(20.));
        // The context ring rides in the composer's pill row, after the method.
        assert!(login.right() <= context.left());
        assert!((f32::from(context.center().y - login.center().y)).abs() < 1.);
        workspace.update(vcx, |workspace, cx| {
            workspace.test_panel(0).unwrap().update(cx, |panel, cx| {
                panel.auth_method = Some("api key".into());
                // No catalog (static or cached) prices this id.
                panel.model = Some("unpriced-desktop-test-model".into());
                cx.notify();
            });
        });
        vcx.run_until_parked();
        assert_eq!(
            workspace.update(vcx, |workspace, cx| {
                workspace.test_panel(0).unwrap().read(cx).limits_summary(cx)
            }),
            None
        );
        // Unpriced API routes stay honest: no fake $0 and no "Limits" label.
        assert!(vcx.debug_bounds("panel-limits-unavailable").is_none());
        assert!(vcx.debug_bounds("panel-api-cost").is_none());
        // Priced API routes show session spend instead of quota limits.
        workspace.update(vcx, |workspace, cx| {
            workspace.test_panel(0).unwrap().update(cx, |panel, cx| {
                panel.provider = Some("anthropic".into());
                panel.model = Some("claude-sonnet-4-5".into());
                *panel.items = vec![Item::ResponseStats(response_stats::ResponseStats {
                    input_tokens: Some(1_000_000),
                    output_tokens: Some(100_000),
                    ..Default::default()
                })];
                assert_eq!(panel.session_api_cost(), Some((4.5, 1)));
                // Rebuilding stamps the frozen row cost; reads stay O(1).
                panel.rebuild_cached_api_cost();
                assert!(panel.cached_api_cost_valid);
                assert_eq!(panel.session_api_cost(), Some((4.5, 1)));
                cx.notify();
            });
        });
        vcx.run_until_parked();
        assert!(vcx.debug_bounds("panel-api-cost").is_some());
        assert!(vcx.debug_bounds("panel-limits-unavailable").is_none());
        assert!(vcx.debug_bounds("panel-context-ring").is_some());
    }

    #[gpui::test]
    fn claude_oauth_limits_paint_with_daemon_display_name(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            let mut accounts = crate::accounts::parse(
                r#"{"providers":[{"id":"claude","status":"available","auth_kind":"OAuth"},{"id":"anthropic-api","status":"available","auth_kind":"API key"}]}"#,
            )
            .unwrap();
            crate::accounts::merge_usage_for_tests(
                &mut accounts,
                r#"{"providers":[{"provider_name":"Anthropic (Claude) (j***5@gmail.com)","limits":[{"name":"5-hour window","usage_percent":1.0,"reset_in":"3h 56m"},{"name":"7-day window","usage_percent":15.0,"reset_in":"1d 13h"}],"extra_info":[],"error":null}]}"#,
            );
            cx.set_global(StatusAccounts(accounts));
        });
        let (workspace, vcx) = cx.add_window_view(|_, cx| {
            let mut workspace =
                crate::workspace::Workspace::for_test(crate::learning::Coach::new(), cx);
            workspace.push_test_panel("claude-session", cx);
            workspace.test_panel(0).unwrap().update(cx, |panel, _| {
                // The daemon reports `Claude`, not the canonical `claude` id.
                panel.provider = Some("Claude".into());
                panel.auth_method = Some("oauth".into());
                panel.model = Some("claude-opus-4-5".into());
            });
            workspace
        });
        vcx.run_until_parked();
        let summary = workspace.update(vcx, |workspace, cx| {
            workspace.test_panel(0).unwrap().read(cx).limits_summary(cx)
        });
        assert!(matches!(summary, Some(LimitsSummary::Limits(ref limits)) if limits.len() == 2));
    }

    #[gpui::test]
    fn throttled_claude_oauth_quota_says_limits_are_unavailable(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            let mut accounts = crate::accounts::parse(
                r#"{"providers":[{"id":"claude","status":"available","auth_kind":"OAuth"}]}"#,
            )
            .unwrap();
            crate::accounts::merge_usage_for_tests(
                &mut accounts,
                r#"{"providers":[{"provider_name":"Anthropic (Claude) (j***5@gmail.com)","limits":[],"error":"Usage API error (429 Too Many Requests): {}"}]}"#,
            );
            cx.set_global(StatusAccounts(accounts));
        });
        let (workspace, vcx) = cx.add_window_view(|_, cx| {
            let mut workspace =
                crate::workspace::Workspace::for_test(crate::learning::Coach::new(), cx);
            workspace.push_test_panel("claude-session", cx);
            workspace.test_panel(0).unwrap().update(cx, |panel, _| {
                panel.provider = Some("anthropic".into());
                panel.auth_method = Some("oauth".into());
                panel.model = Some("claude-opus-4-5".into());
            });
            workspace
        });
        vcx.run_until_parked();
        let summary = workspace.update(vcx, |workspace, cx| {
            workspace.test_panel(0).unwrap().read(cx).limits_summary(cx)
        });
        assert!(
            matches!(summary, Some(LimitsSummary::Unavailable(_))),
            "{summary:?}"
        );
    }

    #[gpui::test]
    fn magpie_relay_limits_summary_follows_active_model_upstream(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            let mut accounts = crate::accounts::parse(
                r#"{"providers":[{"id":"openai","status":"available","auth_kind":"OAuth"}]}"#,
            )
            .unwrap();
            crate::accounts::merge_usage_for_tests(
                &mut accounts,
                r#"{"providers":[
                    {
                        "provider_name": "Antigravity (q***4@gmail.com) [Magpie] ✦",
                        "limits": [
                            {"name": "Gemini · 7 days", "usage_percent": 47.8, "reset_in": "3d 1h"},
                            {"name": "Claude & GPT · 7 days", "usage_percent": 50.6, "reset_in": "2d 1h"}
                        ],
                        "extra_info": [
                            ["Magpie relay", "magpie"],
                            ["Magpie provider", "agy-cli"],
                            ["Magpie kind", "subscription"]
                        ]
                    },
                    {
                        "provider_name": "OpenCode Go [Magpie]",
                        "limits": [
                            {"name": "5 hours", "usage_percent": 1.0, "reset_in": "3h 5m"}
                        ],
                        "extra_info": [
                            ["Magpie relay", "magpie"],
                            ["Magpie provider", "opencode-go"],
                            ["Magpie kind", "plan"]
                        ]
                    }
                ]}"#,
            );
            cx.set_global(StatusAccounts(accounts));
        });
        let (workspace, vcx) = cx.add_window_view(|_, cx| {
            let mut workspace =
                crate::workspace::Workspace::for_test(crate::learning::Coach::new(), cx);
            workspace.push_test_panel("magpie-session", cx);
            workspace.test_panel(0).unwrap().update(cx, |panel, _| {
                panel.provider = Some("magpie".into());
                panel.auth_method = Some("openai-compatible:magpie".into());
                panel.model = Some("opencode-go/glm-5".into());
            });
            workspace
        });
        vcx.run_until_parked();
        let summary = workspace.update(vcx, |workspace, cx| {
            workspace.test_panel(0).unwrap().read(cx).limits_summary(cx)
        });
        assert!(
            matches!(summary, Some(LimitsSummary::Limits(ref limits)) if limits.len() == 1 && limits[0].name == "5 hours"),
            "{summary:?}"
        );

        workspace.update(vcx, |workspace, cx| {
            workspace.test_panel(0).unwrap().update(cx, |panel, cx| {
                panel.model = Some("agy-cli/gemini-4-neon".into());
                cx.notify();
            });
        });
        vcx.run_until_parked();
        let summary = workspace.update(vcx, |workspace, cx| {
            workspace.test_panel(0).unwrap().read(cx).limits_summary(cx)
        });
        assert!(
            matches!(summary, Some(LimitsSummary::Limits(ref limits)) if limits.len() == 2 && limits[0].name == "Gemini · 7 days"),
            "{summary:?}"
        );
    }

    #[test]
    fn metered_source_keys_only_for_per_token_routes() {
        assert_eq!(
            metered_source_key(Some("anthropic"), Some("api key")).as_deref(),
            Some("claude:api-key")
        );
        assert_eq!(
            metered_source_key(Some("openai"), Some("api key")).as_deref(),
            Some("openai:api-key")
        );
        assert_eq!(
            metered_source_key(Some("openrouter"), None).as_deref(),
            Some("openrouter")
        );
        assert_eq!(metered_source_key(Some("anthropic"), Some("oauth")), None);
        assert_eq!(metered_source_key(Some("openai"), Some("oauth")), None);
        assert_eq!(metered_source_key(Some("copilot"), None), None);
        assert_eq!(metered_source_key(None, Some("api key")), None);
        // Named OpenAI-compatible relays: bare profile id as provider,
        // route id or a custom API credential as auth.
        assert_eq!(
            metered_source_key(Some("magpie"), Some("openai-compatible:magpie")).as_deref(),
            Some("openai-compatible:magpie")
        );
        assert_eq!(
            metered_source_key(Some("magpie"), Some("api key")).as_deref(),
            Some("openai-compatible:magpie")
        );
        assert_eq!(
            metered_source_key(Some("magpie"), Some("custom-api-token")).as_deref(),
            Some("openai-compatible:magpie")
        );
        assert_eq!(
            metered_source_key(Some("openai-compatible:magpie"), None).as_deref(),
            Some("openai-compatible:magpie")
        );
        // Subscription credentials stay quota-only, never a USD bill.
        assert_eq!(metered_source_key(Some("magpie"), Some("oauth")), None);
        assert_eq!(metered_source_key(Some("openai"), Some("chatgpt")), None);
        assert_eq!(
            metered_source_key(Some("anthropic"), Some("claude subscription")),
            None
        );
        assert_eq!(metered_source_key(Some("magpie"), None), None);
    }

    #[gpui::test]
    fn frozen_turn_cost_survives_model_switch_and_cache_resets_on_clear(
        cx: &mut gpui::TestAppContext,
    ) {
        let (workspace, vcx) = cx.add_window_view(|_, cx| {
            let mut workspace =
                crate::workspace::Workspace::for_test(crate::learning::Coach::new(), cx);
            workspace.push_test_panel("cost-freeze", cx);
            workspace
        });
        let panel = workspace.read_with(vcx, |w, _| w.test_panel(0).unwrap());
        panel.update(vcx, |panel, cx| {
            panel.items.clear();
            panel.provider = Some("anthropic".into());
            panel.auth_method = Some("api key".into());
            panel.model = Some("claude-sonnet-4-5".into());
            let mut stats = response_stats::ResponseStats {
                input_tokens: Some(1_000_000),
                output_tokens: Some(100_000),
                ..Default::default()
            };
            panel.accumulate_turn_api_cost(&mut stats);
            assert_eq!(stats.cost_usd, Some(4.5));
            panel.items.push(Item::ResponseStats(stats));
            assert!(panel.cached_api_cost_valid);
            assert_eq!(panel.session_api_cost(), Some((4.5, 1)));
            // A mid-session switch (even to a subscription route) must
            // never reprice the frozen turn with the new model.
            panel.provider = Some("openai".into());
            panel.auth_method = Some("oauth".into());
            panel.model = Some("gpt-5.6-sol".into());
            assert_eq!(panel.session_api_cost(), Some((4.5, 1)));
            panel.rebuild_cached_api_cost();
            assert_eq!(panel.session_api_cost(), Some((4.5, 1)));
            assert_eq!(panel.cached_api_cost_turns, 1);
            assert_eq!(panel.cached_api_cost_usd, 4.5);
            // Clearing the conversation drops the frozen spend; the
            // subscription route then reports no USD cost at all.
            panel.items.clear();
            panel.reset_cached_api_cost();
            assert_eq!(panel.cached_api_cost_turns, 0);
            assert_eq!(panel.session_api_cost(), None);
            cx.notify();
        });
        vcx.run_until_parked();
    }

    #[gpui::test]
    fn context_meter_prefers_daemon_reported_context_window(cx: &mut gpui::TestAppContext) {
        let (workspace, vcx) = cx.add_window_view(|_, cx| {
            let mut workspace =
                crate::workspace::Workspace::for_test(crate::learning::Coach::new(), cx);
            workspace.push_test_panel("context-window", cx);
            workspace
        });
        let panel = workspace.read_with(vcx, |w, _| w.test_panel(0).unwrap());
        panel.update(vcx, |panel, cx| {
            panel.provider = Some("magpie".into());
            panel.auth_method = Some("openai-compatible:magpie".into());
            // Unknown to the static table: only a daemon-reported window
            // can produce a percentage label.
            panel.model = Some("mystery-relay-model".into());
            panel.context_tokens = Some(500_000);
            cx.notify();
        });
        vcx.run_until_parked();
        let unlabelled = vcx.debug_bounds("panel-context-meter").unwrap();
        panel.update(vcx, |panel, cx| {
            panel.context_window = Some(1_000_000);
            cx.notify();
        });
        vcx.run_until_parked();
        let labelled = vcx.debug_bounds("panel-context-meter").unwrap();
        assert!(
            labelled.size.width > unlabelled.size.width,
            "daemon context_window must add the percentage label: {unlabelled:?} -> {labelled:?}"
        );
    }

    #[test]
    fn cost_labels_and_ring_paths_are_bounded() {
        assert_eq!(format_cost(0.), "$0.00");
        assert_eq!(format_cost(0.004), "<$0.01");
        assert_eq!(format_cost(0.123), "$0.123");
        assert_eq!(format_cost(12.345), "$12.35");
        let center = gpui::point(px(10.), px(10.));
        assert!(ring_path(center, 6., 3., 0.).is_none());
        for fraction in [0.01, 0.25, 0.5, 0.75, 0.999, 1.0, 2.0] {
            assert!(ring_path(center, 6., 3., fraction).is_some(), "{fraction}");
        }
    }
}
