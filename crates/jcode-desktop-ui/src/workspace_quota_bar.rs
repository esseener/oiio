//! Subscription quota monitor: a compact pill in the workspace tab row (and
//! in single-panel headers) plus a filterable popover with per-login quota
//! windows, banked resets, and manual refresh.
//!
//! The pill reserves its slot through [`Workspace::quota_pill_width`] so the
//! live session tabs shrink instead of sliding underneath it. The popover
//! never blends logins: an account with several usage reports renders each
//! report (marked active by the CLI with a trailing star) separately.
use super::*;

use crate::config::QuotaDisplayMode;

use std::time::{SystemTime, UNIX_EPOCH};

/// Whether a pill click arriving right after a click-outside dismissal is
/// the second half of the same gesture and must be swallowed.
const CLICK_DISMISS_DEBOUNCE: Duration = Duration::from_millis(220);

pub(super) fn is_zh() -> bool {
    jcode_desktop_i18n::is_zh()
}

/// English preserves the upstream copy verbatim; Chinese returns the translation.
pub(super) fn zh_text(en: &'static str, zh: &'static str) -> &'static str {
    if is_zh() { zh } else { en }
}

/// Whether the manual refresh button should show its busy caption.
///
/// Busy lasts until the harness completes this window's generation (or any
/// generation, when this window did not start one). A snapshot that arrives
/// for other reasons never clears it, and elapsed time alone never does.
pub(super) fn manual_refresh_busy(
    local_generation: Option<u64>,
    in_flight_generation: Option<u64>,
) -> bool {
    match (local_generation, in_flight_generation) {
        (Some(local), Some(in_flight)) => local == in_flight,
        (Some(_), None) => false,
        (None, Some(_)) => true,
        (None, None) => false,
    }
}

/// One-line result of the most recent manual refresh, shown under the
/// popover header as a quiet capsule. `age_label` is the friendly relative
/// completion time (see `freshness_label_at`).
pub(super) fn manual_refresh_feedback_text(
    outcome: &accounts::ManualRefreshOutcome,
    age_label: &str,
    zh: bool,
) -> String {
    let error = outcome.error.as_deref().unwrap_or("");
    match outcome.kind {
        accounts::ManualRefreshOutcomeKind::Succeeded => {
            let counts = if outcome.has_magpie_summary && outcome.attempted > 0 {
                format!(" · {}/{}", outcome.succeeded, outcome.attempted)
            } else {
                String::new()
            };
            if zh {
                format!("已刷新 · {age_label}{counts}")
            } else {
                format!("Refreshed · {age_label}{counts}")
            }
        }
        accounts::ManualRefreshOutcomeKind::PartiallyFailed => {
            // `attempted == 0` happens only for the kernel's 0/0/0 terminal
            // row; never render a meaningless `0/0` count for it.
            let counts = if outcome.attempted > 0 {
                if zh {
                    format!("（{}/{}）", outcome.succeeded, outcome.attempted)
                } else {
                    format!(" ({}/{})", outcome.succeeded, outcome.attempted)
                }
            } else {
                String::new()
            };
            if zh {
                format!("部分账号刷新失败{counts}：{error}")
            } else {
                format!("Some accounts failed to refresh{counts}: {error}")
            }
        }
        accounts::ManualRefreshOutcomeKind::Failed => {
            if zh {
                format!("上游刷新失败，当前显示缓存数据：{error}")
            } else {
                format!("Upstream refresh failed, showing cached data: {error}")
            }
        }
    }
}

/// Caption explaining that a relay pill/popover figure belongs to the
/// busiest upstream, not to a model bound to this session.
pub(super) fn unrouted_fallback_caption(brand: &str, zh: bool) -> String {
    if zh {
        format!("未绑定当前模型 · 显示最忙上游：{brand}")
    } else {
        format!("No model bound · busiest upstream: {brand}")
    }
}

/// Frosted floating surface for the quota popover and hover card. Glass panels
/// keep the wallpaper blur visible instead of snapping to opaque paper.
fn glass_popover_background(theme: &Theme) -> gpui::Rgba {
    let mut surface = theme.PANEL_BG;
    if surface.a < 1.0 {
        surface.a = surface.a.max(0.95);
    }
    surface
}

/// State for the quota pill and popover, owned by `Workspace`.
pub(super) struct State {
    pub(super) open: bool,
    /// `None` shows every connected/expired account.
    pub(super) selected_provider: Option<String>,
    pub(super) click_dismissed: Option<Instant>,
    pub(super) scroll: ScrollHandle,
    /// Generation of this window's manual refresh, while it is in flight in
    /// the harness tracker. Cleared only when that generation completes, so
    /// an unrelated background snapshot can never end the busy state early.
    pub(super) manual_refresh_generation: Option<u64>,
}

impl Default for State {
    fn default() -> Self {
        Self {
            open: false,
            selected_provider: None,
            click_dismissed: None,
            scroll: ScrollHandle::new(),
            manual_refresh_generation: None,
        }
    }
}

/// Responsive pill slot tiers, shared by the tab row budget math and tests.
/// The slot includes the 8px gap the pill keeps clear of its neighbours.
pub(super) fn quota_pill_width_tier(tab_budget: f32) -> f32 {
    if tab_budget < 160.0 {
        0.0
    } else if tab_budget < 260.0 {
        // Compact pill body (58px) plus its margin.
        66.0
    } else if tab_budget < 460.0 {
        // Full pill body (98px) plus its margin.
        106.0
    } else {
        // Wide pill body (176px) plus its margin: brand, window and used meaning fit.
        184.0
    }
}

pub(super) fn threshold_color(used: f32, theme: &Theme) -> gpui::Rgba {
    if used >= 90.0 {
        theme.ERROR
    } else if used >= 70.0 {
        theme.WARN
    } else {
        theme.ACCENT
    }
}

/// Remaining-charge fill share for a quota bar: the colored fill is what is
/// left, so 0% used fills the whole slot and 100% used leaves it empty.
pub(crate) fn quota_bar_fill_ratio(used_percent: f64) -> f32 {
    ((100.0 - used_percent.clamp(0.0, 100.0)) / 100.0) as f32
}

/// Single-value quota caption in the current display mode (35% used reads
/// as `剩 65%` in Remaining mode).
pub(super) fn quota_mode_label(used: f32, mode: QuotaDisplayMode, zh: bool) -> String {
    let used = used.clamp(0.0, 100.0);
    let remaining = 100.0 - used;
    match mode {
        QuotaDisplayMode::Remaining => {
            if zh {
                format!("剩 {remaining:.0}%")
            } else {
                format!("{remaining:.0}% left")
            }
        }
        QuotaDisplayMode::Used => {
            if zh {
                format!("已用 {used:.0}%")
            } else {
                format!("{used:.0}% used")
            }
        }
    }
}

/// Both-directions detail caption for a limit row, current mode first.
pub(super) fn quota_limit_detail_text(used: f32, mode: QuotaDisplayMode, zh: bool) -> String {
    let used = used.clamp(0.0, 100.0);
    let remaining = 100.0 - used;
    match mode {
        QuotaDisplayMode::Remaining => {
            if zh {
                format!("剩 {remaining:.0}% · 已用 {used:.0}%")
            } else {
                format!("{remaining:.0}% left · {used:.0}% used")
            }
        }
        QuotaDisplayMode::Used => {
            if zh {
                format!("已用 {used:.0}% · 剩 {remaining:.0}%")
            } else {
                format!("{used:.0}% used · {remaining:.0}% left")
            }
        }
    }
}

/// Compact filter-chip caption in the current display mode.
pub(super) fn quota_filter_chip_text(used: f32, mode: QuotaDisplayMode, zh: bool) -> String {
    let used = used.clamp(0.0, 100.0);
    let remaining = 100.0 - used;
    match mode {
        QuotaDisplayMode::Remaining => {
            if zh {
                format!("剩 {remaining:.0}%")
            } else {
                format!("{remaining:.0}% left")
            }
        }
        QuotaDisplayMode::Used => {
            if zh {
                format!("用 {used:.0}%")
            } else {
                format!("{used:.0}% used")
            }
        }
    }
}

/// Short brand name for the pill, filter chips, and tooltip rows.
pub(super) fn short_brand(account: &accounts::Account) -> String {
    if account.id == "magpie" || account.id.starts_with("magpie:") {
        return "Magpie".into();
    }
    match account.id.as_str() {
        "claude" | "anthropic" | "anthropic-api" | "claude-api" => "Claude".into(),
        "openai" | "openai-api" | "chatgpt" => "OpenAI".into(),
        "copilot" | "github-copilot" => "Copilot".into(),
        "gemini" | "gemini-api" | "google" | "code-assist" => "Gemini".into(),
        "antigravity" => "Antigravity".into(),
        "opencode-go" => "OpenCode Go".into(),
        "opencode" => "OpenCode Zen".into(),
        _ => {
            let pretty = accounts::pretty_provider_name(&account.display_name);
            let first = pretty.split_whitespace().next().unwrap_or_default();
            if first.is_empty() {
                let pretty_id = accounts::pretty_provider_name(&account.id);
                pretty_id
                    .split_whitespace()
                    .next()
                    .unwrap_or("Quota")
                    .to_string()
            } else {
                first.to_string()
            }
        }
    }
}

fn effective_limits(account: &accounts::Account) -> &[accounts::UsageLimit] {
    match account.active_limits() {
        Some(limits) if !limits.is_empty() => limits,
        _ => account.limits.as_slice(),
    }
}

/// Whether `needle` occurs in `haystack` (already lowercased) without an
/// alphanumeric neighbour, so `5h` does not match inside `15h`.
fn contains_window_token(haystack: &str, needle: &str) -> bool {
    let bytes = haystack.as_bytes();
    let needle_bytes = needle.as_bytes();
    if needle_bytes.is_empty() || needle_bytes.len() > bytes.len() {
        return false;
    }
    (0..=bytes.len() - needle_bytes.len()).any(|start| {
        if &bytes[start..start + needle_bytes.len()] != needle_bytes {
            return false;
        }
        let before_ok = start == 0 || !bytes[start - 1].is_ascii_alphanumeric();
        let end = start + needle_bytes.len();
        let after_ok = end >= bytes.len() || !bytes[end].is_ascii_alphanumeric();
        before_ok && after_ok
    })
}

/// Stable per-account hide key persisted in `hidden_quota_entries`.
pub(super) fn quota_account_hide_key(account: &accounts::Account) -> String {
    format!("account:{}", account.id)
}

/// Stable per-upstream hide key for a Magpie relay report.
pub(super) fn quota_relay_report_hide_key(
    account: &accounts::Account,
    report: &accounts::UsageReport,
) -> String {
    let slug = report
        .magpie_provider_slug()
        .map(|slug| slug.trim().to_ascii_lowercase())
        .filter(|slug| !slug.is_empty());
    let discriminator = report
        .account_label
        .as_deref()
        .map(|label| label.trim().to_ascii_lowercase())
        .filter(|label| !label.is_empty())
        .or_else(|| {
            slug.as_ref()?;
            let title = report.display_title();
            let without_close = title.trim().strip_suffix(')')?;
            let (_, inner) = without_close.rsplit_once('(')?;
            let inner = inner.trim().to_ascii_lowercase();
            (!inner.is_empty()).then_some(inner)
        });
    let base = slug.unwrap_or_else(|| report.display_title().trim().to_ascii_lowercase());
    let upstream = match discriminator {
        Some(label) => format!("{base}:{label}"),
        None => base,
    };
    format!("relay:{}:{upstream}", account.id)
}

fn quota_entry_is_hidden(hidden: &[String], key: &str) -> bool {
    hidden.iter().any(|entry| entry == key)
}

/// Readable label for a hidden entry in the restore section, resolving
/// against the current accounts when possible.
pub(super) fn hidden_quota_entry_label(key: &str, accounts: &[accounts::Account]) -> String {
    if let Some(id) = key.strip_prefix("account:") {
        if let Some(account) = accounts.iter().find(|account| account.id == id) {
            let name = account.display_name.trim();
            return if name.is_empty() {
                short_brand(account)
            } else {
                name.to_string()
            };
        }
        let pretty = accounts::pretty_provider_name(id);
        let pretty = pretty.trim();
        return if pretty.is_empty() { id.to_string() } else { pretty.to_string() };
    }
    if let Some(rest) = key.strip_prefix("relay:") {
        let (account_id, upstream) = rest.split_once(':').unwrap_or((rest, ""));
        if let Some(account) = accounts.iter().find(|account| account.id == account_id) {
            if let Some(report) = account
                .usage_reports
                .iter()
                .find(|report| quota_relay_report_hide_key(account, report) == key)
            {
                return format!("Magpie · {}", report.display_title());
            }
        }
        let (upstream_first, extra) = upstream
            .split_once(':')
            .map(|(head, tail)| (head.trim(), Some(tail.trim()).filter(|s| !s.is_empty())))
            .unwrap_or((upstream.trim(), None));
        if upstream_first.is_empty() {
            return "Magpie".into();
        }
        let pretty = accounts::pretty_provider_name(upstream_first);
        let pretty = pretty.trim();
        let name = if pretty.is_empty() { upstream_first } else { pretty };
        return match extra {
            Some(detail) => format!("Magpie · {name} ({detail})"),
            None => format!("Magpie · {name}"),
        };
    }
    let tail = key.rsplit(':').next().unwrap_or(key).trim();
    if tail.is_empty() {
        key.to_string()
    } else {
        tail.to_string()
    }
}

/// Clone the accounts the pill, tooltip and popover may show: hidden
/// accounts are dropped, hidden relay upstreams are filtered out, and a
/// relay left with no visible reports is excluded entirely.
pub(super) fn visible_quota_accounts(
    accounts: &[accounts::Account],
    hidden: &[String],
) -> Vec<accounts::Account> {
    let mut visible = Vec::new();
    for account in accounts {
        if quota_entry_is_hidden(hidden, &quota_account_hide_key(account)) {
            continue;
        }
        let mut account = account.clone();
        if account.is_relay_quota_only() && !account.usage_reports.is_empty() {
            let keys: Vec<String> = account
                .usage_reports
                .iter()
                .map(|report| quota_relay_report_hide_key(&account, report))
                .collect();
            let mut kept: Vec<accounts::UsageReport> = account
                .usage_reports
                .into_iter()
                .zip(keys)
                .filter(|(_, key)| !quota_entry_is_hidden(hidden, key))
                .map(|(report, _)| report)
                .collect();
            // A stale sibling sign-in (renewal notice) for a provider that
            // also has a healthy active report must not render as its own
            // card or override the live quota in the popover.
            let active_slugs: Vec<String> = kept
                .iter()
                .filter(|report| report.is_active() && !report.has_stale_sign_in_notice())
                .filter_map(|report| report.magpie_provider_slug())
                .map(|slug| slug.trim().to_ascii_lowercase())
                .collect();
            if !active_slugs.is_empty() {
                kept.retain(|report| {
                    if report.is_active() {
                        return true;
                    }
                    let Some(slug) = report.magpie_provider_slug() else {
                        return true;
                    };
                    !(active_slugs.contains(&slug.trim().to_ascii_lowercase())
                        && report.has_stale_sign_in_notice())
                });
            }
            account.usage_reports = kept;
            if account.usage_reports.is_empty() {
                continue;
            }
            // Resync top-level limits after pruning (visible copy only).
            // Keep seeded non-empty limits when the active report is
            // Balance-only (empty limits).
            if let Some(active) = account.active_report() {
                if !active.limits.is_empty() {
                    account.limits = active.limits.clone();
                }
            }
        }
        visible.push(account);
    }
    visible
}

/// Brand name for a routed upstream slug (`agy-cli`, `opencode-go`, ...).
fn brand_for_upstream_slug(slug: &str) -> String {
    match slug.trim().to_ascii_lowercase().as_str() {
        "agy-cli" | "agy" | "antigravity" => "Antigravity".into(),
        "opencode-go" => "OpenCode Go".into(),
        "opencode" => "OpenCode Zen".into(),
        other => accounts::pretty_provider_name(other)
            .split_whitespace()
            .next()
            .unwrap_or("Magpie")
            .to_string(),
    }
}

fn report_matches_candidates(report: &accounts::UsageReport, candidates: &[String]) -> bool {
    report
        .magpie_provider_slug()
        .is_some_and(|slug| accounts::magpie_slug_matches(slug, candidates))
}

/// Relay account id for a Magpie-routed session (`magpie:opencode-go/...`,
/// `magpie:agy-cli/...`, or provider `magpie` with such a model) when the
/// relay carries a live report for that exact upstream. Returns `None`
/// when no live relay upstream matches, so callers can fall back to the
/// dedicated local account instead of showing an unrelated upstream
/// (for example WorkBuddy) in the pill.
pub(super) fn routed_magpie_account_id(
    accounts: &[accounts::Account],
    provider: Option<&str>,
    model: Option<&str>,
) -> Option<String> {
    let combined = format!(
        "{} {}",
        provider.unwrap_or_default(),
        model.unwrap_or_default()
    )
    .to_ascii_lowercase();
    if !combined.contains("magpie") {
        return None;
    }
    let candidates = model_upstream_candidates_for_route(provider, model);
    if candidates.is_empty() {
        return None;
    }
    accounts
        .iter()
        .filter(|account| account.is_relay_quota_only() && account.available())
        .find(|account| {
            account
                .report_for_model(model)
                .is_some_and(|report| {
                    report_matches_candidates(report, &candidates)
                        && (!report.limits.is_empty() || report.balance_summary().is_some())
                })
        })
        .map(|account| account.id.clone())
}

fn model_upstream_candidates_for_route(
    provider: Option<&str>,
    model: Option<&str>,
) -> Vec<String> {
    if let Some(model) = model {
        let candidates = accounts::model_upstream_candidates(model);
        if !candidates.is_empty() {
            return candidates;
        }
    }
    // Provider may itself carry the routed upstream (`magpie:opencode-go`).
    provider
        .map(accounts::model_upstream_candidates)
        .unwrap_or_default()
}

/// Short window tag for the wide pill, e.g. `5h`, weekly or monthly.
pub(super) fn short_window_tag(limit_name: &str, zh: bool) -> String {
    let lower = limit_name.to_ascii_lowercase();
    if contains_window_token(&lower, "5h")
        || lower.contains("5 hour")
        || lower.contains("5-hour")
        || lower.contains("five hour")
    {
        "5h".to_string()
    } else if lower.contains("weekly")
        || contains_window_token(&lower, "7d")
        || lower.contains("7 day")
        || lower.contains("7-day")
        || lower.contains("seven day")
    {
        if zh { "周".into() } else { "Wk".into() }
    } else if lower.contains("monthly") || contains_window_token(&lower, "30d") {
        if zh { "月".into() } else { "Mo".into() }
    } else if lower.contains("daily") || contains_window_token(&lower, "24h") {
        if zh { "日".into() } else { "1d".into() }
    } else if lower.contains("session") {
        if zh { "会话".into() } else { "Sess".into() }
    } else {
        String::new()
    }
}

/// Human brand for a single Magpie upstream report, never the vague
/// blanket relay name when the upstream is recognizable.
pub(super) fn relay_brand_for_report(report: &accounts::UsageReport) -> String {
    if let Some(id) = report.logo_provider_id() {
        return match id {
            "antigravity" => "Antigravity".into(),
            "openai" => "OpenAI".into(),
            "claude" => "Claude".into(),
            "gemini" => "Gemini".into(),
            "copilot" => "Copilot".into(),
            "cursor" => "Cursor".into(),
            "openrouter" => "OpenRouter".into(),
            "deepseek" => "DeepSeek".into(),
            "xai" => "XAI".into(),
            "kimi" => "Kimi".into(),
            other => {
                let pretty = accounts::pretty_provider_name(other);
                pretty
                    .split_whitespace()
                    .next()
                    .unwrap_or("Magpie")
                    .to_string()
            }
        };
    }
    let title = report.display_title();
    // Two-word brands must not be truncated to their first word.
    let lower_title = title.to_ascii_lowercase();
    if lower_title.starts_with("opencode go") {
        return "OpenCode Go".into();
    }
    if lower_title.starts_with("opencode zen") {
        return "OpenCode Zen".into();
    }
    let first = title
        .split_whitespace()
        .next()
        .unwrap_or_default()
        .trim_matches(|c: char| !c.is_alphanumeric());
    if first.is_empty() {
        "Magpie".into()
    } else {
        first.to_string()
    }
}

fn max_limit_by_usage<'a>(
    limits: &[&'a accounts::UsageLimit],
) -> Option<&'a accounts::UsageLimit> {
    let mut best: Option<&accounts::UsageLimit> = None;
    for &limit in limits {
        if !limit.usage_percent.is_finite() {
            continue;
        }
        match best {
            Some(current) if current.usage_percent >= limit.usage_percent => {}
            _ => best = Some(limit),
        }
    }
    best
}

/// Brand plus the busiest limit (name and percent) a pill should speak for.
/// Relay accounts resolve to their visible, model-matched upstream first, and
/// multi-pool providers (such as Antigravity's Gemini vs Claude & GPT buckets)
/// narrow to the active model's pool when known.
pub(super) struct PillBrandLimit {
    pub(super) brand: String,
    pub(super) limit: Option<(String, f32)>,
    /// True when no model is routed and the figure is the busiest visible
    /// upstream rather than the current session model's own quota. The
    /// brand still names that upstream; callers label the fallback so the
    /// percent is not mistaken for the bound model's.
    pub(super) unrouted_fallback: bool,
}

pub(super) fn pill_brand_and_limit_detailed(
    account: &accounts::Account,
    active_model: Option<&str>,
    hidden: &[String],
) -> PillBrandLimit {
    if account.is_relay_quota_only() {
        let visible_reports: Vec<&accounts::UsageReport> = account
            .usage_reports
            .iter()
            .filter(|report| {
                !quota_entry_is_hidden(hidden, &quota_relay_report_hide_key(account, report))
            })
            .collect();
        let candidates = active_model
            .map(accounts::model_upstream_candidates)
            .unwrap_or_default();
        let matched = account
            .report_for_model(active_model)
            .filter(|report| {
                !quota_entry_is_hidden(hidden, &quota_relay_report_hide_key(account, report))
            })
            .filter(|report| {
                candidates.is_empty() || report_matches_candidates(report, &candidates)
            });
        // Routed model whose exact upstream is missing from the relay:
        // never fall back to an unrelated upstream (e.g. WorkBuddy).
        // Without a routed model, keep the busiest-visible-upstream pill.
        let report = matched.or_else(|| {
            if candidates.is_empty() {
                visible_reports
                    .iter()
                    .copied()
                    .max_by(|a, b| {
                        a.max_usage_percent()
                            .unwrap_or(f32::MIN)
                            .partial_cmp(&b.max_usage_percent().unwrap_or(f32::MIN))
                            .unwrap_or(std::cmp::Ordering::Equal)
                    })
                    .filter(|report| !report.limits.is_empty())
                    .or_else(|| visible_reports.first().copied())
            } else {
                None
            }
        });
        let brand = report.map(relay_brand_for_report).unwrap_or_else(|| {
            candidates
                .iter()
                .find(|candidate| candidate.as_str() != "magpie")
                .map(|candidate| brand_for_upstream_slug(candidate))
                .unwrap_or_else(|| "Magpie".into())
        });
        let limit = report
            .and_then(|report| {
                let scoped = accounts::limits_for_model(&report.limits, active_model);
                max_limit_by_usage(&scoped)
            })
            .map(|limit| (limit.name.clone(), limit.usage_percent.clamp(0.0, 100.0)));
        let unrouted_fallback = candidates.is_empty() && matched.is_none() && report.is_some();
        return PillBrandLimit {
            brand,
            limit,
            unrouted_fallback,
        };
    }
    let scoped = accounts::limits_for_model(effective_limits(account), active_model);
    let limit = max_limit_by_usage(&scoped).map(|limit| {
        (limit.name.clone(), limit.usage_percent.clamp(0.0, 100.0))
    });
    PillBrandLimit {
        brand: short_brand(account),
        limit,
        unrouted_fallback: false,
    }
}

pub(super) fn pill_brand_and_limit(
    account: &accounts::Account,
    active_model: Option<&str>,
    hidden: &[String],
) -> (String, Option<(String, f32)>) {
    let detailed = pill_brand_and_limit_detailed(account, active_model, hidden);
    (detailed.brand, detailed.limit)
}

/// Pill caption for a numeric quota by width tier: wide shows brand, window
/// and the mode meaning (remaining or used); standard compacts long brands;
/// narrow is bare %.
pub(super) fn format_pill_numeric_label(
    brand: &str,
    limit_name: &str,
    used: f32,
    width: f32,
    mode: QuotaDisplayMode,
    zh: bool,
) -> String {
    let used = used.clamp(0.0, 100.0);
    let remaining = 100.0 - used;
    if width >= 150.0 {
        let window = short_window_tag(limit_name, zh);
        let meaning = match mode {
            QuotaDisplayMode::Remaining => {
                if zh {
                    format!("剩{remaining:.0}%")
                } else {
                    format!("{remaining:.0}% left")
                }
            }
            QuotaDisplayMode::Used => {
                if zh {
                    format!("已用{used:.0}%")
                } else {
                    format!("{used:.0}% used")
                }
            }
        };
        if window.is_empty() {
            format!("{brand} {meaning}")
        } else {
            format!("{brand} {window} {meaning}")
        }
    } else if width >= 90.0 {
        let compact_brand = match brand {
            "Antigravity" => "AGY",
            "OpenCode Go" => "OC Go",
            other => other,
        };
        match mode {
            QuotaDisplayMode::Remaining => {
                if zh {
                    format!("{compact_brand} 剩{remaining:.0}%")
                } else {
                    format!("{compact_brand} {remaining:.0}%")
                }
            }
            QuotaDisplayMode::Used => {
                if zh {
                    format!("{compact_brand} 用{used:.0}%")
                } else {
                    format!("{compact_brand} {used:.0}%")
                }
            }
        }
    } else {
        match mode {
            QuotaDisplayMode::Remaining => format!("{remaining:.0}%"),
            QuotaDisplayMode::Used => format!("{used:.0}%"),
        }
    }
}

/// Whether an account belongs in the quota / error / reset section instead
/// of the quiet connected list.
fn has_quota_card(account: &accounts::Account) -> bool {
    !effective_limits(account).is_empty()
        || account.usage_error().is_some()
        || account.usage_reports.iter().any(|report| {
            !report.limits.is_empty()
                || report.balance_summary().is_some()
                || report.has_error()
                || report.notice().is_some()
        })
        || account.offerable_resets().next().is_some()
        || (account.is_relay_quota_only() && !account.usage_reports.is_empty())
}

fn account_plan_label(account: &accounts::Account) -> Option<String> {
    account
        .active_report()
        .and_then(accounts::UsageReport::plan_label)
        .or_else(|| {
            account
                .usage_reports
                .iter()
                .find_map(accounts::UsageReport::plan_label)
        })
        .map(str::to_string)
}

/// Pick the account the pill speaks for: the active session credential when
/// it can report something, else the connected account closest to a limit,
/// else the first connected or expired account.
pub(super) fn headline_account<'a>(
    accounts: &'a [accounts::Account],
    active_id: Option<&str>,
) -> Option<&'a accounts::Account> {
    if let Some(active) = active_id {
        if let Some(account) = accounts
            .iter()
            .find(|account| account.id == active && account.available())
            && (account.max_usage_percent().is_some()
                || account.usage_error().is_some()
                || (account.is_relay_quota_only() && has_quota_card(account)))
        {
            return Some(account);
        }
    }
    let mut best: Option<&accounts::Account> = None;
    for account in accounts.iter().filter(|account| account.available()) {
        let Some(percent) = account.max_usage_percent() else {
            continue;
        };
        match best {
            Some(current) if current.max_usage_percent().is_some_and(|p| p >= percent) => {}
            _ => best = Some(account),
        }
    }
    if best.is_some() {
        return best;
    }
    accounts
        .iter()
        .find(|account| account.available() || account.status == "expired")
}

fn localize_zh_window_unit(segment: &str, with_window_suffix: bool) -> Option<String> {
    let trimmed = segment.trim();
    let lower = trimmed.to_ascii_lowercase();
    let base = if contains_window_token(&lower, "5h")
        || lower.contains("5 hour")
        || lower.contains("5-hour")
        || lower.contains("five hour")
    {
        Some("5 小时".to_string())
    } else if contains_window_token(&lower, "7d")
        || lower.contains("7 day")
        || lower.contains("7-day")
        || lower.contains("seven day")
    {
        Some("7 天".to_string())
    } else if lower.contains("weekly") {
        Some("每周".to_string())
    } else if lower.contains("monthly") {
        Some("月度".to_string())
    } else if lower.contains("session") {
        Some("会话".to_string())
    } else if lower.contains("daily") {
        Some("每日".to_string())
    } else if let Some(rest) = lower
        .strip_suffix(" hours")
        .or_else(|| lower.strip_suffix(" hour"))
    {
        let digits = rest.trim();
        if !digits.is_empty() && digits.chars().all(|c| c.is_ascii_digit()) {
            Some(format!("{digits} 小时"))
        } else {
            Some("小时".to_string())
        }
    } else if let Some(rest) = lower
        .strip_suffix(" days")
        .or_else(|| lower.strip_suffix(" day"))
    {
        let digits = rest.trim();
        if !digits.is_empty() && digits.chars().all(|c| c.is_ascii_digit()) {
            Some(format!("{digits} 天"))
        } else {
            Some("按天".to_string())
        }
    } else if lower.contains("hour") {
        Some("小时".to_string())
    } else {
        None
    }?;
    if with_window_suffix {
        Some(format!("{base}窗口"))
    } else {
        Some(base)
    }
}

/// Localize a quota window name for Chinese readers, falling back to the
/// reported name for anything unrecognized.
pub(super) fn localized_window_name_with(name: &str, zh: bool) -> String {
    if !zh {
        return name.to_string();
    }
    if let Some((prefix, suffix)) = name.rsplit_once(" · ") {
        let localized = localize_zh_window_unit(suffix, false)
            .unwrap_or_else(|| suffix.trim().to_string());
        return format!("{} · {localized}", prefix.trim());
    }
    localize_zh_window_unit(name, true).unwrap_or_else(|| name.to_string())
}

pub(super) fn localized_window_name(name: &str) -> String {
    localized_window_name_with(name, is_zh())
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

/// Human freshness of the last accounts snapshot for the popover footer.
pub(super) fn freshness_label_at(last_ms: Option<u64>, now_ms: u64, zh: bool) -> String {
    let Some(last_ms) = last_ms else {
        return if zh {
            "等待同步…".into()
        } else {
            "Waiting to sync…".into()
        };
    };
    let elapsed_ms = now_ms.saturating_sub(last_ms);
    if elapsed_ms < 60_000 {
        if zh {
            "刚刚更新".into()
        } else {
            "Just updated".into()
        }
    } else if elapsed_ms < 3_600_000 {
        let minutes = elapsed_ms / 60_000;
        if zh {
            format!("{minutes} 分钟前")
        } else {
            format!("{minutes}m ago")
        }
    } else {
        let hours = elapsed_ms / 3_600_000;
        if zh {
            format!("{hours} 小时前")
        } else {
            format!("{hours}h ago")
        }
    }
}

pub(super) fn freshness_label(last_ms: Option<u64>) -> String {
    freshness_label_at(last_ms, now_unix_ms(), is_zh())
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

/// Crisp 13px circular progress ring: a faint full track, colored used arc.
fn quota_ring(percent: f32, theme: &Theme) -> gpui::AnyElement {
    const SIZE: f32 = 13.;
    let used = percent.clamp(0., 100.);
    let track = theme.INLINE_CODE_BG;
    let arc_color = threshold_color(used, theme);
    div()
        .debug_selector(|| "quota-monitor-ring".into())
        .flex_none()
        .size(px(SIZE))
        .child(
            gpui::canvas(
                |_, _, _| (),
                move |bounds, _, window, _| {
                    let center = bounds.center();
                    let outer = SIZE / 2.;
                    let inner = outer - 2.6;
                    if let Some(track_path) = ring_path(center, outer, inner, 1.) {
                        window.paint_path(track_path, track);
                    }
                    if let Some(arc) = ring_path(center, outer, inner, used / 100.) {
                        window.paint_path(arc, arc_color);
                    }
                },
            )
            .size_full(),
        )
        .into_any_element()
}

fn status_dot(color: gpui::Rgba) -> gpui::AnyElement {
    div()
        .flex_none()
        .size(px(6.0))
        .rounded_full()
        .bg(color)
        .into_any_element()
}

fn account_logo(account: &accounts::Account, size: f32, color: gpui::Rgba) -> gpui::AnyElement {
    match accounts::logo(&account.id) {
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
            .rounded_sm()
            .bg(color.opacity(0.12))
            .text_size(crate::ui_scale::px(size * 0.62))
            .font_weight(gpui::FontWeight::SEMIBOLD)
            .text_color(color)
            .child(accounts::lettermark(&account.display_name))
            .into_any_element(),
    }
}

fn report_logo(report: &accounts::UsageReport, size: f32, color: gpui::Rgba) -> gpui::AnyElement {
    if let Some(bytes) = report.logo_provider_id().and_then(accounts::logo) {
        return gpui::svg()
            .data(bytes)
            .size(px(size))
            .flex_none()
            .text_color(color)
            .into_any_element();
    }
    let title = report.display_title();
    div()
        .size(px(size))
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .rounded_sm()
        .bg(color.opacity(0.12))
        .text_size(crate::ui_scale::px(size * 0.62))
        .font_weight(gpui::FontWeight::SEMIBOLD)
        .text_color(color)
        .child(accounts::lettermark(&title))
        .into_any_element()
}

struct TooltipAccount {
    brand: String,
    limits: Vec<accounts::UsageLimit>,
    balance: Option<String>,
    extra_upstreams: usize,
    warning: Option<String>,
    connected: bool,
}

/// Hover card attached to the pill while the popover is closed.
pub(super) struct QuotaTooltip {
    accounts: Vec<TooltipAccount>,
}

impl QuotaTooltip {
    fn from_accounts_with_model(
        accounts: &[accounts::Account],
        active_model: Option<&str>,
    ) -> Self {
        let hidden = crate::config::hidden_quota_entries();
        let mut rows: Vec<TooltipAccount> = Vec::new();
        for account in accounts {
            if quota_entry_is_hidden(&hidden, &quota_account_hide_key(account)) {
                continue;
            }
            if account.available() {
                if account.is_relay_quota_only() {
                    let visible_reports: Vec<&accounts::UsageReport> = account
                        .usage_reports
                        .iter()
                        .filter(|report| {
                            !quota_entry_is_hidden(
                                &hidden,
                                &quota_relay_report_hide_key(account, report),
                            )
                        })
                        .collect();
                    if !account.usage_reports.is_empty() && visible_reports.is_empty() {
                        continue;
                    }
                    let primary = account
                        .report_for_model(active_model)
                        .filter(|report| {
                            !quota_entry_is_hidden(
                                &hidden,
                                &quota_relay_report_hide_key(account, report),
                            )
                        })
                        .or_else(|| {
                            visible_reports
                                .iter()
                                .copied()
                                .find(|report| !report.limits.is_empty())
                        })
                        .or_else(|| {
                            visible_reports
                                .iter()
                                .copied()
                                .find(|report| report.balance_summary().is_some())
                        })
                        .or_else(|| visible_reports.first().copied());
                    let brand = primary
                        .map(relay_brand_for_report)
                        .unwrap_or_else(|| short_brand(account));
                    let limits = primary
                        .map(|report| report.limits.clone())
                        .unwrap_or_else(|| effective_limits(account).to_vec());
                    let balance = primary
                        .and_then(accounts::UsageReport::balance_summary)
                        .map(|(_, value)| value.to_string());
                    let warning = primary
                        .and_then(accounts::UsageReport::usage_error)
                        .map(|_| zh_text("Quota unavailable", "额度不可用").into());
                    rows.push(TooltipAccount {
                        brand,
                        limits,
                        balance,
                        extra_upstreams: visible_reports.len().saturating_sub(1),
                        warning,
                        connected: true,
                    });
                    continue;
                }
                rows.push(TooltipAccount {
                    brand: short_brand(account),
                    limits: effective_limits(account).to_vec(),
                    balance: account
                        .active_report()
                        .and_then(accounts::UsageReport::balance_summary)
                        .map(|(_, value)| value.to_string()),
                    extra_upstreams: 0,
                    warning: account
                        .usage_error()
                        .map(|_| zh_text("Quota unavailable", "额度不可用").into()),
                    connected: true,
                });
            } else if account.status == "expired" {
                rows.push(TooltipAccount {
                    brand: short_brand(account),
                    limits: Vec::new(),
                    balance: None,
                    extra_upstreams: 0,
                    warning: Some(
                        zh_text("Session expired, sign in again", "登录已过期，请重新登录").into(),
                    ),
                    connected: false,
                });
            }
        }
        Self { accounts: rows }
    }
}

impl Render for QuotaTooltip {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let _render_scope = crate::render_stats::scope("QuotaTooltip");
        let theme = Theme::global();
        let zh = is_zh();
        let mut body: Vec<gpui::AnyElement> = Vec::new();
        let with_limits: Vec<&TooltipAccount> = self
            .accounts
            .iter()
            .filter(|account| {
                account.connected && (!account.limits.is_empty() || account.balance.is_some())
            })
            .take(4)
            .collect();
        if with_limits.is_empty() {
            for account in self.accounts.iter().filter(|account| account.connected) {
                body.push(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(status_dot(theme.OK))
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .text_color(theme.TEXT)
                                .child(format!(
                                    "{} · {}",
                                    account.brand,
                                    zh_text("Connected", "已连接")
                                )),
                        )
                        .into_any_element(),
                );
            }
        } else {
            for account in &with_limits {
                let mut account_body = div().min_w_0().flex().flex_col().gap(px(3.0)).child(
                    div()
                        .min_w_0()
                        .truncate()
                        .text_color(theme.TEXT)
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .child(account.brand.clone()),
                );
                for limit in &account.limits {
                    let used = limit.usage_percent.clamp(0., 100.);
                    let row = div()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap(px(2.0))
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
                                        .child(localized_window_name(&limit.name)),
                                )
                                .when_some(limit.reset_in.as_ref(), |el, reset| {
                                    el.child(
                                        div()
                                            .flex_none()
                                            .text_size(crate::ui_scale::px(9.0))
                                            .text_color(theme.TEXT_FAINT)
                                            .child(reset.clone()),
                                    )
                                })
                                .child(
                                    div()
                                        .flex_none()
                                        .font_family(theme.FONT_MONO)
                                        .text_color(threshold_color(used, &theme))
                                        .child(quota_mode_label(
                                            used,
                                            crate::config::quota_display_mode(),
                                            zh,
                                        )),
                                ),
                        )
                        .child(
                            div()
                                .w_full()
                                .h(px(4.0))
                                .rounded_full()
                                .overflow_hidden()
                                .bg(theme.INLINE_CODE_BG)
                                .child(
                                    div()
                                        .h_full()
                                        .w(relative(quota_bar_fill_ratio(f64::from(used))))
                                        .rounded_full()
                                        .bg(threshold_color(used, &theme)),
                                ),
                        );
                    account_body = account_body.child(row);
                }
                if account.limits.is_empty()
                    && let Some(balance) = &account.balance
                {
                    account_body = account_body.child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .text_color(theme.TEXT_DIM)
                            .child(zh_text("Balance", "余额"))
                            .child(
                                div()
                                    .flex_none()
                                    .font_family(theme.FONT_MONO)
                                    .text_color(theme.TEXT)
                                    .child(balance.clone()),
                            ),
                    );
                }
                if account.extra_upstreams > 0 {
                    account_body = account_body.child(
                        div()
                            .text_size(crate::ui_scale::px(9.5))
                            .text_color(theme.TEXT_FAINT)
                            .child(if zh {
                                format!("另有 {} 个中继上游", account.extra_upstreams)
                            } else {
                                format!("+{} more relay upstreams", account.extra_upstreams)
                            }),
                    );
                }
                body.push(account_body.into_any_element());
            }
        }
        for account in &self.accounts {
            if let Some(warning) = &account.warning {
                body.push(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .text_color(theme.WARN)
                        .child(status_dot(theme.WARN))
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .child(format!("{} · {}", account.brand, warning)),
                        )
                        .into_any_element(),
                );
            }
        }
        if body.is_empty() {
            body.push(
                div()
                    .text_color(theme.TEXT_DIM)
                    .child(zh_text("No connected accounts yet", "暂无已连接账号"))
                    .into_any_element(),
            );
        }
        div()
            .id("quota-monitor-tooltip")
            .debug_selector(|| "quota-monitor-tooltip".into())
            .px_3()
            .py_2()
            .min_w(px(220.))
            .max_w(px(320.))
            .rounded_xl()
            .bg(glass_popover_background(theme))
            .border_1()
            .border_color(theme.PANEL_BORDER_FOCUS)
            .shadow_lg()
            .text_size(crate::ui_scale::px(11.))
            .flex()
            .flex_col()
            .gap_2()
            .child(
                div()
                    .text_color(theme.TEXT)
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .child(zh_text("Subscription Quota", "订阅额度概览")),
            )
            .children(body)
            .child(
                div()
                    .text_size(crate::ui_scale::px(10.))
                    .text_color(theme.TEXT_FAINT)
                    .child(if zh {
                        "点击查看全部详情与手动刷新"
                    } else {
                        "Click for full details & refresh"
                    }),
            )
    }
}

fn mini_badge(label: String, bg: gpui::Rgba, fg: gpui::Rgba) -> gpui::AnyElement {
    div()
        .flex_none()
        .px(px(6.0))
        .h(crate::ui_scale::px(16.0))
        .flex()
        .items_center()
        .rounded_full()
        .bg(bg)
        .text_size(crate::ui_scale::px(9.0))
        .font_weight(gpui::FontWeight::MEDIUM)
        .text_color(fg)
        .whitespace_nowrap()
        .child(label)
        .into_any_element()
}

fn limit_row(limit: &accounts::UsageLimit, theme: &Theme) -> gpui::AnyElement {
    let used = limit.usage_percent.clamp(0., 100.);
    let color = threshold_color(used, theme);
    div()
        .min_w_0()
        .flex()
        .flex_col()
        .gap(px(3.0))
        .child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .min_w_0()
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_size(crate::ui_scale::px(11.0))
                        .text_color(theme.TEXT_DIM)
                        .child(localized_window_name(&limit.name)),
                )
                .when_some(limit.reset_in.as_ref(), |el, reset| {
                    el.child(
                        div()
                            .flex_none()
                            .px(px(6.0))
                            .h(crate::ui_scale::px(16.0))
                            .flex()
                            .items_center()
                            .rounded_full()
                            .bg(theme.INLINE_CODE_BG)
                            .text_size(crate::ui_scale::px(9.0))
                            .text_color(theme.TEXT_DIM)
                            .whitespace_nowrap()
                            .child(if is_zh() {
                                format!("{reset} 后重置")
                            } else {
                                format!("Resets in {reset}")
                            }),
                    )
                })
                .child(
                    div()
                        .flex_none()
                        .font_family(theme.FONT_MONO)
                        .text_size(crate::ui_scale::px(11.0))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(color)
                        .child(quota_limit_detail_text(
                            used,
                            crate::config::quota_display_mode(),
                            is_zh(),
                        )),
                ),
        )
        .child(
            div()
                .w_full()
                .h(px(5.0))
                .rounded_full()
                .overflow_hidden()
                .bg(theme.INLINE_CODE_BG)
                .child(
                    div()
                        .h_full()
                        .w(relative(quota_bar_fill_ratio(f64::from(used))))
                        .rounded_full()
                        .bg(color),
                ),
        )
        .into_any_element()
}

fn report_balance_line(report: &accounts::UsageReport) -> Option<gpui::AnyElement> {
    let theme = Theme::global();
    if let Some((key, value)) = report.balance_summary() {
        let label = if is_zh() && key.eq_ignore_ascii_case("balance") {
            "余额"
        } else {
            key
        };
        return Some(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap_2()
                .min_w_0()
                .text_size(crate::ui_scale::px(10.5))
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .text_color(theme.TEXT_DIM)
                        .child(label.to_string()),
                )
                .child(
                    div()
                        .flex_none()
                        .font_family(theme.FONT_MONO)
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(theme.TEXT)
                        .child(value.to_string()),
                )
                .into_any_element(),
        );
    }
    report.period_amount("Today").map(|amount| {
        div()
            .min_w_0()
            .truncate()
            .text_size(crate::ui_scale::px(10.0))
            .text_color(theme.TEXT_DIM)
            .child(if is_zh() {
                format!("今日约 {amount}")
            } else {
                format!("Today ~{amount}")
            })
            .into_any_element()
    })
}

pub(super) fn format_cached_snapshot_label_with(age: &str, zh: bool) -> String {
    let trimmed = age.trim();
    if !zh {
        return format!("Cached snapshot: {trimmed}");
    }
    if trimmed.eq_ignore_ascii_case("just now") {
        return "快照时间：刚刚".into();
    }
    let localized = trimmed.strip_suffix(" ago").unwrap_or(trimmed).trim();
    if trimmed.ends_with(" ago") && !localized.is_empty() {
        format!("快照时间：{localized} 前")
    } else {
        format!("快照时间：{trimmed}")
    }
}

pub(super) fn localize_quota_notice_with(message: &str, zh: bool) -> String {
    let trimmed = message.trim();
    if !zh {
        return trimmed.to_string();
    }
    if trimmed.eq_ignore_ascii_case("Cached by Magpie (deferred read); click Refresh to update.") {
        return "当前为 Magpie 延迟缓存快照，点击右上角「刷新」可立即同步最新额度。".into();
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.contains("sign-in is due to be renewed") {
        return "该账号 agy 登录凭据待续期，当前展示的是历史缓存快照。".into();
    }
    trimmed.to_string()
}

fn cached_snapshot_line(age: &str, is_stale_warning: bool, theme: &Theme) -> gpui::AnyElement {
    div()
        .min_w_0()
        .truncate()
        .text_size(crate::ui_scale::px(9.5))
        .text_color(if is_stale_warning {
            theme.WARN
        } else {
            theme.TEXT_FAINT
        })
        .child(format_cached_snapshot_label_with(age, is_zh()))
        .into_any_element()
}

fn notice_box(message: &str, theme: &Theme) -> gpui::AnyElement {
    div()
        .px_2()
        .py_1p5()
        .rounded_lg()
        .bg(theme.WARN.opacity(0.10))
        .text_size(crate::ui_scale::px(10.0))
        .line_height(crate::ui_scale::px(14.0))
        .text_color(theme.WARN)
        .child(localize_quota_notice_with(message, is_zh()))
        .into_any_element()
}

fn error_box(message: &str, theme: &Theme) -> gpui::AnyElement {
    div()
        .px_2()
        .py_1p5()
        .rounded_lg()
        .bg(theme.ERROR_BG)
        .text_size(crate::ui_scale::px(10.0))
        .line_height(crate::ui_scale::px(14.0))
        .text_color(theme.ERROR)
        .child(message.to_string())
        .into_any_element()
}

const QUIET_EXTRA_KEYS: [&str; 6] = [
    "Account",
    "Plan",
    "Recorded turns (this machine)",
    "Account quota",
    "Key status",
    "Last used",
];

impl Workspace {
    fn active_account_id(&self, cx: &App) -> Option<String> {
        let panel = self
            .slots
            .get(self.active)
            .map(|slot| slot.panel.read(cx))?;
        // Routed Magpie models (`magpie:opencode-go/...`,
        // `magpie:agy-cli/...`) are served through Magpie: when the relay
        // carries live quota for that exact upstream, the pill must speak
        // for the relay account. Only when it does not may we fall back to
        // a dedicated local (T3-backed) account below.
        if let Some(relay_id) = routed_magpie_account_id(
            &self.accounts,
            panel.provider.as_deref(),
            panel.model.as_deref(),
        ) {
            return Some(relay_id);
        }
        let route = format!(
            "{} {}",
            panel.provider.as_deref().unwrap_or_default(),
            panel.model.as_deref().unwrap_or_default()
        )
        .to_ascii_lowercase();
        if route.contains("opencode-go") {
            if let Some(account) = self
                .accounts
                .iter()
                .find(|account| account.id == "opencode-go" && account.available())
            {
                return Some(account.id.clone());
            }
        }
        if route.contains("agy-cli") || route.contains("antigravity") {
            if let Some(account) = self
                .accounts
                .iter()
                .find(|account| account.id == "antigravity" && account.available())
            {
                return Some(account.id.clone());
            }
        }
        let id = panel
            .provider
            .as_deref()
            .map(|provider| accounts::credential_id(provider, panel.auth_method.as_deref()))?;
        if self.accounts.iter().any(|account| account.id == id) {
            Some(id)
        } else {
            let prefixed = format!("magpie:{id}");
            if self
                .accounts
                .iter()
                .any(|account| account.is_relay_quota_only() && account.id == prefixed)
            {
                Some(prefixed)
            } else {
                Some(id)
            }
        }
    }

    fn active_model(&self, cx: &App) -> Option<String> {
        self.slots
            .get(self.active)
            .and_then(|slot| slot.panel.read(cx).model.clone())
    }

    pub(super) fn quota_bar_open(&self) -> bool {
        self.quota_bar.open
    }

    pub(super) fn close_quota_popover(&mut self, cx: &mut Context<Self>) {
        self.quota_bar.open = false;
        cx.notify();
    }

    pub(super) fn toggle_quota_popover(&mut self, cx: &mut Context<Self>) {
        if let Some(dismissed_at) = self.quota_bar.click_dismissed {
            // A click-outside dismissal and the same press landing on the
            // pill would otherwise reopen the popover it just closed.
            self.quota_bar.click_dismissed = None;
            if dismissed_at.elapsed() <= CLICK_DISMISS_DEBOUNCE {
                return;
            }
        }
        self.quota_bar.open = !self.quota_bar.open;
        if self.quota_bar.open && self.accounts.is_empty() {
            accounts::request_refresh();
        }
        self.validate_quota_selection();
        cx.notify();
    }

    fn validate_quota_selection(&mut self) {
        let Some(selected) = self.quota_bar.selected_provider.as_deref() else {
            return;
        };
        let hidden = crate::config::hidden_quota_entries();
        let still_present = visible_quota_accounts(&self.accounts, &hidden)
            .iter()
            .any(|account| {
                account.id == selected && (account.available() || account.status == "expired")
            });
        if !still_present {
            self.quota_bar.selected_provider = None;
        }
    }

    fn quota_hide_button(
        &self,
        debug_selector_value: String,
        element_id: String,
        hide_key: String,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let theme = Theme::global();
        let debug_value = debug_selector_value.clone();
        div()
            .id(element_id)
            .debug_selector(move || debug_value.clone())
            .flex_none()
            .h(crate::ui_scale::px(20.0))
            .px(px(7.0))
            .flex()
            .items_center()
            .rounded_full()
            .border_1()
            .border_color(theme.PANEL_BORDER)
            .bg(theme.TOOL_BG)
            .text_size(crate::ui_scale::px(9.5))
            .font_weight(gpui::FontWeight::MEDIUM)
            .text_color(theme.TEXT_DIM)
            .whitespace_nowrap()
            .cursor_pointer()
            .hover(|el| el.bg(theme.PANEL_BG).text_color(theme.TEXT))
            .on_mouse_down(
                gpui::MouseButton::Left,
                cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    let _ = crate::config::hide_quota_entry(&hide_key);
                    this.validate_quota_selection();
                    cx.notify();
                }),
            )
            .child(zh_text("Hide", "隐藏"))
            .into_any_element()
    }

    pub(super) fn on_accounts_snapshot_updated(&mut self, cx: &mut Context<Self>) {
        // Only completion of this window's own generation ends its busy
        // state. An unrelated background snapshot arriving while the forced
        // fetch is still running must not clear it.
        if let Some(local_generation) = self.quota_bar.manual_refresh_generation {
            let completed = accounts::last_manual_refresh_outcome()
                .is_some_and(|outcome| outcome.generation == local_generation);
            if completed {
                self.quota_bar.manual_refresh_generation = None;
            } else if accounts::manual_refresh_in_flight_generation().is_none() {
                // The tracker has no generation in flight and none matching
                // ours recorded: nothing is left to wait for.
                self.quota_bar.manual_refresh_generation = None;
            }
        }
        if self.quota_bar.open {
            cx.notify();
        }
    }

    /// Slot the pill may occupy inside the tab row budget. Zero hides the
    /// pill entirely so tabs keep a usable width on narrow windows.
    pub(super) fn quota_pill_width(&self, tab_budget: f32, _cx: &App) -> f32 {
        if cfg!(test) && self.accounts.is_empty() {
            return 0.0;
        }
        quota_pill_width_tier(tab_budget)
    }

    pub(super) fn render_quota_pill(
        &self,
        right_offset: f32,
        width: f32,
        height: f32,
        caption_aligned: bool,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let top = if caption_aligned {
            -STRIP_PADDING_TOP + 2.0
        } else {
            0.0
        };
        let pill_height = if caption_aligned { 30.0 } else { height };
        self.render_quota_pill_at(right_offset, width, pill_height, top, cx)
    }

    pub(super) fn render_single_panel_quota_pill(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<gpui::AnyElement> {
        if cfg!(test) && self.accounts.is_empty() {
            return None;
        }
        let viewport_width = f32::from(window.viewport_size().width);
        if viewport_width < 360.0 {
            return None;
        }
        let caption = crate::window_caption::enabled() && !window.is_fullscreen();
        let right_offset = if caption {
            crate::window_caption::BUTTONS_WIDTH + 8.0
        } else {
            10.0
        };
        // Slot width minus the 8px margin is the pill body width.
        let body_width = (self.quota_pill_width(viewport_width, cx) - 8.0).max(58.0);
        let (top, height) = if caption {
            (-crate::window_caption::HEIGHT + 2.0, 30.0)
        } else {
            (6.0, 26.0)
        };
        Some(self.render_quota_pill_at(right_offset, body_width, height, top, cx))
    }

    fn render_quota_pill_at(
        &self,
        right_offset: f32,
        width: f32,
        height: f32,
        top: f32,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let theme = Theme::global();
        let zh = is_zh();
        let full = width >= 90.0;
        let active_id = self.active_account_id(cx);
        let active_model = self.active_model(cx);
        let hidden = crate::config::hidden_quota_entries();
        let visible_accounts = visible_quota_accounts(&self.accounts, &hidden);
        let headline = headline_account(&visible_accounts, active_id.as_deref());
        let connected_count = visible_accounts
            .iter()
            .filter(|account| account.available())
            .count();
        let any_error = visible_accounts
            .iter()
            .any(|account| account.usage_error().is_some());
        let any_expired = visible_accounts
            .iter()
            .any(|account| account.status == "expired");

        let mut tint: Option<gpui::Rgba> = None;
        let mut indicator: Vec<gpui::AnyElement> = Vec::new();
        let headline_report = headline
            .and_then(|account| account.report_for_model(active_model.as_deref()));
        let (headline_brand, headline_limit) = headline
            .map(|account| pill_brand_and_limit(account, active_model.as_deref(), &hidden))
            .unwrap_or_else(|| ("Magpie".to_string(), None));
        let numeric = headline.and_then(|account| {
            headline_limit
                .as_ref()
                .map(|(_, percent)| *percent)
                .filter(|percent| percent.is_finite())
                .map(|percent| (account, percent))
        });
        let relay_balance = headline.and_then(|account| {
            account
                .is_relay_quota_only()
                .then(|| {
                    headline_report
                        .and_then(accounts::UsageReport::balance_summary)
                        .map(|(_, value)| (account, value.to_string()))
                })
                .flatten()
        });
        if let Some((_account, percent)) = numeric {
            if percent >= 90.0 {
                tint = Some(theme.ERROR.opacity(0.12));
            } else if percent >= 70.0 {
                tint = Some(theme.WARN.opacity(0.12));
            }
            indicator.push(quota_ring(percent, &theme));
            let limit_name = headline_limit
                .as_ref()
                .map(|(name, _)| name.as_str())
                .unwrap_or_default();
            let label = format_pill_numeric_label(
                &headline_brand,
                limit_name,
                percent,
                width,
                crate::config::quota_display_mode(),
                zh,
            );
            indicator.push(
                div()
                    .debug_selector(|| "quota-monitor-pill-label".into())
                    .min_w_0()
                    .truncate()
                    .font_family(theme.FONT_MONO)
                    .text_size(crate::ui_scale::px(10.5))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(theme.TEXT)
                    .child(label)
                    .into_any_element(),
            );
        } else if let Some((_account, balance)) = relay_balance {
            indicator.push(status_dot(theme.ACCENT));
            let label = if full {
                format!("{} {balance}", headline_brand)
            } else {
                balance
            };
            indicator.push(
                div()
                    .debug_selector(|| "quota-monitor-pill-label".into())
                    .min_w_0()
                    .truncate()
                    .font_family(theme.FONT_MONO)
                    .text_size(crate::ui_scale::px(10.5))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(theme.TEXT)
                    .child(label)
                    .into_any_element(),
            );
        } else if any_error || any_expired {
            let color = if any_error { theme.ERROR } else { theme.WARN };
            indicator.push(status_dot(color));
            let label = if any_error {
                zh_text("Alert", "异常")
            } else {
                zh_text("Expired", "过期")
            };
            indicator.push(
                div()
                    .min_w_0()
                    .truncate()
                    .text_size(crate::ui_scale::px(10.5))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(color)
                    .child(label.to_string())
                    .into_any_element(),
            );
        } else if connected_count > 0 {
            indicator.push(status_dot(theme.ACCENT));
            let label = if full {
                if zh {
                    format!("额度 · {connected_count}")
                } else {
                    format!("Quota · {connected_count}")
                }
            } else {
                connected_count.to_string()
            };
            indicator.push(
                div()
                    .min_w_0()
                    .truncate()
                    .text_size(crate::ui_scale::px(10.5))
                    .font_weight(gpui::FontWeight::MEDIUM)
                    .text_color(theme.TEXT)
                    .child(label)
                    .into_any_element(),
            );
        } else if !hidden.is_empty()
            && self
                .accounts
                .iter()
                .any(|account| account.available() || account.status == "expired")
        {
            indicator.push(status_dot(theme.TEXT_FAINT));
            let label = if full {
                if zh {
                    format!("已隐藏 {}", hidden.len())
                } else {
                    format!("Hidden {}", hidden.len())
                }
            } else {
                zh_text("Hidden", "隐藏").to_string()
            };
            indicator.push(
                div()
                    .debug_selector(|| "quota-monitor-pill-label".into())
                    .min_w_0()
                    .truncate()
                    .text_size(crate::ui_scale::px(10.5))
                    .text_color(theme.TEXT_DIM)
                    .child(label)
                    .into_any_element(),
            );
        } else if accounts::is_refreshing() {
            indicator.push(status_dot(theme.TEXT_FAINT));
            indicator.push(
                div()
                    .min_w_0()
                    .truncate()
                    .text_size(crate::ui_scale::px(10.5))
                    .text_color(theme.TEXT_DIM)
                    .child(zh_text("Quota…", "额度…").to_string())
                    .into_any_element(),
            );
        } else {
            indicator.push(status_dot(theme.TEXT_FAINT));
            indicator.push(
                div()
                    .min_w_0()
                    .truncate()
                    .text_size(crate::ui_scale::px(10.5))
                    .text_color(theme.TEXT_DIM)
                    .child(zh_text("No auth", "未登录").to_string())
                    .into_any_element(),
            );
        }

        let open = self.quota_bar.open;
        let tooltip_accounts: Vec<accounts::Account> = visible_accounts.clone();
        let mut pill = div()
            .id("quota-monitor-pill")
            .debug_selector(|| "quota-monitor-pill".into())
            .absolute()
            .right(px(right_offset))
            .top(px(top))
            .w(px(width))
            .h(px(height))
            .occlude()
            .cursor_pointer()
            .rounded_md()
            .border_1()
            .border_color(if open {
                theme.PANEL_BORDER_FOCUS
            } else {
                theme.PANEL_BORDER.opacity(0.0)
            })
            .when(open, |el| el.bg(theme.PANEL_BG))
            .when(!open, |el| el.when_some(tint, |el, tint| el.bg(tint)))
            .hover(|el| el.bg(theme.PANEL_BG).text_color(theme.TEXT))
            .flex()
            .items_center()
            .justify_center()
            .gap(px(5.0))
            .px(px(7.0))
            .text_color(theme.TEXT_DIM)
            .on_mouse_down(
                gpui::MouseButton::Left,
                cx.listener(|this, _, window, cx| {
                    cx.stop_propagation();
                    window.prevent_default();
                    this.toggle_quota_popover(cx);
                }),
            )
            .children(indicator);
        if !open {
            pill = pill.tooltip(move |_, cx| {
                cx.new(|_| {
                    QuotaTooltip::from_accounts_with_model(
                        &tooltip_accounts,
                        active_model.as_deref(),
                    )
                })
                .into()
            });
        }
        pill.into_any_element()
    }

    pub(super) fn render_quota_popover(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<gpui::AnyElement> {
        if !self.quota_bar.open {
            return None;
        }
        let theme = Theme::global();
        let viewport = window.viewport_size();
        let viewport_w = f32::from(viewport.width);
        let viewport_h = f32::from(viewport.height);
        let card_w = (viewport_w - 16.0).clamp(280.0, 396.0);
        let max_h = (viewport_h - 64.0).clamp(240.0, 540.0);
        let caption = crate::window_caption::enabled() && !window.is_fullscreen();
        let top_y = if caption {
            crate::window_caption::HEIGHT + 6.0
        } else {
            STRIP_PADDING_TOP + FOLDER_CONTENT_INSET + 4.0
        };
        let right_x = if caption {
            (crate::window_caption::BUTTONS_WIDTH + 8.0).min((viewport_w - card_w - 8.0).max(8.0))
        } else {
            10.0
        };

        let active_id = self.active_account_id(cx);
        let active_model = self.active_model(cx);
        let hidden_entries = crate::config::hidden_quota_entries();
        let visible_accounts = visible_quota_accounts(&self.accounts, &hidden_entries);
        let visible: Vec<&accounts::Account> = visible_accounts
            .iter()
            .filter(|account| account.available() || account.status == "expired")
            .collect();
        let connected_count = visible.iter().filter(|account| account.available()).count();
        let filtered: Vec<&accounts::Account> =
            accounts::ordered(&visible_accounts, active_id.as_deref(), &self.recent_accounts)
                .into_iter()
                .filter(|account| account.available() || account.status == "expired")
                .filter(|account| {
                    self.quota_bar
                        .selected_provider
                        .as_deref()
                        .is_none_or(|selected| selected == account.id)
                })
                .collect();

        // Header: title, connected count, manual refresh, close.
        let refreshing = manual_refresh_busy(
            self.quota_bar.manual_refresh_generation,
            accounts::manual_refresh_in_flight_generation(),
        );
        let display_mode = crate::config::quota_display_mode();
        let mode_segment = |id: &'static str,
                            mode: QuotaDisplayMode,
                            label: &'static str,
                            cx: &mut Context<Self>| {
            let active = display_mode == mode;
            let seg_theme = theme;
            div()
                .id(id)
                .debug_selector(move || id.into())
                .flex_none()
                .h(crate::ui_scale::px(20.0))
                .px(px(6.0))
                .flex()
                .items_center()
                .rounded_full()
                .bg(if active {
                    seg_theme.ACCENT_DIM
                } else {
                    seg_theme.HEADER_BG
                })
                .text_size(crate::ui_scale::px(10.0))
                .font_weight(if active {
                    gpui::FontWeight::SEMIBOLD
                } else {
                    gpui::FontWeight::NORMAL
                })
                .text_color(if active {
                    seg_theme.ACCENT
                } else {
                    seg_theme.TEXT_DIM
                })
                .cursor_pointer()
                .hover(|el| el.bg(seg_theme.PANEL_BG).text_color(seg_theme.TEXT))
                .on_mouse_down(
                    gpui::MouseButton::Left,
                    cx.listener(move |_this, _, _, cx| {
                        cx.stop_propagation();
                        let _ = crate::config::set_quota_display_mode(mode);
                        cx.notify();
                    }),
                )
                .child(label)
        };
        let mode_switch = div()
            .flex_none()
            .flex()
            .items_center()
            .gap(px(2.0))
            .rounded_full()
            .child(mode_segment(
                "quota-display-remaining",
                QuotaDisplayMode::Remaining,
                zh_text("Remaining", "剩余"),
                cx,
            ))
            .child(mode_segment(
                "quota-display-used",
                QuotaDisplayMode::Used,
                zh_text("Used", "已用"),
                cx,
            ));
        let header = div()
            .flex_none()
            .flex()
            .items_center()
            .gap(px(6.0))
            .px_3()
            .pt_3()
            .pb_2()
            .child(
                div()
                    .min_w_0()
                    .truncate()
                    .text_size(crate::ui_scale::px(13.0))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(theme.TEXT)
                    .child(zh_text("Subscription Quota", "订阅额度监控")),
            )
            .child(mini_badge(
                connected_count.to_string(),
                theme.ACCENT_DIM,
                theme.ACCENT,
            ))
            .child(div().flex_1().min_w_0())
            .child(mode_switch)
            .child(
                div()
                    .id("quota-popover-refresh")
                    .debug_selector(|| "quota-popover-refresh".into())
                    .flex_none()
                    .h(crate::ui_scale::px(24.0))
                    .px(px(9.0))
                    .flex()
                    .items_center()
                    .rounded_full()
                    .border_1()
                    .border_color(theme.PANEL_BORDER)
                    .bg(theme.TOOL_BG)
                    .text_size(crate::ui_scale::px(10.0))
                    .font_weight(gpui::FontWeight::MEDIUM)
                    .text_color(if refreshing {
                        theme.TEXT_FAINT
                    } else {
                        theme.TEXT
                    })
                    .cursor_pointer()
                    .hover(|el| el.bg(theme.PANEL_BG).text_color(theme.TEXT))
                    .on_mouse_down(
                        gpui::MouseButton::Left,
                        cx.listener(|this, _, _, cx| {
                            cx.stop_propagation();
                            if accounts::is_manual_refresh_in_flight() {
                                return;
                            }
                            if let Some(generation) = accounts::request_force_refresh() {
                                this.quota_bar.manual_refresh_generation = Some(generation);
                                cx.notify();
                            }
                        }),
                    )
                    .child(if refreshing {
                        zh_text("Refreshing…", "刷新中…")
                    } else {
                        zh_text("Refresh", "刷新")
                    }),
            )
            .child(
                div()
                    .id("quota-popover-close")
                    .debug_selector(|| "quota-popover-close".into())
                    .flex_none()
                    .size(crate::ui_scale::px(24.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded_full()
                    .text_size(crate::ui_scale::px(14.0))
                    .text_color(theme.TEXT_DIM)
                    .cursor_pointer()
                    .hover(|el| el.bg(theme.INLINE_CODE_BG).text_color(theme.TEXT))
                    .on_mouse_down(
                        gpui::MouseButton::Left,
                        cx.listener(|this, _, _, cx| {
                            cx.stop_propagation();
                            this.close_quota_popover(cx);
                        }),
                    )
                    .child("×"),
            );

        // Quiet capsule rows under the header: the last manual refresh's
        // result, and (when no model is routed) which upstream the headline
        // figure actually belongs to. Neither uses a status dot or a red
        // error box; failures keep the cached snapshot on screen.
        let mut notice_rows: Vec<gpui::AnyElement> = Vec::new();
        if !refreshing {
            if let Some(outcome) = accounts::last_manual_refresh_outcome() {
                let age_label = freshness_label_at(
                    Some(outcome.completed_unix_ms),
                    now_unix_ms(),
                    is_zh(),
                );
                let text = manual_refresh_feedback_text(&outcome, &age_label, is_zh());
                let color = match outcome.kind {
                    accounts::ManualRefreshOutcomeKind::Succeeded => theme.TEXT_DIM,
                    accounts::ManualRefreshOutcomeKind::PartiallyFailed
                    | accounts::ManualRefreshOutcomeKind::Failed => theme.WARN,
                };
                notice_rows.push(
                    div()
                        .debug_selector(|| "quota-popover-refresh-feedback".into())
                        .flex_none()
                        .mx_3()
                        .mb_2()
                        .px(px(9.0))
                        .py(px(3.0))
                        .rounded_full()
                        .border_1()
                        .border_color(theme.PANEL_BORDER)
                        .bg(theme.TOOL_BG)
                        .text_size(crate::ui_scale::px(10.0))
                        .text_color(color)
                        .child(text)
                        .into_any_element(),
                );
            }
        }
        let unrouted_caption = headline_account(&visible_accounts, active_id.as_deref())
            .map(|account| {
                pill_brand_and_limit_detailed(
                    account,
                    active_model.as_deref(),
                    &hidden_entries,
                )
            })
            .filter(|detailed| detailed.unrouted_fallback && detailed.limit.is_some())
            .map(|detailed| unrouted_fallback_caption(&detailed.brand, is_zh()));
        if let Some(caption) = unrouted_caption {
            notice_rows.push(
                div()
                    .debug_selector(|| "quota-popover-unrouted".into())
                    .flex_none()
                    .mx_3()
                    .mb_2()
                    .px(px(9.0))
                    .py(px(3.0))
                    .rounded_full()
                    .border_1()
                    .border_color(theme.PANEL_BORDER)
                    .bg(theme.TOOL_BG)
                    .text_size(crate::ui_scale::px(10.0))
                    .text_color(theme.TEXT_DIM)
                    .child(caption)
                    .into_any_element(),
            );
        }

        let filter_bar = if visible.len() >= 2 {
            Some(self.render_quota_filter_bar(&visible, cx))
        } else {
            None
        };

        // Scrollable body, partitioned into quota cards, quiet connected
        // accounts, and expired logins.
        let quota_accounts: Vec<&accounts::Account> = filtered
            .iter()
            .copied()
            .filter(|account| account.available() && has_quota_card(account))
            .collect();
        let other_accounts: Vec<&accounts::Account> = filtered
            .iter()
            .copied()
            .filter(|account| account.available() && !has_quota_card(account))
            .collect();
        let expired_accounts: Vec<&accounts::Account> = filtered
            .iter()
            .copied()
            .filter(|account| !account.available() && account.status == "expired")
            .collect();

        let list_max_h = (max_h - 132.0).max(120.0);
        let mut list = div()
            .id("quota-popover-list")
            .debug_selector(|| "quota-popover-list".into())
            .flex()
            .flex_col()
            .gap(px(8.0))
            .w_full()
            .min_h_0()
            .max_h(px(list_max_h))
            .flex_1()
            .overflow_hidden()
            .track_scroll(&self.quota_bar.scroll)
            .on_scroll_wheel(
                cx.listener(|this, event: &gpui::ScrollWheelEvent, window, cx| {
                    if crate::ui_scale::is_zoom_modifier(event.modifiers) { return; }
                    let handle = this.quota_bar.scroll.clone();
                    let max = f32::from(handle.max_offset().y).max(0.0);
                    let dy = f32::from(event.delta.pixel_delta(window.line_height()).y);
                    let old = f32::from(handle.offset().y);
                    let next = (old + dy).clamp(-max, 0.0);
                    if (next - old).abs() > 0.01 {
                        handle.set_offset(gpui::point(px(0.0), px(next)));
                        cx.notify();
                    }
                    cx.stop_propagation();
                }),
            );
        for account in &quota_accounts {
            list = list.child(self.render_quota_account_card(
                account,
                active_id.as_deref(),
                active_model.as_deref(),
                cx,
            ));
        }
        if !other_accounts.is_empty() {
            if !quota_accounts.is_empty() {
                list = list.child(
                    div()
                        .debug_selector(|| "quota-popover-other-heading".into())
                        .px_1()
                        .pt_1()
                        .text_size(crate::ui_scale::px(10.0))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(theme.TEXT_FAINT)
                        .child(zh_text("Other connected", "其他已连接账号")),
                );
            }
            for account in &other_accounts {
                list = list.child(self.render_other_account_card(
                    account,
                    active_id.as_deref(),
                    cx,
                ));
            }
        }
        for account in &expired_accounts {
            list = list.child(self.render_expired_account_card(account, window, cx));
        }
        if filtered.is_empty() {
            let all_hidden = !hidden_entries.is_empty()
                && self
                    .accounts
                    .iter()
                    .any(|account| account.available() || account.status == "expired");
            let mut empty = div()
                .debug_selector(|| "quota-popover-empty".into())
                .px_3()
                .py_4()
                .flex()
                .flex_col()
                .items_start()
                .gap_2()
                .child(
                    div()
                        .text_size(crate::ui_scale::px(12.0))
                        .text_color(theme.TEXT)
                        .child(if all_hidden {
                            zh_text("All quota entries are hidden", "当前额度条目已全部隐藏")
                        } else {
                            zh_text(
                                "No connected subscription accounts yet",
                                "暂无已连接的订阅账号",
                            )
                        }),
                )
                .child(
                    div()
                        .text_size(crate::ui_scale::px(10.5))
                        .text_color(theme.TEXT_DIM)
                        .child(if all_hidden {
                            zh_text(
                                "Restore any hidden item below.",
                                "可在下方一键恢复显示。",
                            )
                        } else {
                            zh_text(
                                "Connect an account to monitor its quota windows here.",
                                "连接账号后，可在此查看各登录的额度窗口。",
                            )
                        }),
                );
            if !all_hidden {
                empty = empty.child(
                    div()
                        .id("quota-connect-accounts")
                        .debug_selector(|| "quota-connect-accounts".into())
                        .flex_none()
                        .h(crate::ui_scale::px(26.0))
                        .px(px(10.0))
                        .flex()
                        .items_center()
                        .rounded_full()
                        .bg(theme.ACCENT)
                        .text_size(crate::ui_scale::px(11.0))
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(theme.BG)
                        .cursor_pointer()
                        .hover(|el| el.bg(theme.ACCENT.opacity(0.85)))
                        .on_mouse_down(
                            gpui::MouseButton::Left,
                            cx.listener(|this, _, window, cx| {
                                cx.stop_propagation();
                                this.close_quota_popover(cx);
                                this.open_accounts_for_active(window, cx);
                            }),
                        )
                        .child(zh_text("Connect accounts →", "连接订阅账号 →")),
                );
            }
            list = list.child(empty.into_any_element());
        }
        if !hidden_entries.is_empty() {
            list = list.child(self.render_quota_hidden_section(&hidden_entries, cx));
        }

        let body = div()
            .relative()
            .w_full()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .overflow_hidden()
            .px_3()
            .pb_2()
            .pr(px(crate::scrollbar::GUTTER))
            .child(list)
            .child(crate::scrollbar::vertical_with_track(
                &self.quota_bar.scroll,
                "quota-popover-scrollbar",
            ));

        let freshness = format!(
            "{} · {}",
            freshness_label(accounts::last_updated_unix_ms()),
            zh_text("auto-refresh every 60s", "每 60s 自动刷新")
        );
        let footer = div()
            .flex_none()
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
                    .debug_selector(|| "quota-popover-freshness".into())
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_size(crate::ui_scale::px(9.5))
                    .text_color(theme.TEXT_FAINT)
                    .child(freshness),
            )
            .child(
                div()
                    .id("quota-popover-manage-accounts")
                    .debug_selector(|| "quota-popover-manage-accounts".into())
                    .flex_none()
                    .h(crate::ui_scale::px(24.0))
                    .px(px(9.0))
                    .flex()
                    .items_center()
                    .rounded_full()
                    .text_size(crate::ui_scale::px(10.5))
                    .font_weight(gpui::FontWeight::MEDIUM)
                    .text_color(theme.ACCENT)
                    .cursor_pointer()
                    .hover(|el| el.bg(theme.ACCENT_DIM))
                    .on_mouse_down(
                        gpui::MouseButton::Left,
                        cx.listener(|this, _, window, cx| {
                            cx.stop_propagation();
                            this.close_quota_popover(cx);
                            this.open_accounts_for_active(window, cx);
                        }),
                    )
                    .child(zh_text("Manage accounts →", "管理账号 →")),
            );

        let mut card = div()
            .id("quota-monitor-popover")
            .debug_selector(|| "quota-monitor-popover".into())
            .w(px(card_w))
            .max_h(px(max_h))
            .flex()
            .flex_col()
            .rounded_xl()
            .bg(glass_popover_background(theme))
            .border_1()
            .border_color(theme.PANEL_BORDER_FOCUS)
            .shadow_lg()
            .occlude()
            .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                this.quota_bar.click_dismissed = Some(Instant::now());
                this.close_quota_popover(cx);
            }))
            .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| {
                cx.stop_propagation();
            })
            .child(header);
        for row in notice_rows {
            card = card.child(row);
        }
        if let Some(bar) = filter_bar {
            card = card.child(bar);
        }
        card = card.child(body).child(footer);

        let left_x = (viewport_w - card_w - right_x).max(8.0);
        Some(
            gpui::deferred(
                gpui::anchored()
                    .position(gpui::point(px(left_x), px(top_y)))
                    .child(card),
            )
            .with_priority(90)
            .into_any_element(),
        )
    }

    fn render_quota_hidden_section(
        &self,
        hidden_entries: &[String],
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let theme = Theme::global();
        let zh = is_zh();
        let count = hidden_entries.len();
        let mut section = div()
            .debug_selector(|| "quota-hidden-section".into())
            .flex_none()
            .w_full()
            .min_w_0()
            .flex()
            .flex_col()
            .gap(px(6.0))
            .pt_1()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .px_1()
                    .min_w_0()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(crate::ui_scale::px(10.0))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(theme.TEXT_FAINT)
                            .child(if zh {
                                format!("已隐藏 ({count})")
                            } else {
                                format!("Hidden ({count})")
                            }),
                    )
                    .child(
                        div()
                            .id("quota-restore-all")
                            .debug_selector(|| "quota-restore-all".into())
                            .flex_none()
                            .h(crate::ui_scale::px(20.0))
                            .px(px(7.0))
                            .flex()
                            .items_center()
                            .rounded_full()
                            .border_1()
                            .border_color(theme.PANEL_BORDER)
                            .bg(theme.TOOL_BG)
                            .text_size(crate::ui_scale::px(9.5))
                            .font_weight(gpui::FontWeight::MEDIUM)
                            .text_color(theme.TEXT_DIM)
                            .whitespace_nowrap()
                            .cursor_pointer()
                            .hover(|el| el.bg(theme.PANEL_BG).text_color(theme.TEXT))
                            .on_mouse_down(
                                gpui::MouseButton::Left,
                                cx.listener(|_this, _, _, cx| {
                                    cx.stop_propagation();
                                    let _ = crate::config::restore_all_hidden_quota_entries();
                                    cx.notify();
                                }),
                            )
                            .child(zh_text("Restore all", "全部恢复")),
                    ),
            );
        for (index, key) in hidden_entries.iter().enumerate() {
            let label = hidden_quota_entry_label(key, &self.accounts);
            let restore_key = key.clone();
            let row_id = format!("quota-restore-{index}");
            let row_debug = row_id.clone();
            section = section.child(
                div()
                    .flex_none()
                    .w_full()
                    .min_w_0()
                    .h(crate::ui_scale::px(26.0))
                    .px(px(8.0))
                    .flex()
                    .items_center()
                    .gap_2()
                    .rounded_full()
                    .border_1()
                    .border_color(theme.PANEL_BORDER.opacity(0.65))
                    .bg(theme.TOOL_BG)
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(crate::ui_scale::px(10.5))
                            .text_color(theme.TEXT_DIM)
                            .child(label),
                    )
                    .child(
                        div()
                            .id(row_id)
                            .debug_selector(move || row_debug.clone())
                            .flex_none()
                            .h(crate::ui_scale::px(20.0))
                            .px(px(7.0))
                            .flex()
                            .items_center()
                            .rounded_full()
                            .border_1()
                            .border_color(theme.PANEL_BORDER)
                            .bg(theme.TOOL_BG)
                            .text_size(crate::ui_scale::px(9.5))
                            .font_weight(gpui::FontWeight::MEDIUM)
                            .text_color(theme.TEXT_DIM)
                            .whitespace_nowrap()
                            .cursor_pointer()
                            .hover(|el| el.bg(theme.PANEL_BG).text_color(theme.TEXT))
                            .on_mouse_down(
                                gpui::MouseButton::Left,
                                cx.listener(move |_this, _, _, cx| {
                                    cx.stop_propagation();
                                    let _ = crate::config::unhide_quota_entry(&restore_key);
                                    cx.notify();
                                }),
                            )
                            .child(zh_text("Restore", "恢复")),
                    ),
            );
        }
        section.into_any_element()
    }

    fn render_quota_filter_bar(
        &self,
        visible: &[&accounts::Account],
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let theme = Theme::global();
        let selected = self.quota_bar.selected_provider.clone();
        let mut bar = div()
            .id("quota-popover-filters")
            .debug_selector(|| "quota-popover-filters".into())
            .flex_none()
            .flex()
            .flex_wrap()
            .gap(px(6.0))
            .px_3()
            .pb_2();
        let all_active = selected.is_none();
        let all_id = "quota-filter-all";
        bar = bar.child(
            div()
                .id(all_id)
                .debug_selector(|| "quota-filter-all".into())
                .flex_none()
                .h(crate::ui_scale::px(24.0))
                .px(px(9.0))
                .flex()
                .items_center()
                .rounded_full()
                .border_1()
                .border_color(if all_active {
                    theme.ACCENT.opacity(0.45)
                } else {
                    theme.PANEL_BORDER
                })
                .bg(if all_active {
                    theme.ACCENT_DIM
                } else {
                    theme.HEADER_BG
                })
                .text_size(crate::ui_scale::px(10.5))
                .font_weight(if all_active {
                    gpui::FontWeight::SEMIBOLD
                } else {
                    gpui::FontWeight::NORMAL
                })
                .text_color(if all_active {
                    theme.ACCENT
                } else {
                    theme.TEXT_DIM
                })
                .cursor_pointer()
                .hover(|el| el.bg(theme.PANEL_BG).text_color(theme.TEXT))
                .on_mouse_down(
                    gpui::MouseButton::Left,
                    cx.listener(|this, _, _, cx| {
                        cx.stop_propagation();
                        this.quota_bar.selected_provider = None;
                        this.quota_bar
                            .scroll
                            .set_offset(gpui::point(px(0.0), px(0.0)));
                        cx.notify();
                    }),
                )
                .child(zh_text("All", "全部")),
        );
        for account in visible {
            let id = account.id.clone();
            let active = selected.as_deref() == Some(id.as_str());
            let chip_id = format!("quota-filter-{id}");
            let debug_id = chip_id.clone();
            let dot_color = if account.status == "expired" {
                theme.WARN
            } else {
                theme.OK
            };
            let trailing: gpui::AnyElement = match account.max_usage_percent() {
                Some(percent) if percent.is_finite() => div()
                    .flex_none()
                    .font_family(theme.FONT_MONO)
                    .text_size(crate::ui_scale::px(9.5))
                    .text_color(threshold_color(percent, &theme))
                    .child(quota_filter_chip_text(
                        percent,
                        crate::config::quota_display_mode(),
                        is_zh(),
                    ))
                    .into_any_element(),
                _ => status_dot(dot_color),
            };
            let click_id = id.clone();
            bar = bar.child(
                div()
                    .id(chip_id)
                    .debug_selector(move || debug_id.clone())
                    .flex_none()
                    .h(crate::ui_scale::px(24.0))
                    .px(px(8.0))
                    .flex()
                    .items_center()
                    .gap(px(5.0))
                    .rounded_full()
                    .border_1()
                    .border_color(if active {
                        theme.ACCENT.opacity(0.45)
                    } else {
                        theme.PANEL_BORDER
                    })
                    .bg(if active {
                        theme.ACCENT_DIM
                    } else {
                        theme.HEADER_BG
                    })
                    .text_size(crate::ui_scale::px(10.5))
                    .font_weight(if active {
                        gpui::FontWeight::SEMIBOLD
                    } else {
                        gpui::FontWeight::NORMAL
                    })
                    .text_color(if active { theme.ACCENT } else { theme.TEXT_DIM })
                    .cursor_pointer()
                    .hover(|el| el.bg(theme.PANEL_BG).text_color(theme.TEXT))
                    .on_mouse_down(
                        gpui::MouseButton::Left,
                        cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            let next = (this.quota_bar.selected_provider.as_deref()
                                != Some(click_id.as_str()))
                            .then(|| click_id.clone());
                            this.quota_bar.selected_provider = next;
                            this.quota_bar
                                .scroll
                                .set_offset(gpui::point(px(0.0), px(0.0)));
                            cx.notify();
                        }),
                    )
                    .child(account_logo(
                        account,
                        12.0,
                        if active { theme.ACCENT } else { theme.TEXT_DIM },
                    ))
                    .child(
                        div()
                            .flex_none()
                            .whitespace_nowrap()
                            .child(short_brand(account)),
                    )
                    .child(trailing),
            );
        }
        bar.into_any_element()
    }

    fn account_header_row(
        &self,
        account: &accounts::Account,
        active_id: Option<&str>,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let active = active_id == Some(account.id.as_str());
        let mut header = div()
            .flex()
            .items_center()
            .gap_2()
            .min_w_0()
            .child(account_logo(
                account,
                16.0,
                if active { theme.TEXT } else { theme.TEXT_DIM },
            ))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_size(crate::ui_scale::px(12.0))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(theme.TEXT)
                    .child(account.display_name.clone()),
            );
        if active {
            header = header.child(mini_badge(
                zh_text("Active", "当前会话").into(),
                theme.ACCENT_DIM,
                theme.ACCENT,
            ));
        }
        if account.is_relay_quota_only() {
            header = header.child(mini_badge(
                zh_text("Relay", "本地中继").into(),
                theme.INLINE_CODE_BG,
                theme.TEXT_DIM,
            ));
            if !account.usage_reports.is_empty() {
                let count = account.usage_reports.len();
                header = header.child(mini_badge(
                    if is_zh() {
                        format!("{count} 个上游")
                    } else if count == 1 {
                        "1 upstream".into()
                    } else {
                        format!("{count} upstreams")
                    },
                    theme.INLINE_CODE_BG,
                    theme.TEXT_DIM,
                ));
            }
        } else if account.is_local_quota_only() {
            header = header.child(mini_badge(
                zh_text("Local login", "本地登录").into(),
                theme.INLINE_CODE_BG,
                theme.TEXT_DIM,
            ));
        } else {
            if !account.auth_kind.trim().is_empty() {
                header = header.child(mini_badge(
                    account.auth_kind.clone(),
                    theme.INLINE_CODE_BG,
                    theme.TEXT_DIM,
                ));
            }
            if let Some(plan) = account_plan_label(account) {
                header = header.child(mini_badge(
                    format!("Plan · {plan}"),
                    theme.INLINE_CODE_BG,
                    theme.TEXT_DIM,
                ));
            }
        }
        let hide_debug = format!("quota-hide-account-{}", account.id);
        header = header.child(self.quota_hide_button(
            hide_debug.clone(),
            hide_debug,
            quota_account_hide_key(account),
            cx,
        ));
        header.into_any_element()
    }

    fn render_quota_account_card(
        &self,
        account: &accounts::Account,
        active_id: Option<&str>,
        active_model: Option<&str>,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let theme = Theme::global();
        let debug_id = account.id.clone();
        let mut card = div()
            .debug_selector(move || format!("quota-account-{debug_id}"))
            .flex_none()
            .w_full()
            .min_w_0()
            .rounded_xl()
            .border_1()
            .border_color(theme.PANEL_BORDER.opacity(0.55))
            .bg(theme.TOOL_BG)
            .p_3()
            .flex()
            .flex_col()
            .gap(px(8.0))
            .child(self.account_header_row(account, active_id, &theme, cx));

        if account.is_relay_quota_only() {
            let relay_is_active_session = active_id == Some(account.id.as_str());
            let matched_ptr = relay_is_active_session
                .then(|| account.report_for_model(active_model))
                .flatten()
                .map(std::ptr::from_ref);
            let mut ordered: Vec<&accounts::UsageReport> = account.usage_reports.iter().collect();
            let hidden_now = crate::config::hidden_quota_entries();
            ordered.retain(|report| {
                !quota_entry_is_hidden(
                    &hidden_now,
                    &quota_relay_report_hide_key(account, report),
                )
            });
            ordered.sort_by_key(|report| {
                let is_matched = matched_ptr == Some(std::ptr::from_ref(*report));
                let is_active = report.is_active();
                let has_data =
                    !report.limits.is_empty() || report.balance_summary().is_some();
                (!is_matched, !is_active, !has_data)
            });
            for (index, report) in ordered.into_iter().enumerate() {
                let is_matched = matched_ptr == Some(std::ptr::from_ref(report));
                let is_active = report.is_active();
                let mut sub = div()
                    .debug_selector(move || format!("quota-magpie-upstream-{index}"))
                    .flex_none()
                    .w_full()
                    .min_w_0()
                    .rounded_lg()
                    .border_1()
                    .border_color(if is_matched || is_active {
                        theme.ACCENT.opacity(0.32)
                    } else {
                        theme.PANEL_BORDER.opacity(0.45)
                    })
                    .bg(theme.TOOL_BG)
                    .px_2p5()
                    .py_2()
                    .flex()
                    .flex_col()
                    .gap(px(6.0));

                let mut sub_header = div()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .min_w_0()
                    .child(report_logo(
                        report,
                        14.0,
                        if is_matched || is_active {
                            theme.TEXT
                        } else {
                            theme.TEXT_DIM
                        },
                    ))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(crate::ui_scale::px(11.0))
                            .font_weight(gpui::FontWeight::MEDIUM)
                            .text_color(theme.TEXT)
                            .child(report.display_title()),
                    );
                if is_matched {
                    sub_header = sub_header.child(mini_badge(
                        zh_text("In use", "当前模型").into(),
                        theme.ACCENT_DIM,
                        theme.ACCENT,
                    ));
                } else if is_active {
                    sub_header = sub_header.child(mini_badge(
                        zh_text("Active", "最近使用").into(),
                        theme.ACCENT_DIM,
                        theme.ACCENT,
                    ));
                }
                if let Some(plan) = report.plan_label() {
                    sub_header = sub_header.child(mini_badge(
                        plan.to_string(),
                        theme.INLINE_CODE_BG,
                        theme.TEXT_DIM,
                    ));
                } else if report.magpie_kind() == Some("balance") {
                    sub_header = sub_header.child(mini_badge(
                        zh_text("Balance", "余额").into(),
                        theme.INLINE_CODE_BG,
                        theme.TEXT_DIM,
                    ));
                }
                sub_header = sub_header.child(self.quota_hide_button(
                    format!("quota-hide-upstream-{index}"),
                    format!("quota-hide-upstream-{}-{index}", account.id),
                    quota_relay_report_hide_key(account, report),
                    cx,
                ));
                sub = sub.child(sub_header);

                let mut rendered_body = false;
                for limit in &report.limits {
                    sub = sub.child(limit_row(limit, &theme));
                    rendered_body = true;
                }
                if let Some(line) = report_balance_line(report) {
                    sub = sub.child(line);
                    rendered_body = true;
                }
                if let Some(age) = report.cached_snapshot() {
                    sub = sub.child(cached_snapshot_line(
                        age,
                        report.notice().is_some() || report.has_error(),
                        &theme,
                    ));
                    rendered_body = true;
                }
                if let Some(notice) = report.notice() {
                    sub = sub.child(notice_box(notice, &theme));
                    rendered_body = true;
                }
                if report.has_error()
                    && let Some(error) = report.usage_error()
                {
                    sub = sub.child(error_box(&error, &theme));
                    rendered_body = true;
                }
                if !rendered_body {
                    let fallback = report
                        .last_used()
                        .map(|last| {
                            if is_zh() {
                                format!("最近使用：{last}")
                            } else {
                                format!("Last used: {last}")
                            }
                        })
                        .unwrap_or_else(|| {
                            zh_text("Connected via Magpie", "已通过 Magpie 接入").to_string()
                        });
                    sub = sub.child(
                        div()
                            .text_size(crate::ui_scale::px(10.0))
                            .text_color(theme.TEXT_FAINT)
                            .child(fallback),
                    );
                }
                card = card.child(sub);
            }
        } else if account.usage_reports.len() > 1 {
            // Never blend unrelated logins: each report keeps its limits,
            // balance, and error under its own subheader.
            for report in &account.usage_reports {
                card = card.child(
                    div()
                        .min_w_0()
                        .truncate()
                        .text_size(crate::ui_scale::px(10.0))
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(theme.TEXT_FAINT)
                        .child(report.title()),
                );
                for limit in &report.limits {
                    card = card.child(limit_row(limit, &theme));
                }
                if let Some(line) = report_balance_line(report) {
                    card = card.child(line);
                }
                if let Some(notice) = report.notice() {
                    card = card.child(notice_box(notice, &theme));
                }
                if report.has_error()
                    && let Some(error) = report.usage_error()
                {
                    card = card.child(error_box(&error, &theme));
                }
            }
        } else {
            for limit in effective_limits(account) {
                card = card.child(limit_row(limit, &theme));
            }
            if let Some(report) = account.usage_reports.first() {
                if let Some(line) = report_balance_line(report) {
                    card = card.child(line);
                }
                if let Some(notice) = report.notice() {
                    card = card.child(notice_box(notice, &theme));
                }
            }
        }
        if !account.is_relay_quota_only()
            && account.usage_reports.len() <= 1
            && let Some(error) = account.usage_error()
        {
            card = card.child(error_box(&error, &theme));
        }

        let resets: Vec<accounts::BankedReset> = account.offerable_resets().cloned().collect();
        if !resets.is_empty() {
            let mut row = div().flex().flex_wrap().gap(px(6.0));
            for (index, reset) in resets.into_iter().enumerate() {
                let chip_id = ("quota-reset", index);
                let debug_account = account.id.clone();
                let label = reset.pill_label();
                row = row.child(
                    div()
                        .id(chip_id)
                        .debug_selector(move || format!("quota-reset-{debug_account}-{index}"))
                        .flex_none()
                        .h(crate::ui_scale::px(22.0))
                        .px(px(9.0))
                        .flex()
                        .items_center()
                        .rounded_full()
                        .bg(theme.ACCENT.opacity(0.16))
                        .text_size(crate::ui_scale::px(10.0))
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(theme.ACCENT)
                        .cursor_pointer()
                        .hover(|el| el.bg(theme.ACCENT.opacity(0.26)))
                        .on_mouse_down(
                            gpui::MouseButton::Left,
                            cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                this.close_quota_popover(cx);
                                this.open_usage_reset(&reset, cx);
                            }),
                        )
                        .child(label),
                );
            }
            card = card.child(row);
        }
        card.into_any_element()
    }

    fn render_other_account_card(
        &self,
        account: &accounts::Account,
        active_id: Option<&str>,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let theme = Theme::global();
        let debug_id = account.id.clone();
        let mut card = div()
            .debug_selector(move || format!("quota-account-{debug_id}"))
            .flex_none()
            .w_full()
            .min_w_0()
            .rounded_xl()
            .border_1()
            .border_color(theme.PANEL_BORDER.opacity(0.55))
            .bg(theme.TOOL_BG)
            .p_3()
            .flex()
            .flex_col()
            .gap(px(4.0))
            .child(self.account_header_row(account, active_id, &theme, cx))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .text_size(crate::ui_scale::px(10.0))
                    .text_color(theme.OK)
                    .child(status_dot(theme.OK))
                    .child(div().min_w_0().truncate().child(if is_zh() {
                        format!("已连接 · {}", account.auth_kind)
                    } else {
                        format!("Connected · {}", account.auth_kind)
                    })),
            );
        for report in &account.usage_reports {
            for (key, value) in &report.extra_info {
                if !QUIET_EXTRA_KEYS.contains(&key.as_str()) || value.trim().is_empty() {
                    continue;
                }
                card = card.child(
                    div()
                        .min_w_0()
                        .truncate()
                        .text_size(crate::ui_scale::px(10.0))
                        .text_color(theme.TEXT_DIM)
                        .child(format!("{key}: {value}")),
                );
            }
        }
        card.into_any_element()
    }

    fn render_expired_account_card(
        &self,
        account: &accounts::Account,
        _window: &Window,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let theme = Theme::global();
        let debug_id = account.id.clone();
        let signin_id = format!("quota-expired-signin-{}", account.id);
        let signin_debug = signin_id.clone();
        div()
            .debug_selector(move || format!("quota-account-{debug_id}"))
            .flex_none()
            .w_full()
            .min_w_0()
            .rounded_xl()
            .border_1()
            .border_color(theme.WARN.opacity(0.35))
            .bg(theme.WARN.opacity(0.10))
            .p_3()
            .flex()
            .flex_col()
            .gap(px(6.0))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .min_w_0()
                    .child(account_logo(account, 16.0, theme.WARN))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(crate::ui_scale::px(12.0))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(theme.TEXT)
                            .child(account.display_name.clone()),
                    )
                    .child(mini_badge(
                        zh_text("Session expired", "登录已过期").into(),
                        theme.WARN.opacity(0.18),
                        theme.WARN,
                    ))
                    .child(self.quota_hide_button(
                        format!("quota-hide-account-{}", account.id),
                        format!("quota-hide-account-{}", account.id),
                        quota_account_hide_key(account),
                        cx,
                    )),
            )
            .child(
                div()
                    .text_size(crate::ui_scale::px(10.5))
                    .text_color(theme.TEXT_DIM)
                    .child(zh_text(
                        "This login stopped working. Sign in again to keep using it.",
                        "此登录已失效。重新登录后即可继续使用。",
                    )),
            )
            .child(
                div()
                    .id(signin_id)
                    .debug_selector(move || signin_debug.clone())
                    .flex_none()
                    .h(crate::ui_scale::px(24.0))
                    .px(px(9.0))
                    .flex()
                    .items_center()
                    .rounded_full()
                    .bg(theme.WARN.opacity(0.18))
                    .text_size(crate::ui_scale::px(10.5))
                    .font_weight(gpui::FontWeight::MEDIUM)
                    .text_color(theme.WARN)
                    .cursor_pointer()
                    .hover(|el| el.bg(theme.WARN.opacity(0.28)))
                    .on_mouse_down(
                        gpui::MouseButton::Left,
                        cx.listener(|this, _, window, cx| {
                            cx.stop_propagation();
                            this.close_quota_popover(cx);
                            this.open_accounts_for_active(window, cx);
                        }),
                    )
                    .child(zh_text("Sign in again", "重新登录")),
            )
            .into_any_element()
    }
}
