//! Connected accounts: which OAuth logins and API keys the runtime can use,
//! fetched from `jcode auth status --json` and shown with provider logos.
//!
//! Keep the full runtime catalog so users can see both connected accounts and
//! supported providers they have not configured yet.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

static AUTH_REFRESH: (Mutex<u64>, std::sync::Condvar) = (Mutex::new(0), std::sync::Condvar::new());
static REFRESHING: AtomicBool = AtomicBool::new(false);
static FORCE_REFRESH: AtomicBool = AtomicBool::new(false);
static LAST_UPDATED_UNIX_MS: AtomicU64 = AtomicU64::new(0);

/// Per-relay summary of one forced Magpie refresh, from the kernel's
/// `providers[].magpie_refresh` object (`jcode usage --json` with
/// `JCODE_USAGE_FORCE_REFRESH=1`). The same summary object is repeated on
/// every account entry produced by that relay, so consumers must aggregate
/// by `relay`, never by summing entries.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MagpieRefreshSummary {
    /// Normalized relay key (`extra_info` `Magpie relay`, lowercased, or the
    /// relay account id assigned during `merge_usage`).
    pub relay: String,
    pub attempted: u64,
    pub succeeded: u64,
    pub failed: u64,
    /// Present on any incomplete refresh: `failed > 0`, the refetch after a
    /// successful POST failed (`failed` may still be 0 then), or the
    /// terminal 0/0/0 row when `force_refresh` found no refreshable target.
    pub error: Option<String>,
    /// RFC3339 UTC; present only on a fully successful refetch. Cleared
    /// when the post-POST refetch fails, even if `succeeded > 0`.
    pub refreshed_at: Option<String>,
}

impl MagpieRefreshSummary {
    /// True only for a fully successful relay refresh: something refreshed,
    /// no error was reported, and the refetch timestamp is present. A
    /// POST that succeeded but whose refetch failed (`error` set,
    /// `refreshed_at` cleared, `failed` possibly 0) is not authoritative.
    pub fn is_authoritative(&self) -> bool {
        self.succeeded > 0 && self.error.is_none() && self.refreshed_at.is_some()
    }

    fn parse(relay: String, value: &serde_json::Value) -> Option<Self> {
        let attempted = value.get("attempted").and_then(|v| v.as_u64()).unwrap_or(0);
        let succeeded = value.get("succeeded").and_then(|v| v.as_u64()).unwrap_or(0);
        let failed = value.get("failed").and_then(|v| v.as_u64()).unwrap_or(0);
        let error = value
            .get("error")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_owned);
        // A bare 0/0/0 row (background poll) carries no information and is
        // dropped. But the kernel's terminal row for `force_refresh` with
        // no refreshable target is also 0/0/0 — with `error` set. That row
        // must survive so the outcome classifies as Failed with the
        // kernel's own error text instead of a fabricated success.
        if attempted == 0 && succeeded == 0 && failed == 0 && error.is_none() {
            return None;
        }
        Some(Self {
            relay,
            attempted,
            succeeded,
            failed,
            error,
            refreshed_at: value
                .get("refreshed_at")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_owned),
        })
    }
}

/// Outcome class of the most recent manual (forced) refresh.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ManualRefreshOutcomeKind {
    /// Every attempted Magpie account refreshed, or (legacy/non-Magpie) the
    /// usage command completed successfully.
    Succeeded,
    PartiallyFailed,
    Failed,
}

/// Recorded result of one completed manual refresh generation. Totals are
/// summed across distinct relays only (each relay counted once).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManualRefreshOutcome {
    pub generation: u64,
    pub completed_unix_ms: u64,
    pub kind: ManualRefreshOutcomeKind,
    /// True when at least one relay carried `magpie_refresh`.
    pub has_magpie_summary: bool,
    pub attempted: u64,
    pub succeeded: u64,
    pub failed: u64,
    pub error: Option<String>,
    /// Latest `refreshed_at` among deduped relay summaries, when any succeeded.
    pub refreshed_at: Option<String>,
}

/// Evidence from one forced fetch used to classify a manual refresh whose
/// `magpie_refresh` summaries are empty (legacy binary, or configured
/// Magpie relay that produced no usable summary). Without this evidence an
/// empty-summary fetch would be misreported as a successful refresh.
#[derive(Debug, Clone, Default)]
pub struct ManualRefreshEvidence {
    /// The usage/auth command itself failed.
    pub command_error: Option<String>,
    /// First per-report usage error seen in this fetch, when any.
    pub report_error: Option<String>,
    /// A Magpie relay is configured (relay account/report present, or a
    /// Magpie-looking named provider in config).
    pub has_configured_magpie: bool,
    /// At least one Magpie relay report carried actual quota windows (or a
    /// balance) without an error.
    pub has_valid_magpie_window: bool,
}

/// Generation-tracked manual refresh lifecycle. A generation is accepted
/// only while none is in flight (double-click safe), and only completion of
/// that exact generation clears the busy state, so an earlier background
/// snapshot can never end a later manual refresh early.
#[derive(Debug, Default)]
pub struct ManualRefreshState {
    next_generation: u64,
    in_flight: Option<u64>,
    last_outcome: Option<ManualRefreshOutcome>,
}

impl ManualRefreshState {
    pub const fn new() -> Self {
        Self {
            next_generation: 0,
            in_flight: None,
            last_outcome: None,
        }
    }

    /// Begin a new manual refresh. Returns its generation, or `None` when a
    /// manual refresh is already in flight.
    pub fn begin(&mut self) -> Option<u64> {
        if self.in_flight.is_some() {
            return None;
        }
        self.next_generation = self.next_generation.saturating_add(1).max(1);
        self.in_flight = Some(self.next_generation);
        Some(self.next_generation)
    }

    pub fn in_flight_generation(&self) -> Option<u64> {
        self.in_flight
    }

    pub fn last_outcome(&self) -> Option<&ManualRefreshOutcome> {
        self.last_outcome.as_ref()
    }

    /// Complete `generation` with the deduped relay summaries of its fetch.
    /// Legacy-compatible entry point: an empty summary list with no command
    /// error is classified as a (legacy) success. The poller uses
    /// [`Self::complete_with_evidence`] so a zero-summary fetch from a
    /// configured Magpie relay cannot masquerade as success.
    /// Returns the recorded outcome, or `None` when `generation` is not the
    /// in-flight generation (stale completion is ignored).
    pub fn complete(
        &mut self,
        generation: u64,
        completed_unix_ms: u64,
        summaries: &[MagpieRefreshSummary],
        command_error: Option<String>,
    ) -> Option<ManualRefreshOutcome> {
        self.complete_with_evidence(
            generation,
            completed_unix_ms,
            summaries,
            ManualRefreshEvidence {
                command_error,
                ..Default::default()
            },
        )
    }

    /// Complete `generation` with relay summaries plus fetch evidence.
    /// A summary with `error.is_some()` counts as incomplete even when
    /// `failed == 0` (POST succeeded but the refetch failed): the outcome
    /// is `PartiallyFailed` when anything succeeded, else `Failed`.
    pub fn complete_with_evidence(
        &mut self,
        generation: u64,
        completed_unix_ms: u64,
        summaries: &[MagpieRefreshSummary],
        evidence: ManualRefreshEvidence,
    ) -> Option<ManualRefreshOutcome> {
        if self.in_flight != Some(generation) {
            return None;
        }
        let mut deduped: Vec<&MagpieRefreshSummary> = Vec::new();
        for summary in summaries {
            if !deduped.iter().any(|seen| seen.relay == summary.relay) {
                deduped.push(summary);
            }
        }
        let attempted: u64 = deduped.iter().map(|s| s.attempted).sum();
        let succeeded: u64 = deduped.iter().map(|s| s.succeeded).sum();
        let failed: u64 = deduped.iter().map(|s| s.failed).sum();
        let non_empty = |value: Option<String>| value.filter(|v| !v.trim().is_empty());
        let command_error = non_empty(evidence.command_error);
        let report_error = non_empty(evidence.report_error);
        let any_summary_error = deduped.iter().any(|s| s.error.is_some());
        let mut error = command_error
            .clone()
            .or_else(|| {
                deduped
                    .iter()
                    .find_map(|summary| summary.error.clone())
            })
            .or_else(|| report_error.clone());
        let refreshed_at = deduped
            .iter()
            .filter(|summary| summary.error.is_none())
            .filter(|summary| summary.succeeded > 0)
            .filter_map(|summary| summary.refreshed_at.clone())
            .max();
        let kind = if deduped.is_empty() {
            if command_error.is_some() || report_error.is_some() {
                ManualRefreshOutcomeKind::Failed
            } else if evidence.has_configured_magpie && !evidence.has_valid_magpie_window {
                if error.is_none() {
                    // 面向用户的胶囊文案会直接展示该错误，保持简短技术描述，
                    // 与命令级失败文案同风格。
                    error = Some("no usable Magpie quota data returned".to_string());
                }
                ManualRefreshOutcomeKind::Failed
            } else {
                // 旧版 `jcode.exe` 兼容：未配置 Magpie，或已有无报错的
                // 实际额度窗口报告且命令成功。
                ManualRefreshOutcomeKind::Succeeded
            }
        } else if failed == 0 && !any_summary_error && command_error.is_none() {
            ManualRefreshOutcomeKind::Succeeded
        } else if succeeded > 0 && command_error.is_none() {
            ManualRefreshOutcomeKind::PartiallyFailed
        } else {
            ManualRefreshOutcomeKind::Failed
        };
        let outcome = ManualRefreshOutcome {
            generation,
            completed_unix_ms,
            kind,
            has_magpie_summary: !deduped.is_empty(),
            attempted,
            succeeded,
            failed,
            error,
            refreshed_at,
        };
        self.in_flight = None;
        self.last_outcome = Some(outcome.clone());
        Some(outcome)
    }
}

static MANUAL_REFRESH: Mutex<ManualRefreshState> = Mutex::new(ManualRefreshState::new());

fn manual_refresh_lock() -> std::sync::MutexGuard<'static, ManualRefreshState> {
    MANUAL_REFRESH
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Generation of the manual refresh currently in flight, if any.
pub fn manual_refresh_in_flight_generation() -> Option<u64> {
    manual_refresh_lock().in_flight_generation()
}

/// Whether a manual (forced) refresh is currently in flight.
pub fn is_manual_refresh_in_flight() -> bool {
    manual_refresh_in_flight_generation().is_some()
}

/// Recorded outcome of the most recently completed manual refresh, if any.
pub fn last_manual_refresh_outcome() -> Option<ManualRefreshOutcome> {
    manual_refresh_lock().last_outcome().cloned()
}

/// Test support: complete a begun generation without the poller thread, so
/// UI tests that click Refresh do not leak an in-flight generation into
/// later tests in the same process.
#[cfg(feature = "test-support")]
pub fn complete_manual_refresh_for_tests(
    generation: u64,
    summaries: &[MagpieRefreshSummary],
    command_error: Option<String>,
) -> Option<ManualRefreshOutcome> {
    manual_refresh_lock().complete(generation, now_unix_ms(), summaries, command_error)
}

/// 镜像内核 `profile_name_looks_like_magpie`：名称本身或任一非字母数字
/// 分隔的词段等于 `magpie`。
fn provider_name_looks_like_magpie(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    lower == "magpie"
        || lower
            .split(|c: char| !c.is_ascii_alphanumeric())
            .any(|part| part == "magpie")
}

/// 镜像内核 `url_looks_like_magpie`：主机或路径含 magpie，或环回地址
/// 使用默认端口 3425。
fn base_url_looks_like_magpie(base_url: &str) -> bool {
    let Ok(parsed) = reqwest::Url::parse(base_url.trim()) else {
        return false;
    };
    let host = parsed
        .host_str()
        .map(|host| host.trim().to_ascii_lowercase())
        .unwrap_or_default();
    if host.contains("magpie") {
        return true;
    }
    if parsed.path().to_ascii_lowercase().contains("/magpie") {
        return true;
    }
    matches!(host.as_str(), "127.0.0.1" | "localhost" | "::1" | "[::1]")
        && parsed.port() == Some(3425)
}

/// 配置里是否声明了 Magpie 形态的具名供应商（内核的端点判定未对外
/// 导出，桌面端按同一规则镜像）。`Config::load()` 的环境变量覆盖只
/// 作用于默认供应商/模型字段，不改变 `providers` 表本身。
fn config_has_magpie_provider() -> bool {
    let config = jcode_base::config::Config::load();
    config.providers.iter().any(|(name, provider)| {
        provider_name_looks_like_magpie(name) || base_url_looks_like_magpie(&provider.base_url)
    })
}

/// Sets `REFRESHING` on creation and clears it on drop, including panic
/// unwind, so a failed or panicking fetch can never leave the UI stuck in
/// the refreshing state. The flag is passed in so tests can exercise the
/// guard against a local flag instead of the process-wide one.
struct RefreshingGuard<'a>(&'a AtomicBool);

impl<'a> RefreshingGuard<'a> {
    fn new(flag: &'a AtomicBool) -> Self {
        flag.store(true, Ordering::SeqCst);
        Self(flag)
    }
}

impl Drop for RefreshingGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

/// Whether a refresh is in flight.
pub fn is_refreshing() -> bool {
    REFRESHING.load(Ordering::SeqCst)
}

/// Unix epoch milliseconds of the last published snapshot, if any.
pub fn last_updated_unix_ms() -> Option<u64> {
    match LAST_UPDATED_UNIX_MS.load(Ordering::SeqCst) {
        0 => None,
        ms => Some(ms),
    }
}

/// Wake account feeds after a native login without waiting for the slow poll.
pub fn request_refresh() {
    REFRESHING.store(true, Ordering::SeqCst);
    if let Ok(mut generation) = AUTH_REFRESH.0.lock() {
        *generation = generation.wrapping_add(1);
        AUTH_REFRESH.1.notify_all();
    }
}

/// Wake account feeds for an explicit user Refresh click, asking `jcode usage`
/// to force-refresh deferred relay caches (such as Magpie `agy-cli`).
///
/// Returns the accepted refresh generation, or `None` when a manual refresh
/// is already in flight (the click is ignored instead of queueing a second
/// concurrent forced fetch). The generation completes only when the poller
/// finishes the forced fetch it triggered; see [`ManualRefreshState`].
pub fn request_force_refresh() -> Option<u64> {
    let generation = manual_refresh_lock().begin()?;
    FORCE_REFRESH.store(true, Ordering::SeqCst);
    request_refresh();
    Some(generation)
}

/// One supported provider, as reported by the CLI's canonical auth report.
#[derive(Debug, Clone, PartialEq)]
pub struct Account {
    /// Stable provider id (`claude`, `openai-api`, ...): keys the logo lookup.
    pub id: String,
    pub display_name: String,
    /// `available`, `expired`, or `not_configured`.
    pub status: String,
    /// `OAuth`, `API key`, `CLI`, `device code`, ...
    pub auth_kind: String,
    /// Human method line, e.g. "API key (`OPENAI_API_KEY`)".
    pub method: String,
    /// Every rolling or model-specific limit reported by `jcode usage`.
    pub limits: Vec<UsageLimit>,
    /// Keep each OAuth account's report separate, never sum unrelated logins.
    pub usage_reports: Vec<UsageReport>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct UsageReport {
    pub provider_name: String,
    pub account_label: Option<String>,
    pub limits: Vec<UsageLimit>,
    pub extra_info: Vec<(String, String)>,
    /// A banked usage reset this login can redeem, from `jcode usage --json`.
    pub banked_reset: Option<BankedReset>,
}

/// Read-only reset availability. Redeeming always needs a fresh, confirmed
/// preparation against the provider, never these cached facts alone.
#[derive(Debug, Clone, PartialEq)]
pub struct BankedReset {
    pub provider: ResetProvider,
    /// Login the reset is pinned to. `None` is the default login.
    pub account_label: Option<String>,
    pub available_count: u64,
    /// The limit is actually enforced, so a reset helps right now.
    pub limit_reached: bool,
    /// RFC3339 time the next reset becomes available when none is left.
    pub next_available_at: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResetProvider {
    OpenAi,
    Claude,
}

impl ResetProvider {
    /// Harness API provider id for usage invalidation.
    pub fn api_id(self) -> &'static str {
        match self {
            Self::OpenAi => "openai",
            Self::Claude => "claude",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::OpenAi => "OpenAI",
            Self::Claude => "Claude",
        }
    }
}

impl BankedReset {
    fn parse(value: &serde_json::Value) -> Option<Self> {
        let provider = match value.get("provider")?.as_str()? {
            "openai" => ResetProvider::OpenAi,
            "claude" => ResetProvider::Claude,
            _ => return None,
        };
        let text = |key: &str| value.get(key).and_then(|v| v.as_str()).map(str::to_owned);
        Some(Self {
            provider,
            account_label: text("account_label"),
            available_count: value.get("available_count")?.as_u64()?,
            limit_reached: value
                .get("limit_reached")
                .and_then(|v| v.as_bool())
                .unwrap_or(false),
            next_available_at: text("next_available_at"),
        })
    }

    /// Worth offering: redeemable now. Availability can be inspected before
    /// limits bind, but neither provider's reset should be offered early.
    pub fn offerable(&self) -> bool {
        self.available_count > 0 && self.limit_reached
    }

    /// Compact pill caption.
    pub fn pill_label(&self) -> String {
        match (self.provider, self.available_count) {
            (ResetProvider::OpenAi, count) if count > 1 => format!("Reset limits · {count}"),
            (ResetProvider::OpenAi, _) => "Reset limits".to_string(),
            (ResetProvider::Claude, _) => "Reset session".to_string(),
        }
    }
}

pub const USAGE_ESTIMATE_NOTE: &str = "Recorded by Jcode. API-equivalent estimates, not your ChatGPT bill. Today starts at local midnight. Lifetime covers recorded history only.";

/// `extra_info` key carrying the CLI's quota fetch error for a login.
pub const USAGE_ERROR_KEY: &str = "Usage error";
/// `extra_info` key emitted by `jcode usage --json` naming the Magpie relay profile.
pub const MAGPIE_RELAY_KEY: &str = "Magpie relay";
/// `extra_info` key naming the upstream provider slug inside a Magpie relay.
pub const MAGPIE_PROVIDER_KEY: &str = "Magpie provider";
/// `extra_info` key classifying a Magpie upstream entry (`subscription`, `plan`, `balance`).
pub const MAGPIE_KIND_KEY: &str = "Magpie kind";
/// `extra_info` key carrying a non-fatal warning alongside cached quota windows.
pub const USAGE_NOTICE_KEY: &str = "Notice";
/// `extra_info` key carrying the relative age of a cached relay snapshot (`asOf`).
pub const USAGE_CACHED_SNAPSHOT_KEY: &str = "Cached snapshot";
/// Synthetic `Account::auth_kind` for quota-only Magpie relay entries.
pub const MAGPIE_RELAY_AUTH_KIND: &str = "Magpie";
/// Synthetic `Account::auth_kind` for quota data read from local apps (T3 Code,
/// OpenCode, Antigravity) without an OiiO-managed login.
pub const LOCAL_QUOTA_AUTH_KIND: &str = "Local quota";

impl UsageReport {
    pub fn title(&self) -> String {
        match &self.account_label {
            Some(label) => format!("{} · {label}", self.provider_name),
            None => self.provider_name.clone(),
        }
    }

    pub fn is_active(&self) -> bool {
        self.provider_name.trim_end().ends_with('✦')
    }

    pub fn is_magpie_relay(&self) -> bool {
        self.magpie_relay_profile().is_some() || self.provider_name.contains("[Magpie]")
    }

    pub fn magpie_relay_profile(&self) -> Option<&str> {
        self.extra_info.iter().find_map(|(key, value)| {
            let trimmed = value.trim();
            (key == MAGPIE_RELAY_KEY && !trimmed.is_empty()).then_some(trimmed)
        })
    }

    pub fn magpie_provider_slug(&self) -> Option<&str> {
        self.extra_info.iter().find_map(|(key, value)| {
            let trimmed = value.trim();
            (key == MAGPIE_PROVIDER_KEY && !trimmed.is_empty()).then_some(trimmed)
        })
    }

    pub fn magpie_kind(&self) -> Option<&str> {
        self.extra_info.iter().find_map(|(key, value)| {
            let trimmed = value.trim();
            (key == MAGPIE_KIND_KEY && !trimmed.is_empty()).then_some(trimmed)
        })
    }

    pub fn notice(&self) -> Option<&str> {
        self.extra_info.iter().find_map(|(key, value)| {
            let trimmed = value.trim();
            (key == USAGE_NOTICE_KEY && !trimmed.is_empty()).then_some(trimmed)
        })
    }

    /// A stale sibling sign-in (Magpie could not renew it) whose cached
    /// limits must not override the live account for the same provider.
    pub fn has_stale_sign_in_notice(&self) -> bool {
        self.notice().is_some_and(|notice| {
            let lower = notice.to_ascii_lowercase();
            lower.contains("due to be renewed")
                || lower.contains("sign-in is due")
                || lower.contains("needs to be renewed")
        }) || self.has_error()
    }

    pub fn cached_snapshot(&self) -> Option<&str> {
        self.extra_info.iter().find_map(|(key, value)| {
            let trimmed = value.trim();
            (key == USAGE_CACHED_SNAPSHOT_KEY && !trimmed.is_empty()).then_some(trimmed)
        })
    }

    pub fn last_used(&self) -> Option<&str> {
        self.extra_info.iter().find_map(|(key, value)| {
            let trimmed = value.trim();
            (key == "Last used" && !trimmed.is_empty()).then_some(trimmed)
        })
    }

    /// Clean title for UI cards without redundant `[Magpie]` / `✦` suffixes
    /// when those are rendered as structured badges.
    pub fn display_title(&self) -> String {
        if !self.is_magpie_relay() {
            return self.title();
        }
        let cleaned = self
            .provider_name
            .trim()
            .trim_end_matches('✦')
            .trim_end()
            .strip_suffix("[Magpie]")
            .unwrap_or(self.provider_name.trim().trim_end_matches('✦'))
            .trim();
        let base = if cleaned.is_empty() {
            self.provider_name.as_str()
        } else {
            cleaned
        };
        match &self.account_label {
            Some(label) => format!("{base} · {label}"),
            None => base.to_string(),
        }
    }

    /// Canonical `logo()` id for an upstream Magpie report when recognizable.
    pub fn logo_provider_id(&self) -> Option<&'static str> {
        let slug = self
            .magpie_provider_slug()
            .map(|s| s.to_ascii_lowercase())
            .unwrap_or_default();
        match slug.as_str() {
            "agy-cli" | "agy" | "antigravity" => return Some("antigravity"),
            "codex" | "chatgpt" | "openai" => return Some("openai"),
            "claude" | "claude-code" | "anthropic" => return Some("claude"),
            "gemini" | "gemini-cli" | "google" => return Some("gemini"),
            "copilot" | "github-copilot" => return Some("copilot"),
            "cursor" => return Some("cursor"),
            "openrouter" => return Some("openrouter"),
            "deepseek" => return Some("deepseek"),
            "xai" | "grok" => return Some("xai"),
            "minimax" => return Some("minimax"),
            "kimi" | "moonshot" | "moonshotai" => return Some("kimi"),
            "zhipu" | "zai" | "glm" => return Some("zai"),
            "qwen" | "alibaba" => return Some("alibaba-coding-plan"),
            "ollama" => return Some("ollama"),
            "lmstudio" => return Some("lmstudio"),
            "mistral" => return Some("mistral"),
            "groq" => return Some("groq"),
            "perplexity" => return Some("perplexity"),
            _ => {}
        }
        let lower = self.display_title().to_ascii_lowercase();
        if lower.starts_with("antigravity") {
            Some("antigravity")
        } else if lower.starts_with("chatgpt") || lower.starts_with("openai") {
            Some("openai")
        } else if lower.starts_with("claude") || lower.starts_with("anthropic") {
            Some("claude")
        } else if lower.starts_with("gemini") {
            Some("gemini")
        } else if lower.starts_with("copilot") || lower.starts_with("github copilot") {
            Some("copilot")
        } else {
            None
        }
    }

    pub fn max_usage_percent(&self) -> Option<f32> {
        self.limits
            .iter()
            .map(|limit| limit.usage_percent)
            .filter(|percent| percent.is_finite())
            .map(|percent| percent.clamp(0.0, 100.0))
            .reduce(f32::max)
    }

    /// One short dollar figure for a usage period, e.g. `$0.02` or `$0.00`.
    /// The full token and caveat text stays in [`Self::period_detail`].
    pub fn period_amount(&self, period: &str) -> Option<String> {
        let text = self.period_detail(period)?;
        if text.starts_with("No recorded usage") {
            return Some("$0.00".into());
        }
        let start = text.find('$')?;
        let amount: String = text[start + 1..]
            .chars()
            .take_while(|c| c.is_ascii_digit() || *c == '.')
            .collect();
        amount
            .parse::<f64>()
            .ok()
            .map(|value| format!("${value:.2}"))
    }

    pub fn period_detail(&self, period: &str) -> Option<&str> {
        self.extra_info
            .iter()
            .find(|(key, _)| key == period)
            .map(|(_, value)| value.as_str())
    }

    pub fn plan_label(&self) -> Option<&str> {
        self.extra_info.iter().find_map(|(key, value)| {
            let trimmed = value.trim();
            (key == "Plan" && !trimmed.is_empty()).then_some(trimmed)
        })
    }

    pub fn balance_summary(&self) -> Option<(&str, &str)> {
        const KEYS: [&str; 5] = [
            "Balance",
            "Remaining",
            "Inference spending limit remaining",
            "Credits",
            "Credit balance",
        ];
        self.extra_info
            .iter()
            .find(|(key, value)| KEYS.contains(&key.as_str()) && !value.trim().is_empty())
            .map(|(key, value)| (key.as_str(), value.as_str()))
    }

    pub fn has_error(&self) -> bool {
        self.usage_error().is_some()
    }

    /// Short, human reason quota could not be fetched, if it failed.
    pub fn usage_error(&self) -> Option<String> {
        let (_, error) = self
            .extra_info
            .iter()
            .find(|(key, _)| key == USAGE_ERROR_KEY)?;
        let lower = error.to_ascii_lowercase();
        Some(if lower.contains("429") || lower.contains("rate limit") {
            "the provider's usage endpoint is rate limiting requests. Jcode will retry automatically".into()
        } else if lower.contains("expired") || lower.contains("401") {
            "the login needs to be refreshed. Sign in again from Accounts".into()
        } else {
            error
                .lines()
                .next()
                .unwrap_or(error)
                .chars()
                .take(160)
                .collect()
        })
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct UsageLimit {
    pub name: String,
    /// Percentage consumed, clamped by the UI when painted.
    pub usage_percent: f32,
    pub reset_in: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum QuotaModelPool {
    Gemini,
    ClaudeOrGpt,
}

fn quota_pool_for_model(model: &str) -> Option<QuotaModelPool> {
    let stripped = model
        .trim()
        .rsplit_once('/')
        .map(|(_, rest)| rest)
        .unwrap_or(model.trim())
        .to_ascii_lowercase();
    if stripped.is_empty() {
        return None;
    }
    if stripped.contains("gemini") {
        Some(QuotaModelPool::Gemini)
    } else if stripped.contains("claude")
        || stripped.contains("sonnet")
        || stripped.contains("opus")
        || stripped.contains("haiku")
        || stripped.contains("gpt")
        || stripped.contains("chatgpt")
        || stripped.contains("codex")
        || stripped == "o1"
        || stripped.starts_with("o1-")
        || stripped == "o3"
        || stripped.starts_with("o3-")
        || stripped == "o4"
        || stripped.starts_with("o4-")
    {
        Some(QuotaModelPool::ClaudeOrGpt)
    } else {
        None
    }
}

fn quota_pool_for_limit_name(name: &str) -> Option<QuotaModelPool> {
    let lower = name.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return None;
    }
    let has_gemini = lower.contains("gemini");
    let has_claude_or_gpt = lower.contains("claude") || lower.contains("gpt");
    match (has_gemini, has_claude_or_gpt) {
        (true, false) => Some(QuotaModelPool::Gemini),
        (false, true) => Some(QuotaModelPool::ClaudeOrGpt),
        _ => None,
    }
}

/// Filter `limits` to the active model's quota pool when a provider splits
/// usage into disjoint model-family pools (such as Antigravity's `Gemini · ...`
/// vs `Claude & GPT · ...`). Single-pool providers keep all limits untouched.
pub fn limits_for_model<'a>(
    limits: &'a [UsageLimit],
    model: Option<&str>,
) -> Vec<&'a UsageLimit> {
    let Some(target_pool) = model.and_then(quota_pool_for_model) else {
        return limits.iter().collect();
    };
    let has_target_pool = limits
        .iter()
        .any(|limit| quota_pool_for_limit_name(&limit.name) == Some(target_pool));
    let has_other_pool = limits.iter().any(|limit| {
        quota_pool_for_limit_name(&limit.name)
            .is_some_and(|pool| pool != target_pool)
    });
    if has_target_pool && has_other_pool {
        limits
            .iter()
            .filter(|limit| quota_pool_for_limit_name(&limit.name) == Some(target_pool))
            .collect()
    } else {
        limits.iter().collect()
    }
}

/// Upstream slug candidates embedded in a routed model string such as
/// `magpie:opencode-go/muse-ember-1.1`, `opencode-go/deepseek-v4.1-flash`,
/// or `magpie:agy-cli/gemini-4-neon`. Splitting only on the first `/`
/// yields `magpie:opencode-go`, which never matches the upstream slug.
pub fn model_upstream_candidates(model: &str) -> Vec<String> {
    let trimmed = model.trim();
    if !trimmed.contains('/') && !trimmed.contains(':') {
        return Vec::new();
    }
    let mut candidates: Vec<String> = Vec::new();
    let segments: Vec<&str> = trimmed.split('/').collect();
    let routed: &[&str] = if segments.len() > 1 {
        &segments[..segments.len() - 1]
    } else {
        segments.as_slice()
    };
    for segment in routed {
        for part in segment.split(':') {
            let part = part.trim().to_ascii_lowercase();
            if !part.is_empty() && !candidates.contains(&part) {
                candidates.push(part);
            }
        }
    }
    candidates
}

pub fn magpie_slug_matches(slug: &str, candidates: &[String]) -> bool {
    let slug = slug.trim().to_ascii_lowercase();
    candidates.iter().any(|prefix| {
        slug == *prefix
            || matches!(
                (prefix.as_str(), slug.as_str()),
                ("agy" | "antigravity", "agy-cli")
                    | ("agy-cli", "agy" | "antigravity")
                    | ("openai" | "chatgpt", "codex")
                    | ("codex", "openai" | "chatgpt")
                    | ("anthropic", "claude" | "claude-code")
                    | ("claude" | "claude-code", "anthropic")
                    | ("google", "gemini" | "gemini-cli")
            )
    })
}

impl Account {
    /// Synthetic quota-only account discovered from a local/configured Magpie
    /// relay. Shown in quota monitors and session usage summaries, never in
    /// sign-in, onboarding, or account management screens.
    pub fn is_relay_quota_only(&self) -> bool {
        self.auth_kind == MAGPIE_RELAY_AUTH_KIND
            || (!self.usage_reports.is_empty()
                && self.usage_reports.iter().all(UsageReport::is_magpie_relay))
    }

    /// Quota-only account backed by another local app's login (T3 Code's
    /// Antigravity/OpenCode probes). Hidden from sign-in only; rendered as a
    /// normal quota card with its own limits.
    pub fn is_local_quota_only(&self) -> bool {
        self.auth_kind == LOCAL_QUOTA_AUTH_KIND
    }

    /// Whether this row is quota-only and not an OiiO-managed credential.
    pub fn is_quota_only(&self) -> bool {
        self.is_relay_quota_only() || self.is_local_quota_only()
    }

    /// Best matching report for the active session model. For Magpie relays,
    /// matches `<upstream_slug>/...` model prefixes before falling back to the
    /// relay's `✦` active report.
    pub fn report_for_model(&self, model: Option<&str>) -> Option<&UsageReport> {
        if self.is_relay_quota_only()
            && let Some(model) = model
        {
            let candidates = model_upstream_candidates(model);
            if !candidates.is_empty() {
                let matches_prefix = |report: &&UsageReport| -> bool {
                    let Some(slug) = report.magpie_provider_slug() else {
                        return false;
                    };
                    magpie_slug_matches(slug, &candidates)
                };
                // Rank exact-upstream matches: active (`✦`) first, then
                // rich (limits/balance), then non-stale. A stale sibling
                // sign-in for the same provider must never win over the
                // live account merely because it appears first.
                let score = |report: &UsageReport| -> u8 {
                    (report.is_active() as u8) * 4
                        + ((!report.limits.is_empty() || report.balance_summary().is_some())
                            as u8)
                            * 2
                        + (!report.has_stale_sign_in_notice() as u8)
                };
                let mut best: Option<&UsageReport> = None;
                let mut best_score = 0u8;
                for report in self.usage_reports.iter().filter(|r| matches_prefix(r)) {
                    let s = score(report);
                    if best.is_none() || s > best_score {
                        best = Some(report);
                        best_score = s;
                    }
                }
                if let Some(best) = best {
                    return Some(best);
                }
            }
        }
        self.active_report()
    }

    /// The CLI marks its active OAuth login with ✦. Never blend unrelated logins.
    pub fn active_limits(&self) -> Option<&[UsageLimit]> {
        self.active_report()
            .map(|report| report.limits.as_slice())
            .or_else(|| {
                self.usage_reports
                    .is_empty()
                    .then_some(self.limits.as_slice())
            })
    }

    /// The active login's quota report, never a blend of unrelated logins.
    pub fn active_report(&self) -> Option<&UsageReport> {
        let active: Vec<_> = self
            .usage_reports
            .iter()
            .filter(|report| report.provider_name.trim_end().ends_with('✦'))
            .collect();
        match active.as_slice() {
            [report] => Some(report),
            [] => match self.usage_reports.as_slice() {
                [report] => Some(report),
                _ => None,
            },
            _ => None,
        }
    }

    pub fn max_usage_percent(&self) -> Option<f32> {
        let limits: &[UsageLimit] = match self.active_limits() {
            Some(limits) if !limits.is_empty() => limits,
            _ => &self.limits,
        };
        limits
            .iter()
            .map(|limit| limit.usage_percent)
            .filter(|percent| percent.is_finite())
            .map(|percent| percent.clamp(0.0, 100.0))
            .reduce(f32::max)
    }

    pub fn primary_limit(&self) -> Option<&UsageLimit> {
        let limits: &[UsageLimit] = match self.active_limits() {
            Some(limits) if !limits.is_empty() => limits,
            _ => &self.limits,
        };
        let mut best: Option<&UsageLimit> = None;
        for limit in limits {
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

    pub fn usage_error(&self) -> Option<String> {
        self.active_report()
            .and_then(UsageReport::usage_error)
            .or_else(|| self.usage_reports.iter().find_map(UsageReport::usage_error))
    }

    pub fn available(&self) -> bool {
        self.status == "available"
    }

    pub fn status_label(&self) -> &'static str {
        match self.status.as_str() {
            "available" if matches!(self.auth_kind.as_str(), "OAuth" | "device code") => {
                "Signed in"
            }
            "available" => "Connected",
            "expired" => "Expired · sign in again",
            "not_configured" if matches!(self.auth_kind.as_str(), "OAuth" | "device code") => {
                "Not signed in"
            }
            "not_configured" => "Not configured",
            _ => "Status unknown",
        }
    }

    /// Resets this account can offer, one per login, in report order.
    pub fn offerable_resets(&self) -> impl Iterator<Item = &BankedReset> {
        self.usage_reports
            .iter()
            .filter_map(|report| report.banked_reset.as_ref())
            .filter(|reset| reset.offerable())
    }

    pub fn shows_oauth_history(&self) -> bool {
        self.id == "openai" && self.status != "not_configured"
    }

    /// Jcode plan upgrade suggested by `jcode usage` when a daily included
    /// allowance is running out: (label, url). Only jcode.sh links are offered.
    pub fn upgrade_offer(&self) -> Option<(String, String)> {
        if self.id != "jcode" {
            return None;
        }
        self.usage_reports.iter().find_map(|report| {
            let (_, value) = report.extra_info.iter().find(|(key, _)| key == "Upgrade")?;
            let (label, url) = value.rsplit_once(": ")?;
            let url = url.trim();
            (url.starts_with("https://jcode.sh/") || url.starts_with("https://www.jcode.sh/"))
                .then(|| (label.trim().to_owned(), url.to_owned()))
        })
    }
}

/// Resolve the credential, not the model family (Claude can use OpenRouter).
/// The daemon may report a display name (`Claude`, `Anthropic`, `OpenAI`,
/// `GitHub Copilot`) rather than a canonical id, so normalize first.
pub fn credential_id(provider: &str, auth: Option<&str>) -> String {
    let api_key = auth == Some("api key");
    let provider = provider.trim().to_ascii_lowercase();
    let provider = provider
        .strip_prefix("openai-compatible:")
        .filter(|rest| !rest.is_empty())
        .map(str::to_owned)
        .unwrap_or(provider);
    match provider.as_str() {
        "anthropic" | "claude" if api_key => "anthropic-api".to_owned(),
        "anthropic" | "claude" | "claude-cli" => "claude".to_owned(),
        "openai" if api_key => "openai-api".to_owned(),
        "gemini" if api_key => "gemini-api".to_owned(),
        "github copilot" => "copilot".to_owned(),
        _ => provider,
    }
}

/// Bounded MRU, updated only on completed turns, never on tokens or quota polls.
pub fn record_use(recent: &mut Vec<String>, id: String) {
    if recent.first() == Some(&id) {
        return;
    }
    recent.retain(|previous| previous != &id);
    recent.insert(0, id);
    recent.truncate(3);
}

pub fn ordered<'a>(
    accounts: &'a [Account],
    active: Option<&str>,
    recent: &[String],
) -> Vec<&'a Account> {
    let mut rows: Vec<_> = accounts.iter().collect();
    rows.sort_by_key(|account| {
        let priority = if active == Some(account.id.as_str()) {
            0
        } else if let Some(index) = recent.iter().position(|id| id == &account.id) {
            index + 1
        } else if account.available() {
            4
        } else {
            5
        };
        (!account.available(), priority)
    });
    rows
}

/// Background feed of account snapshots. The UI polls `latest()`.
#[derive(Clone)]
pub struct Feed {
    updates: Arc<Mutex<Receiver<Vec<Account>>>>,
}

impl Feed {
    /// The most recent snapshot, if any arrived since the last poll.
    pub fn latest(&self) -> Option<Vec<Account>> {
        let receiver = self.updates.lock().ok()?;
        let mut latest = None;
        while let Ok(accounts) = receiver.try_recv() {
            latest = Some(accounts);
        }
        latest
    }
}

/// Fetch accounts now and then refresh periodically. Login state changes
/// rarely, so a slow poll keeps the surface honest without burning cycles.
///
/// Every window subscribes to one process-wide poller. A shared single-panel
/// host used to run a thread and a `jcode auth status` subprocess per window,
/// which scaled memory and CPU with the number of open panels for identical
/// data. The poller survives hot reload only as long as this UI generation.
pub fn spawn() -> Feed {
    let (tx, rx) = channel();
    if crate::harness::screenshot_mode() {
        let accounts = [
            ("openai", "OpenAI", "available", "OAuth"),
            ("claude", "Claude", "available", "OAuth"),
            ("jcode", "Jcode", "available", "API key"),
            ("gemini", "Gemini", "not_configured", "OAuth"),
            ("openrouter", "OpenRouter", "not_configured", "API key"),
            ("copilot", "Copilot", "expired", "device code"),
        ]
        .into_iter()
        .map(|(id, name, status, auth_kind)| Account {
            id: id.into(),
            display_name: name.into(),
            status: status.into(),
            auth_kind: auth_kind.into(),
            method: "Offline fixture".into(),
            usage_reports: if id == "claude" {
                vec![UsageReport {
                    provider_name: "Anthropic (Claude)".into(),
                    account_label: None,
                    limits: Vec::new(),
                    extra_info: Vec::new(),
                    banked_reset: Some(BankedReset {
                        provider: ResetProvider::Claude,
                        account_label: None,
                        available_count: 1,
                        limit_reached: true,
                        next_available_at: None,
                    }),
                }]
            } else if id == "openai" {
                vec![UsageReport {
                    provider_name: "OpenAI (ChatGPT)".into(),
                    account_label: Some("personal".into()),
                    limits: vec![UsageLimit { name: "5 hour".into(), usage_percent: 25., reset_in: Some("2h".into()) }],
                    banked_reset: None,
                    extra_info: vec![
                        ("Today".into(), "120000 input / 8000 output tokens (90000 cached input), $0.4200 API-equivalent estimate, not a bill; recorded only; since local midnight".into()),
                        ("Lifetime".into(), "2400000 input / 160000 output tokens (1800000 cached input), $8.4000 known + unknown cost (2 unpriced responses) API-equivalent estimate, not a bill; recorded only; partial token counts; since 2026-09-01 10:00 -07:00".into()),
                    ],
                }]
            } else {
                Vec::new()
            },
            limits: if status == "available" { vec![UsageLimit {
                name: "5 hour".into(),
                usage_percent: 25.0,
                reset_in: Some("2h".into()),
            }] } else { Vec::new() },
        })
        .collect();
        LAST_UPDATED_UNIX_MS.store(now_unix_ms(), Ordering::SeqCst);
        REFRESHING.store(false, Ordering::SeqCst);
        let _ = tx.send(accounts);
        return Feed {
            updates: Arc::new(Mutex::new(rx)),
        };
    }
    shared_poller().subscribe(tx);
    Feed {
        updates: Arc::new(Mutex::new(rx)),
    }
}

/// Process-wide account poller with fan-out to every window's feed.
struct Poller {
    subscribers: Mutex<Vec<Sender<Vec<Account>>>>,
    latest: Mutex<Option<Vec<Account>>>,
}

impl Poller {
    fn subscribe(&self, tx: Sender<Vec<Account>>) {
        // A new window gets the current snapshot immediately instead of
        // waiting up to a minute for the next poll.
        if let Some(latest) = self.latest.lock().unwrap().clone() {
            let _ = tx.send(latest);
        }
        self.subscribers.lock().unwrap().push(tx);
    }

    /// Deliver to live subscribers and drop closed windows' senders.
    fn publish(&self, accounts: Vec<Account>) {
        self.subscribers
            .lock()
            .unwrap()
            .retain(|subscriber| subscriber.send(accounts.clone()).is_ok());
        *self.latest.lock().unwrap() = Some(accounts);
    }
}

/// Whether a fetched snapshot must not replace the published one: a manual
/// (forced) refresh whose usage command failed yields only limit-less
/// auth-only rows, which would blank the quota figures on screen. Keeping
/// the previously published snapshot is the truthful fallback; the failure
/// still reaches the user through the manual-refresh outcome/feedback.
fn should_suppress_publish(manual_generation: Option<u64>, usage_error: Option<&str>) -> bool {
    manual_generation.is_some() && usage_error.is_some()
}

fn shared_poller() -> &'static Poller {
    static POLLER: OnceLock<Poller> = OnceLock::new();
    POLLER.get_or_init(|| {
        std::thread::Builder::new()
            .name("jcode-accounts".into())
            .spawn(|| {
                loop {
                    let generation = *AUTH_REFRESH.0.lock().unwrap();
                    let force_refresh = FORCE_REFRESH.swap(false, Ordering::SeqCst);
                    let manual_generation = if force_refresh {
                        manual_refresh_in_flight_generation()
                    } else {
                        None
                    };
                    let fetched = {
                        let _refreshing = RefreshingGuard::new(&REFRESHING);
                        fetch_with_options(force_refresh)
                    };
                    if let Some(manual_generation) = manual_generation {
                        let command_error = fetched.usage_error.clone().or_else(|| {
                            (fetched.accounts.is_none())
                                .then(|| "account fetch failed".to_string())
                        });
                        // Zero-summary evidence: relays merged into the
                        // snapshot plus Magpie-looking providers in config.
                        // Without it, an empty `magpie_refresh` list from a
                        // configured Magpie relay would read as success.
                        let mut evidence = ManualRefreshEvidence {
                            command_error,
                            ..Default::default()
                        };
                        if let Some(accounts) = fetched.accounts.as_ref() {
                            let magpie_reports: Vec<&UsageReport> = accounts
                                .iter()
                                .flat_map(|account| account.usage_reports.iter())
                                .filter(|report| report.is_magpie_relay())
                                .collect();
                            evidence.has_configured_magpie = !magpie_reports.is_empty();
                            evidence.report_error =
                                magpie_reports.iter().find_map(|report| report.usage_error());
                            evidence.has_valid_magpie_window = magpie_reports.iter().any(|report| {
                                report.usage_error().is_none() && !report.limits.is_empty()
                            });
                        }
                        evidence.has_configured_magpie =
                            evidence.has_configured_magpie || config_has_magpie_provider();
                        manual_refresh_lock().complete_with_evidence(
                            manual_generation,
                            now_unix_ms(),
                            &fetched.magpie_refreshes,
                            evidence,
                        );
                    }
                    if let Some(accounts) = fetched.accounts {
                        // A failed forced fetch keeps the previously published
                        // snapshot on screen instead of replacing it with the
                        // limit-less auth-only rows.
                        let suppress_publish = should_suppress_publish(
                            manual_generation,
                            fetched.usage_error.as_deref(),
                        );
                        if !suppress_publish {
                            LAST_UPDATED_UNIX_MS.store(now_unix_ms(), Ordering::SeqCst);
                            shared_poller().publish(accounts);
                        }
                    }
                    let _ = AUTH_REFRESH.1.wait_timeout_while(
                        AUTH_REFRESH.0.lock().unwrap(),
                        Duration::from_secs(60),
                        |current| *current == generation,
                    );
                }
            })
            .expect("spawn accounts thread");
        Poller {
            subscribers: Mutex::new(Vec::new()),
            latest: Mutex::new(None),
        }
    })
}

pub fn fetch() -> Option<Vec<Account>> {
    fetch_with_options(false).accounts
}

/// One poll's result: the merged snapshot (when the auth command succeeded),
/// the deduped per-relay Magpie refresh summaries from a forced usage fetch,
/// and the usage command's failure reason when it did not succeed.
struct FetchOutcome {
    accounts: Option<Vec<Account>>,
    magpie_refreshes: Vec<MagpieRefreshSummary>,
    usage_error: Option<String>,
}

impl FetchOutcome {
    fn failed(usage_error: String) -> Self {
        Self {
            accounts: None,
            magpie_refreshes: Vec::new(),
            usage_error: Some(usage_error),
        }
    }
}

/// Bound on each `jcode` subprocess below. These commands can reach provider
/// quota endpoints, so the bound must tolerate a slow network, but a hung
/// child must not hold the refresh state (or this poller thread) forever.
const ACCOUNT_COMMAND_TIMEOUT: Duration = Duration::from_secs(30);
const COMMAND_POLL_INTERVAL: Duration = Duration::from_millis(25);
/// Grace for the pipe-reader threads to deliver buffered output after the
/// child has exited or been reaped.
const COMMAND_DRAIN_TIMEOUT: Duration = Duration::from_secs(2);

/// Run `command` to completion, killing and reaping it once `timeout`
/// elapses. A timeout is an ordinary `io::Error` of kind `TimedOut`, so
/// callers keep their existing error handling. Stdout/stderr are drained on
/// reader threads so a chatty child cannot deadlock against a full pipe
/// while this thread polls `try_wait`.
fn output_with_timeout(
    command: &mut std::process::Command,
    timeout: Duration,
) -> std::io::Result<std::process::Output> {
    use std::io::Read as _;
    command
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let mut child = command.spawn()?;
    let spawn_reader = |pipe: Option<Box<dyn std::io::Read + Send>>| {
        let (tx, rx) = channel();
        if let Some(mut pipe) = pipe {
            std::thread::spawn(move || {
                let mut buffer = Vec::new();
                let _ = pipe.read_to_end(&mut buffer);
                let _ = tx.send(buffer);
            });
        }
        rx
    };
    let stdout_rx = spawn_reader(
        child
            .stdout
            .take()
            .map(|stdout| Box::new(stdout) as Box<dyn std::io::Read + Send>),
    );
    let stderr_rx = spawn_reader(
        child
            .stderr
            .take()
            .map(|stderr| Box::new(stderr) as Box<dyn std::io::Read + Send>),
    );
    let drain = |rx: Receiver<Vec<u8>>| rx.recv_timeout(COMMAND_DRAIN_TIMEOUT).unwrap_or_default();
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(std::process::Output {
                status,
                stdout: drain(stdout_rx),
                stderr: drain(stderr_rx),
            });
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                format!("command timed out after {timeout:?}; child killed and reaped"),
            ));
        }
        std::thread::sleep(
            deadline
                .saturating_duration_since(Instant::now())
                .min(COMMAND_POLL_INTERVAL),
        );
    }
}

fn fetch_with_options(force_refresh: bool) -> FetchOutcome {
    let mut auth_cmd = std::process::Command::new(crate::platform::companion_executable("jcode"));
    crate::platform::no_console_window(&mut auth_cmd).args(["auth", "status", "--json"]);
    let output = match output_with_timeout(&mut auth_cmd, ACCOUNT_COMMAND_TIMEOUT) {
        Ok(output) => output,
        Err(error) => return FetchOutcome::failed(format!("jcode auth status failed: {error}")),
    };
    if !output.status.success() {
        return FetchOutcome::failed(format!(
            "jcode auth status exited with {}",
            output.status
        ));
    }
    let Some(mut accounts) = parse(&String::from_utf8_lossy(&output.stdout)) else {
        return FetchOutcome::failed("jcode auth status returned unreadable output".into());
    };
    let mut usage_cmd = std::process::Command::new(
        crate::platform::companion_executable("jcode"),
    );
    crate::platform::no_console_window(&mut usage_cmd).args(["usage", "--json"]);
    if force_refresh {
        usage_cmd.env("JCODE_USAGE_FORCE_REFRESH", "1");
    }
    let mut magpie_refreshes = Vec::new();
    let mut usage_error = None;
    match output_with_timeout(&mut usage_cmd, ACCOUNT_COMMAND_TIMEOUT) {
        Ok(output) if output.status.success() => {
            magpie_refreshes =
                merge_usage(&mut accounts, &String::from_utf8_lossy(&output.stdout));
        }
        Ok(output) => {
            usage_error = Some(format!("jcode usage exited with {}", output.status));
        }
        Err(error) => {
            usage_error = Some(format!("jcode usage failed: {error}"));
        }
    }
    merge_local_usage(&mut accounts, &magpie_refreshes, force_refresh);
    FetchOutcome {
        accounts: Some(accounts),
        magpie_refreshes,
        usage_error,
    }
}

/// Parse the complete CLI catalog, with connected providers first.
pub fn parse(json: &str) -> Option<Vec<Account>> {
    let value: serde_json::Value = serde_json::from_str(json).ok()?;
    let providers = value.get("providers")?.as_array()?;
    let mut accounts: Vec<Account> = providers
        .iter()
        .filter_map(|provider| {
            let text = |key: &str| {
                provider
                    .get(key)
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_owned()
            };
            let account = Account {
                id: text("id"),
                display_name: text("display_name"),
                status: text("status"),
                auth_kind: text("auth_kind"),
                method: text("method"),
                usage_reports: Vec::new(),
                limits: Vec::new(),
            };
            (!account.id.is_empty()).then_some(account)
        })
        .collect();
    accounts.sort_by_key(|account| !account.available());
    Some(accounts)
}

#[cfg(any(test, feature = "test-support"))]
pub fn merge_usage_for_tests(accounts: &mut Vec<Account>, json: &str) {
    let _ = merge_usage(accounts, json);
}

fn pretty_magpie_display_name(profile: &str) -> String {
    let trimmed = profile.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("magpie") {
        "Magpie".to_string()
    } else if trimmed.to_ascii_lowercase().contains("magpie") {
        trimmed.to_string()
    } else {
        format!("Magpie · {trimmed}")
    }
}

/// Drop stale same-provider relay siblings when a healthy active (`✦`)
/// report exists for that provider (e.g. the expired esseen Antigravity
/// sign-in next to the live account). Healthy distinct accounts stay.
fn prune_stale_relay_duplicates(account: &mut Account) {
    let active_slugs: Vec<String> = account
        .usage_reports
        .iter()
        .filter(|report| report.is_active() && !report.has_stale_sign_in_notice())
        .filter_map(|report| report.magpie_provider_slug())
        .map(|slug| slug.trim().to_ascii_lowercase())
        .collect();
    if active_slugs.is_empty() {
        return;
    }
    account.usage_reports.retain(|report| {
        if report.is_active() {
            return true;
        }
        let Some(slug) = report.magpie_provider_slug() else {
            return true;
        };
        let slug = slug.trim().to_ascii_lowercase();
        !(active_slugs.contains(&slug) && report.has_stale_sign_in_notice())
    });
}

/// Merge the usage command's provider reports into the canonical auth rows.
/// The usage schema predates stable provider ids, so names are normalized here.
/// Upstream reports emitted by Magpie relays stay isolated under dedicated
/// quota-only relay accounts so they never collide with direct OAuth logins.
fn merge_usage(accounts: &mut Vec<Account>, json: &str) -> Vec<MagpieRefreshSummary> {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(json) else {
        return Vec::new();
    };
    let Some(providers) = value.get("providers").and_then(|value| value.as_array()) else {
        return Vec::new();
    };

    let mut touched_relay_ids: Vec<String> = Vec::new();
    // One summary per relay: the kernel repeats the same object on every
    // entry that relay produced, so later duplicates are dropped here.
    let mut refresh_summaries: Vec<MagpieRefreshSummary> = Vec::new();
    for provider in providers {
        let Some(provider_name) = provider
            .get("provider_name")
            .and_then(|value| value.as_str())
        else {
            continue;
        };
        let magpie_refresh_raw = provider.get("magpie_refresh").cloned();
        let extra_info: Vec<(String, String)> = provider
            .get("extra_info")
            .and_then(|value| value.as_array())
            .into_iter()
            .flatten()
            .filter_map(|entry| {
                let pair = entry.as_array()?;
                Some((
                    pair.first()?.as_str()?.to_owned(),
                    pair.get(1)?.as_str()?.to_owned(),
                ))
            })
            .collect();
        let account_label = extra_info
            .iter()
            .find(|(key, _)| key == "Account label")
            .map(|(_, value)| value.clone());
        let mut extra_info: Vec<_> = extra_info
            .into_iter()
            .filter(|(key, _)| key != "Account label")
            .collect();
        // Keep why quota is missing so the footer can say so honestly.
        if let Some(error) = provider.get("error").and_then(|value| value.as_str()) {
            extra_info.push((USAGE_ERROR_KEY.into(), error.trim().to_owned()));
        }
        let limits: Vec<_> = provider
            .get("limits")
            .and_then(|value| value.as_array())
            .into_iter()
            .flatten()
            .filter_map(|limit| {
                Some(UsageLimit {
                    name: limit.get("name")?.as_str()?.to_owned(),
                    usage_percent: limit.get("usage_percent")?.as_f64()? as f32,
                    reset_in: limit
                        .get("reset_in")
                        .and_then(|value| value.as_str())
                        .map(str::to_owned),
                })
            })
            .collect();
        let report = UsageReport {
            provider_name: provider_name.to_owned(),
            account_label,
            banked_reset: provider.get("banked_reset").and_then(BankedReset::parse),
            limits: limits.clone(),
            extra_info,
        };

        if report.is_magpie_relay() {
            let profile = report
                .magpie_relay_profile()
                .unwrap_or("magpie")
                .trim()
                .to_string();
            let normalized = if profile.is_empty() {
                "magpie".to_string()
            } else {
                profile.to_ascii_lowercase()
            };
            let existing_non_relay_collision = accounts
                .iter()
                .any(|account| account.id == normalized && !account.is_relay_quota_only());
            let relay_id = if existing_non_relay_collision {
                format!("magpie:{normalized}")
            } else {
                normalized
            };
            if let Some(relay_account) = accounts
                .iter_mut()
                .find(|account| account.id == relay_id && account.is_relay_quota_only())
            {
                relay_account.usage_reports.push(report);
            } else {
                accounts.push(Account {
                    id: relay_id.clone(),
                    display_name: pretty_magpie_display_name(&profile),
                    status: "available".into(),
                    auth_kind: MAGPIE_RELAY_AUTH_KIND.into(),
                    method: format!("Magpie relay ({profile})"),
                    limits: Vec::new(),
                    usage_reports: vec![report],
                });
            }
            if !touched_relay_ids.contains(&relay_id) {
                touched_relay_ids.push(relay_id.clone());
            }
            if let Some(raw) = &magpie_refresh_raw {
                if let Some(summary) = MagpieRefreshSummary::parse(relay_id.clone(), raw) {
                    if !refresh_summaries
                        .iter()
                        .any(|seen| seen.relay == summary.relay)
                    {
                        refresh_summaries.push(summary);
                    }
                }
            }
            continue;
        }

        if let Some(raw) = &magpie_refresh_raw {
            let relay_key = provider_name.trim().to_ascii_lowercase();
            if let Some(summary) = MagpieRefreshSummary::parse(relay_key, raw) {
                if !refresh_summaries
                    .iter()
                    .any(|seen| seen.relay == summary.relay)
                {
                    refresh_summaries.push(summary);
                }
            }
        }
        let Some(account) = accounts.iter_mut().find(|account| {
            !account.is_relay_quota_only() && usage_provider_matches(account, provider_name)
        }) else {
            continue;
        };
        account.usage_reports.push(report);
        account.limits.extend(limits);
    }

    if !touched_relay_ids.is_empty() {
        for relay_id in &touched_relay_ids {
            if let Some(account) = accounts
                .iter_mut()
                .find(|account| account.id == *relay_id && account.is_relay_quota_only())
            {
                prune_stale_relay_duplicates(account);
                // Keep top-level limits aligned to the active `✦` upstream
                // report (never blend unrelated Magpie upstreams). If no
                // report is marked `✦`, seed from the first upstream with
                // numeric limits so the pill still has a truthful summary.
                let synced = if let Some(active) = account.active_report() {
                    active.limits.clone()
                } else {
                    account
                        .usage_reports
                        .iter()
                        .find(|report| !report.limits.is_empty())
                        .map(|report| report.limits.clone())
                        .unwrap_or_default()
                };
                account.limits = synced;
            }
        }
        accounts.sort_by_key(|account| !account.available());
    }
    refresh_summaries
}

#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct T3UsageLimits {
    #[serde(default)]
    checked_at: Option<String>,
    #[serde(default)]
    windows: Vec<T3UsageWindow>,
}

#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct T3UsageWindow {
    #[serde(default)]
    id: String,
    #[serde(default)]
    kind: String,
    #[serde(default)]
    label: String,
    #[serde(default)]
    used_percent: Option<f64>,
    #[serde(default)]
    resets_at: Option<String>,
}

fn read_t3_usage_limits(path: &Path) -> Option<T3UsageLimits> {
    let text = std::fs::read_to_string(path).ok()?;
    let value: serde_json::Value = serde_json::from_str(&text).ok()?;
    let usage = value.get("usageLimits")?.clone();
    let parsed: T3UsageLimits = serde_json::from_value(usage).ok()?;
    (!parsed.windows.is_empty()).then_some(parsed)
}

/// Days since 1970-01-01 for a Gregorian civil date (Howard Hinnant's algorithm).
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (month as i64 + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

/// Parse the UTC RFC3339 timestamps used by T3 Code and OpenCode usage caches.
fn parse_utc_timestamp_ms(raw: &str) -> Option<u64> {
    let s = raw.trim();
    let s = s.strip_suffix('Z').or_else(|| s.strip_suffix("+00:00"))?;
    let (date, time) = s.split_once('T')?;
    let mut d = date.split('-');
    let year: i64 = d.next()?.parse().ok()?;
    let month: u32 = d.next()?.parse().ok()?;
    let day: u32 = d.next()?.parse().ok()?;
    if d.next().is_some() || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let mut t = time.split(':');
    let hour: i64 = t.next()?.parse().ok()?;
    let minute: i64 = t.next()?.parse().ok()?;
    let sec_text = t.next()?;
    if t.next().is_some() || hour > 23 || minute > 59 {
        return None;
    }
    let (second_text, frac_text) = match sec_text.split_once('.') {
        Some((sec, frac)) => (sec, Some(frac)),
        None => (sec_text, None),
    };
    let second: i64 = second_text.parse().ok()?;
    if second > 59 {
        return None;
    }
    let millis = if let Some(frac) = frac_text {
        let digits: String = frac.chars().take(3).collect();
        if digits.is_empty() || !digits.chars().all(|c| c.is_ascii_digit()) {
            0
        } else {
            digits.parse::<u64>().ok()? * 10u64.pow(3 - digits.len() as u32)
        }
    } else {
        0
    };
    let secs = days_from_civil(year, month, day) * 86_400 + hour * 3_600 + minute * 60 + second;
    if secs < 0 {
        return None;
    }
    Some(secs as u64 * 1000 + millis)
}

fn relative_reset_label(resets_at: Option<&str>, now_ms: u64) -> Option<String> {
    let target = parse_utc_timestamp_ms(resets_at?)?;
    if target <= now_ms {
        return None;
    }
    let seconds = (target - now_ms) / 1000;
    let days = seconds / 86_400;
    let hours = (seconds % 86_400) / 3_600;
    let minutes = (seconds % 3_600) / 60;
    if days > 0 {
        Some(if hours > 0 {
            format!("{days}d {hours}h")
        } else {
            format!("{days}d")
        })
    } else if hours > 0 {
        Some(if minutes > 0 {
            format!("{hours}h {minutes}m")
        } else {
            format!("{hours}h")
        })
    } else {
        Some(format!("{}m", minutes.max(1)))
    }
}

fn relative_age_label(checked_at_ms: Option<u64>, now_ms: u64) -> Option<String> {
    let then = checked_at_ms?;
    let age_ms = now_ms.saturating_sub(then);
    let minutes = age_ms / 60_000;
    Some(if minutes < 1 {
        "just now".to_string()
    } else if minutes < 60 {
        format!("{minutes}m ago")
    } else {
        format!("{}h ago", minutes / 60)
    })
}

fn local_antigravity_limits(usage: &T3UsageLimits, now_ms: u64) -> Vec<UsageLimit> {
    let mut rows: Vec<(u8, u8, String, UsageLimit)> = Vec::new();
    for window in &usage.windows {
        let Some(percent) = window.used_percent.filter(|value| value.is_finite()) else {
            continue;
        };
        let id = window.id.trim().to_ascii_lowercase();
        let label = window.label.trim().to_ascii_lowercase();
        let kind = window.kind.trim().to_ascii_lowercase();
        let (pool_rank, pool) = if id.starts_with("gemini") || label.contains("gemini") {
            (0u8, Some("Gemini"))
        } else if id.starts_with("3p")
            || label.contains("claude")
            || label.contains("gpt")
        {
            (1u8, Some("Claude & GPT"))
        } else {
            (2u8, None)
        };
        let (kind_rank, window_name) = if kind == "session"
            || id.ends_with("-5h")
            || label.contains("session")
            || label.contains("five hour")
        {
            (0u8, "5h".to_string())
        } else if kind == "weekly" || id.ends_with("-weekly") || label.contains("weekly") {
            (1u8, "Weekly".to_string())
        } else if kind == "monthly" || id.ends_with("-monthly") || label.contains("monthly") {
            (2u8, "Monthly".to_string())
        } else {
            let fallback = window.label.trim();
            let fallback = if fallback.is_empty() {
                window.id.trim().to_string()
            } else {
                fallback.to_string()
            };
            (3u8, fallback)
        };
        if window_name.is_empty() {
            continue;
        }
        let name = match pool {
            Some(pool) => format!("{pool} \u{b7} {window_name}"),
            None => window_name,
        };
        let limit = UsageLimit {
            name: name.clone(),
            usage_percent: percent.clamp(0.0, 100.0) as f32,
            reset_in: relative_reset_label(window.resets_at.as_deref(), now_ms),
        };
        rows.push((pool_rank, kind_rank, name, limit));
    }
    rows.sort_by(|a, b| (a.0, a.1, &a.2).cmp(&(b.0, b.1, &b.2)));
    rows.into_iter().map(|(_, _, _, limit)| limit).collect()
}

fn local_opencode_go_limits(usage: &T3UsageLimits, now_ms: u64) -> Vec<UsageLimit> {
    let mut rows: Vec<(u8, String, UsageLimit)> = Vec::new();
    for window in &usage.windows {
        let Some(percent) = window.used_percent.filter(|value| value.is_finite()) else {
            continue;
        };
        let id = window.id.trim().to_ascii_lowercase();
        let kind = window.kind.trim().to_ascii_lowercase();
        let label = window.label.trim().to_ascii_lowercase();
        let (rank, window_name) = if id == "go_rolling"
            || id.ends_with("-rolling")
            || kind == "session"
            || label.contains("session")
        {
            (0u8, "5h".to_string())
        } else if id == "go_weekly" || id.ends_with("-weekly") || kind == "weekly" || label.contains("weekly") {
            (1u8, "Weekly".to_string())
        } else if id == "go_monthly" || id.ends_with("-monthly") || kind == "monthly" || label.contains("monthly") {
            (2u8, "Monthly".to_string())
        } else {
            let fallback = window.label.trim();
            let fallback = if fallback.is_empty() {
                window.id.trim().to_string()
            } else {
                fallback.to_string()
            };
            (3u8, fallback)
        };
        if window_name.is_empty() {
            continue;
        }
        let name = format!("Go \u{b7} {window_name}");
        let limit = UsageLimit {
            name: name.clone(),
            usage_percent: percent.clamp(0.0, 100.0) as f32,
            reset_in: relative_reset_label(window.resets_at.as_deref(), now_ms),
        };
        rows.push((rank, name, limit));
    }
    rows.sort_by(|a, b| (a.0, &a.1).cmp(&(b.0, &b.1)));
    rows.into_iter().map(|(_, _, limit)| limit).collect()
}

fn t3_cache_dir() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("JCODE_DESKTOP_T3_CACHE_DIR").filter(|dir| !dir.is_empty()) {
        return Some(PathBuf::from(dir));
    }
    let home = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME"))?;
    Some(PathBuf::from(home).join(".t3").join("caches"))
}

fn local_usage_report(
    provider_name: &str,
    limits: Vec<UsageLimit>,
    checked_at: Option<&str>,
    now_ms: u64,
) -> UsageReport {
    let mut extra_info = Vec::new();
    if let Some(age) = relative_age_label(checked_at.and_then(parse_utc_timestamp_ms), now_ms) {
        extra_info.push((USAGE_CACHED_SNAPSHOT_KEY.into(), age));
    }
    UsageReport {
        provider_name: provider_name.to_string(),
        account_label: None,
        limits,
        extra_info,
        banked_reset: None,
    }
}

/// Merge the precise local usage T3 Code already fetched for logged-in
/// Antigravity and OpenCode Go accounts. The Magpie relay's older cached
/// snapshots are replaced so the quota monitor shows one truthful row per
/// provider. Missing or unreadable caches leave the CLI data untouched.
fn merge_local_usage(accounts: &mut Vec<Account>, refresh_summaries: &[MagpieRefreshSummary], force_refresh: bool) {
    let Some(cache_dir) = t3_cache_dir() else {
        return;
    };
    merge_local_usage_from(accounts, &cache_dir, now_unix_ms(), refresh_summaries, force_refresh);
}

/// Parse `jcode usage` relative snapshot labels (`just now`, `12m ago`,
/// `1h 5m ago`, `2d ago`) back into an age in milliseconds.
fn parse_relative_age_ms(label: &str) -> Option<u64> {
    let lower = label.trim().to_ascii_lowercase();
    if lower == "just now" {
        return Some(0);
    }
    let body = lower.strip_suffix(" ago")?;
    let mut total: u64 = 0;
    let mut seen = false;
    let mut chars = body.chars().peekable();
    while chars.peek().is_some() {
        let mut number = String::new();
        while chars.peek().is_some_and(|c| c.is_ascii_digit()) {
            number.push(chars.next().unwrap());
        }
        if number.is_empty() {
            return None;
        }
        let unit = chars.next()?;
        let multiplier = match unit {
            'm' => 60_000u64,
            'h' => 3_600_000,
            'd' => 86_400_000,
            _ => return None,
        };
        total = total.checked_add(number.parse::<u64>().ok()?.checked_mul(multiplier)?)?;
        seen = true;
        while chars.peek() == Some(&' ') {
            chars.next();
        }
    }
    seen.then_some(total)
}

/// Freshest age (ms) among live Magpie relay reports for `slugs`. A report
/// without a cached-snapshot label came straight from the live CLI fetch
/// in this poll, so its age is zero — except on a forced refresh, where a
/// failed refetch can leave kernel cached-fallback reports whose `as_of`
/// is optional; there a missing label means unknown age and must never be
/// misjudged as freshest (age 0) over a newer T3 cache snapshot. Truly
/// refreshed forced data is protected by `relay_refresh_is_authoritative`.
fn relay_upstream_age_ms(accounts: &[Account], slugs: &[&str], force_refresh: bool) -> Option<u64> {
    let mut best: Option<u64> = None;
    for account in accounts.iter().filter(|a| a.is_relay_quota_only()) {
        for report in &account.usage_reports {
            let Some(slug) = report.magpie_provider_slug() else {
                continue;
            };
            if !slugs.contains(&slug.trim().to_ascii_lowercase().as_str())
                || (report.limits.is_empty() && report.balance_summary().is_none())
            {
                continue;
            }
            let age = match report.cached_snapshot() {
                // No label on a forced refresh: age unknown (see above),
                // never treated as 0. On a normal poll the report was just
                // live-fetched by the CLI in this poll, so it is fresh.
                None if force_refresh => continue,
                None => 0,
                // A label exists but does not parse: age is unknown, so
                // never misjudge it fresher than a dated snapshot.
                Some(label) => match parse_relative_age_ms(label) {
                    Some(age) => age,
                    None => continue,
                },
            };
            best = Some(best.map_or(age, |current: u64| current.min(age)));
        }
    }
    best
}

fn t3_checked_age_ms(checked_at: Option<&str>, now_ms: u64) -> u64 {
    checked_at
        .and_then(parse_utc_timestamp_ms)
        .map(|checked| now_ms.saturating_sub(checked))
        .unwrap_or(u64::MAX)
}

fn has_live_direct_account(accounts: &[Account], id: &str) -> bool {
    accounts.iter().any(|account| {
        account.id == id && !account.limits.is_empty() && !account.is_local_quota_only()
    })
}

/// True when a live Magpie upstream snapshot is at least as fresh as the
/// local T3 cache snapshot. Live CLI/Magpie data always wins over a stale
/// `~/.t3/caches/*.json` snapshot; the T3 row is only used when it is the
/// fresher observation (the Magpie entry is an older cached snapshot).
fn relay_upstream_is_fresher(
    accounts: &[Account],
    slugs: &[&str],
    checked_at: Option<&str>,
    now_ms: u64,
    force_refresh: bool,
) -> bool {
    relay_upstream_age_ms(accounts, slugs, force_refresh)
        .is_some_and(|age| age <= t3_checked_age_ms(checked_at, now_ms))
}

/// True when a relay upstream in this very fetch was really pulled from
/// Magpie (an authoritative `magpie_refresh` summary for its relay:
/// `succeeded > 0`, no error, refetch timestamp present). Such a snapshot
/// is authoritative: a T3 local cache whose `checkedAt` happens to be newer
/// must never overwrite or strip it, whatever the timestamps say. A POST
/// that succeeded but whose refetch failed is not authoritative.
fn relay_refresh_is_authoritative(
    accounts: &[Account],
    slugs: &[&str],
    refresh_summaries: &[MagpieRefreshSummary],
) -> bool {
    if !refresh_summaries
        .iter()
        .any(|summary| summary.is_authoritative())
    {
        return false;
    }
    for account in accounts.iter().filter(|a| a.is_relay_quota_only()) {
        for report in &account.usage_reports {
            let Some(slug) = report.magpie_provider_slug() else {
                continue;
            };
            if !slugs.contains(&slug.trim().to_ascii_lowercase().as_str())
                || (report.limits.is_empty() && report.balance_summary().is_none())
            {
                continue;
            }
            let profile = report
                .magpie_relay_profile()
                .map(|value| value.trim().to_ascii_lowercase())
                .unwrap_or_default();
            let relay_keys = [
                account.id.clone(),
                profile.clone(),
                format!("magpie:{profile}"),
            ];
            if refresh_summaries.iter().any(|summary| {
                summary.is_authoritative() && relay_keys.contains(&summary.relay)
            }) {
                return true;
            }
        }
    }
    false
}

fn merge_local_usage_from(
    accounts: &mut Vec<Account>,
    cache_dir: &Path,
    now_ms: u64,
    refresh_summaries: &[MagpieRefreshSummary],
    force_refresh: bool,
) {
    let antigravity = read_t3_usage_limits(&cache_dir.join("antigravity.json"));
    let opencode = read_t3_usage_limits(&cache_dir.join("opencode.json"));
    let antigravity_limits = antigravity
        .as_ref()
        .map(|usage| local_antigravity_limits(usage, now_ms))
        .filter(|limits| !limits.is_empty());
    let opencode_limits = opencode
        .as_ref()
        .map(|usage| local_opencode_go_limits(usage, now_ms))
        .filter(|limits| !limits.is_empty());
    if antigravity_limits.is_none() && opencode_limits.is_none() {
        return;
    }

    let has_live_antigravity = has_live_direct_account(accounts, "antigravity");
    if has_live_antigravity {
        strip_relay_upstreams(accounts, &["agy-cli", "agy", "antigravity"]);
    } else if antigravity_limits.is_some()
        && (relay_refresh_is_authoritative(
            accounts,
            &["agy-cli", "agy", "antigravity"],
            refresh_summaries,
        )
            || relay_upstream_is_fresher(
                accounts,
                &["agy-cli", "agy", "antigravity"],
                antigravity.as_ref().and_then(|usage| usage.checked_at.as_deref()),
                now_ms,
                force_refresh,
            ))
    {
        // Live Magpie/CLI upstream quota is fresher than the T3 snapshot:
        // keep the relay upstream and do not create/overwrite a dedicated
        // local account from the stale T3 cache.
    } else if let Some(limits) = antigravity_limits {
        let report = local_usage_report(
            "Antigravity",
            limits.clone(),
            antigravity.as_ref().and_then(|usage| usage.checked_at.as_deref()),
            now_ms,
        );
        if let Some(account) = accounts.iter_mut().find(|account| account.id == "antigravity") {
            account.status = "available".into();
            account.usage_reports = vec![report];
            account.limits = limits;
        } else {
            accounts.push(Account {
                id: "antigravity".into(),
                display_name: "Google (Antigravity)".into(),
                status: "available".into(),
                auth_kind: LOCAL_QUOTA_AUTH_KIND.into(),
                method: "T3 Code local login".into(),
                limits,
                usage_reports: vec![report],
            });
        }
        strip_relay_upstreams(accounts, &["agy-cli", "agy", "antigravity"]);
    }
    let has_live_opencode = has_live_direct_account(accounts, "opencode-go");
    if has_live_opencode {
        strip_relay_upstreams(accounts, &["opencode-go", "opencode"]);
    } else if opencode_limits.is_some()
        && (relay_refresh_is_authoritative(
            accounts,
            &["opencode-go", "opencode"],
            refresh_summaries,
        )
            || relay_upstream_is_fresher(
                accounts,
                &["opencode-go", "opencode"],
                opencode.as_ref().and_then(|usage| usage.checked_at.as_deref()),
                now_ms,
                force_refresh,
            ))
    {
        // Live Magpie/CLI OpenCode Go quota wins over the T3 snapshot.
    } else if let Some(limits) = opencode_limits {
        let report = local_usage_report(
            "OpenCode Go",
            limits.clone(),
            opencode.as_ref().and_then(|usage| usage.checked_at.as_deref()),
            now_ms,
        );
        if let Some(account) = accounts.iter_mut().find(|account| account.id == "opencode-go") {
            account.display_name = "OpenCode Go".into();
            account.status = "available".into();
            account.auth_kind = LOCAL_QUOTA_AUTH_KIND.into();
            account.method = "T3 Code local login".into();
            account.usage_reports = vec![report];
            account.limits = limits;
        } else {
            accounts.push(Account {
                id: "opencode-go".into(),
                display_name: "OpenCode Go".into(),
                status: "available".into(),
                auth_kind: LOCAL_QUOTA_AUTH_KIND.into(),
                method: "T3 Code local login".into(),
                limits,
                usage_reports: vec![report],
            });
        }
        strip_relay_upstreams(accounts, &["opencode-go", "opencode"]);
    }
    accounts.sort_by_key(|account| !account.available());
}

fn strip_relay_upstreams(accounts: &mut Vec<Account>, slugs: &[&str]) {
    accounts.retain_mut(|account| {
        if !account.is_relay_quota_only() {
            return true;
        }
        account.usage_reports.retain(|report| {
            let Some(slug) = report.magpie_provider_slug() else {
                return true;
            };
            let slug = slug.trim().to_ascii_lowercase();
            !slugs.iter().any(|blocked| slug == *blocked)
        });
        if account.usage_reports.is_empty() {
            return false;
        }
        let synced = if let Some(active) = account.active_report() {
            active.limits.clone()
        } else {
            account
                .usage_reports
                .iter()
                .find(|report| !report.limits.is_empty())
                .map(|report| report.limits.clone())
                .unwrap_or_default()
        };
        account.limits = synced;
        true
    });
}

fn usage_provider_matches(account: &Account, provider_name: &str) -> bool {
    let name = provider_name.to_ascii_lowercase();
    match account.id.as_str() {
        "claude" => name.starts_with("anthropic (claude)") || name.starts_with("anthropic - "),
        "anthropic-api" => name.starts_with("anthropic api"),
        "openai" => name.starts_with("openai (chatgpt)") || name.starts_with("openai - "),
        "openai-api" => name.starts_with("openai api"),
        "jcode" => name.starts_with("jcode subscription"),
        "copilot" => {
            name == "copilot"
                || name == "github copilot"
                || name.starts_with("github copilot ")
                || name.starts_with("copilot ")
        }
        "gemini" => {
            name == "gemini"
                || name.starts_with("google gemini (oauth)")
                || name.starts_with("gemini code assist")
                || name.starts_with("google gemini - ")
        }
        "gemini-api" => {
            name.starts_with("google gemini (api key)") || name.starts_with("gemini api")
        }
        "zai" => {
            name == "zai" || name == "z.ai" || name.starts_with("z.ai ") || name.starts_with("zai ")
        }
        "moonshotai" => {
            name == "moonshotai"
                || name == "moonshot ai"
                || name.starts_with("moonshot ai ")
                || name.starts_with("moonshotai ")
        }
        "kimi" => name == "kimi" || name.starts_with("kimi "),
        "meta-muse" => {
            name == "meta model api"
                || name.starts_with("meta model api ")
                || name.starts_with("muse")
        }
        id => {
            let stripped = name.strip_suffix(" (api key)").unwrap_or(name.as_str());
            let normalized_id = id.replace(['-', '_'], " ");
            let display_name = account.display_name.to_ascii_lowercase();
            [normalized_id.as_str(), display_name.as_str()]
                .into_iter()
                .filter(|key| !key.is_empty())
                .filter(|key| !(id == "openai-compatible" && *key == "openai"))
                .any(|key| {
                    name == key
                        || name.starts_with(&format!("{key} "))
                        || stripped == key
                        || stripped.starts_with(&format!("{key} "))
                })
        }
    }
}

/// The provider's logo, tinted at paint time by the element's text color.
/// Logos are vendored from lobehub's MIT-licensed icon set (see
/// assets/icons/LICENSE); providers without a recognizable mark fall back to
/// a lettermark drawn by the caller.
pub fn logo(provider_id: &str) -> Option<&'static [u8]> {
    macro_rules! icon {
        ($name:literal) => {
            Some(include_bytes!(concat!("../../../assets/icons/", $name, ".svg")) as &'static [u8])
        };
    }
    match provider_id {
        "claude" => icon!("claude"),
        "jcode" => icon!("jcode"),
        "anthropic-api" => icon!("anthropic"),
        "openai" | "openai-api" | "openai-compatible" => icon!("openai"),
        "gemini" | "gemini-api" => icon!("gemini"),
        "google" => icon!("google"),
        "copilot" => icon!("githubcopilot"),
        "openrouter" => icon!("openrouter"),
        "bedrock" => icon!("bedrock"),
        "azure" => icon!("azure"),
        "cursor" => icon!("cursor"),
        "antigravity" => icon!("antigravity"),
        "grok-build" => icon!("grok"),
        "xai" => icon!("xai"),
        "mistral" => icon!("mistral"),
        "deepseek" => icon!("deepseek"),
        "moonshotai" | "kimi" => icon!("moonshot"),
        "zai" => icon!("zhipu"),
        "alibaba-coding-plan" => icon!("qwen"),
        "groq" => icon!("groq"),
        "perplexity" => icon!("perplexity"),
        "huggingface" => icon!("huggingface"),
        "togetherai" => icon!("together"),
        "deepinfra" => icon!("deepinfra"),
        "cerebras" => icon!("cerebras"),
        "minimax" => icon!("minimax"),
        "nvidia-nim" => icon!("nvidia"),
        "fireworks" => icon!("fireworks"),
        "baseten" => icon!("baseten"),
        "lmstudio" => icon!("lmstudio"),
        "ollama" => icon!("ollama"),
        id if id == "magpie" || id.starts_with("magpie:") => icon!("plug"),
        _ => None,
    }
}

/// Provider display name without redundant credential words. The runtime may
/// report a canonical id (`anthropic`, `claude-api`) or a display name that
/// already names the method (`Anthropic API`). The method pill says how you
/// are signed in, so the provider half stays a plain brand name.
pub fn pretty_provider_name(provider: &str) -> String {
    let lower = provider.to_ascii_lowercase();
    let base = lower
        .trim_end_matches(" api key")
        .trim_end_matches(" api")
        .trim_end_matches(" oauth")
        .trim_end_matches("-api-key")
        .trim_end_matches("-api")
        .trim_end_matches("-oauth")
        .trim_end_matches("-key");
    match base {
        "anthropic" | "claude" => "Anthropic".into(),
        "openai" | "chatgpt" => "OpenAI".into(),
        "openrouter" => "OpenRouter".into(),
        "copilot" | "github copilot" | "github-copilot" => "Copilot".into(),
        "gemini" | "google" | "code-assist" => "Gemini".into(),
        "antigravity" => "Antigravity".into(),
        "opencode-go" => "OpenCode Go".into(),
        "opencode" => "OpenCode Zen".into(),
        "cursor" => "Cursor".into(),
        "bedrock" | "aws bedrock" | "aws-bedrock" => "Bedrock".into(),
        "xai" | "grok" => "xAI".into(),
        "jcode" => "Jcode".into(),
        _ => {
            // Keep unknown names readable, but drop the credential suffix.
            let len = base.len().min(provider.len());
            let kept = provider[..len].trim();
            if kept.is_empty() {
                provider.to_string()
            } else {
                kept.to_string()
            }
        }
    }
}

/// The lettermark for providers without a vendored logo.
pub fn lettermark(display_name: &str) -> String {
    display_name
        .chars()
        .next()
        .map(|c| c.to_uppercase().to_string())
        .unwrap_or_else(|| "?".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recent_accounts_are_bounded_unique_and_stable() {
        let mut recent = Vec::new();
        for id in [
            "claude",
            "openai",
            "gemini",
            "openrouter",
            "gemini",
            "gemini",
        ] {
            record_use(&mut recent, id.into());
        }
        assert_eq!(recent, ["gemini", "openrouter", "openai"]);
    }

    #[test]
    fn credential_identity_distinguishes_oauth_from_api_keys() {
        assert_eq!(credential_id("anthropic", Some("oauth")), "claude");
        assert_eq!(credential_id("anthropic", Some("api key")), "anthropic-api");
        assert_eq!(credential_id("openai", Some("api key")), "openai-api");
        assert_eq!(credential_id("openai", Some("oauth")), "openai");
        assert_eq!(credential_id("openrouter", None), "openrouter");
        // The daemon reports display names, not canonical ids.
        assert_eq!(credential_id("Claude", Some("oauth")), "claude");
        assert_eq!(credential_id("Anthropic", Some("oauth")), "claude");
        assert_eq!(credential_id("Claude", Some("api key")), "anthropic-api");
        assert_eq!(credential_id("OpenAI", Some("oauth")), "openai");
        assert_eq!(credential_id("OpenRouter", None), "openrouter");
    }

    #[test]
    fn active_then_recent_then_available_and_expired() {
        let rows: Vec<_> = ["other", "expired", "recent", "active", "other2"]
            .into_iter()
            .map(|id| Account {
                id: id.into(),
                display_name: id.into(),
                status: if id == "expired" {
                    "expired"
                } else {
                    "available"
                }
                .into(),
                auth_kind: String::new(),
                method: String::new(),
                usage_reports: Vec::new(),
                limits: Vec::new(),
            })
            .collect();
        let recent = vec!["recent".into(), "active".into()];
        let ids: Vec<_> = ordered(&rows, Some("active"), &recent)
            .into_iter()
            .map(|a| a.id.as_str())
            .collect();
        assert_eq!(ids, ["active", "recent", "other", "other2", "expired"]);
        let ids: Vec<_> = ordered(&rows, Some("unknown"), &[])
            .into_iter()
            .map(|a| a.id.as_str())
            .collect();
        assert_eq!(ids, ["other", "recent", "active", "other2", "expired"]);
    }

    const SAMPLE: &str = r#"{
        "any_available": true,
        "providers": [
            {"id": "claude", "display_name": "Anthropic/Claude", "status": "expired",
             "method": "OAuth (expired)", "auth_kind": "OAuth", "recommended": true},
            {"id": "anthropic-api", "display_name": "Anthropic API", "status": "available",
             "method": "API key (`ANTHROPIC_API_KEY`)", "auth_kind": "API key"},
            {"id": "openrouter", "display_name": "OpenRouter", "status": "not_configured",
             "method": "not configured", "auth_kind": "API key"},
            {"id": "openai", "display_name": "OpenAI", "status": "available",
             "method": "OAuth", "auth_kind": "OAuth"}
        ]
    }"#;

    #[test]
    fn parse_keeps_all_providers_and_puts_available_first() {
        let accounts = parse(SAMPLE).expect("sample parses");
        assert_eq!(
            accounts
                .iter()
                .map(|account| account.id.as_str())
                .collect::<Vec<_>>(),
            vec!["anthropic-api", "openai", "claude", "openrouter"],
            "unconfigured and expired providers remain visible after connected ones"
        );
        assert!(accounts[0].available());
        assert_eq!(accounts[2].status, "expired");
        assert_eq!(accounts[2].auth_kind, "OAuth");
    }

    #[test]
    fn parse_rejects_garbage() {
        assert!(parse("not json").is_none());
        assert!(parse("{}").is_none());
    }

    #[test]
    fn signed_out_active_and_recent_accounts_do_not_split_connection_groups() {
        let accounts = parse(SAMPLE).unwrap();
        let rows = ordered(&accounts, Some("openrouter"), &["claude".into()]);
        assert_eq!(
            rows.iter().map(|a| a.id.as_str()).collect::<Vec<_>>(),
            ["anthropic-api", "openai", "openrouter", "claude"]
        );
    }

    #[test]
    fn labels_distinguish_login_key_expiry_and_unknown_status() {
        let mut account = parse(SAMPLE).unwrap().remove(0);
        for (status, kind, label) in [
            ("available", "OAuth", "Signed in"),
            ("available", "device code", "Signed in"),
            ("available", "API key", "Connected"),
            ("available", "local endpoint", "Connected"),
            ("expired", "OAuth", "Expired · sign in again"),
            ("not_configured", "OAuth", "Not signed in"),
            ("not_configured", "device code", "Not signed in"),
            ("not_configured", "API key", "Not configured"),
            ("not_configured", "local endpoint", "Not configured"),
            ("new-status", "OAuth", "Status unknown"),
        ] {
            account.status = status.into();
            account.auth_kind = kind.into();
            assert_eq!(account.status_label(), label);
        }
    }

    #[test]
    fn completely_unconfigured_catalog_is_not_an_empty_account_list() {
        let accounts = parse(
            r#"{"providers":[
            {"id":"openai","status":"not_configured","auth_kind":"OAuth"},
            {"id":"ollama","status":"not_configured","auth_kind":"local endpoint"},
            {"id":"future-provider","status":"unknown"}, {}
        ]}"#,
        )
        .unwrap();
        assert_eq!(accounts.len(), 3);
        assert!(accounts.iter().all(|a| !a.available()));
        assert!(!accounts[0].shows_oauth_history());
    }

    #[test]
    fn oauth_history_preserves_each_label_and_report_without_summing() {
        let mut accounts = parse(SAMPLE).unwrap();
        accounts.extend(parse(r#"{"providers":[{"id":"openai-api","display_name":"OpenAI API","status":"available","auth_kind":"API key"}]}"#).unwrap());
        merge_usage(
            &mut accounts,
            r#"{"providers":[
            {"provider_name":"OpenAI - personal (p***l@example.com) ✦","limits":[],"extra_info":[
                ["Account label","personal"],["Today","10 input · ~$0.01"],["Lifetime","100 input · ~$0.10"]
            ]},
            {"provider_name":"OpenAI - work (w***k@example.com)","extra_info":[
                ["Account label","work"],["Today","20 input · ~$0.02"],["Lifetime","200 input · ~$0.20"],
                ["Coverage","Recorded history only"], ["invalid"], null, [123,"bad"]
            ]},
            {"provider_name":"OpenAI API","extra_info":[["Today","999 API-key tokens"]]}
        ]}"#,
        );
        let openai = accounts
            .iter()
            .find(|account| account.id == "openai")
            .unwrap();
        assert!(openai.shows_oauth_history());
        assert_eq!(openai.usage_reports.len(), 2);
        let personal = &openai.usage_reports[0];
        let work = &openai.usage_reports[1];
        assert_eq!(personal.account_label.as_deref(), Some("personal"));
        assert_eq!(
            personal.title(),
            "OpenAI - personal (p***l@example.com) ✦ · personal"
        );
        assert_eq!(
            personal.extra_info[0],
            ("Today".into(), "10 input · ~$0.01".into())
        );
        assert_eq!(work.account_label.as_deref(), Some("work"));
        assert_eq!(work.extra_info.len(), 3);
        assert_eq!(
            work.extra_info[1],
            ("Lifetime".into(), "200 input · ~$0.20".into())
        );
        assert!(
            accounts
                .iter()
                .filter(|account| !matches!(account.id.as_str(), "openai" | "openai-api"))
                .all(|account| account.usage_reports.is_empty())
        );
        let api = accounts
            .iter()
            .find(|account| account.id == "openai-api")
            .unwrap();
        assert!(!api.shows_oauth_history());
        assert_eq!(api.usage_reports.len(), 1);
        assert_eq!(api.usage_reports[0].extra_info[0].1, "999 API-key tokens");
    }

    #[test]
    fn oauth_history_retains_no_data_and_accepts_older_reports() {
        let mut accounts = parse(SAMPLE).unwrap();
        merge_usage(
            &mut accounts,
            r#"{"providers":[
            {"provider_name":"OpenAI (ChatGPT) empty","extra_info":[
                ["Today","No recorded usage"],["Lifetime","No recorded usage"]
            ]},
            {"provider_name":"OpenAI (ChatGPT) older","limits":[]}
        ]}"#,
        );
        let openai = accounts
            .iter()
            .find(|account| account.id == "openai")
            .unwrap();
        assert_eq!(openai.usage_reports[0].extra_info[0].1, "No recorded usage");
        assert_eq!(openai.usage_reports[0].title(), "OpenAI (ChatGPT) empty");
        assert!(openai.usage_reports[1].extra_info.is_empty());
        assert!(USAGE_ESTIMATE_NOTE.contains("not your ChatGPT bill"));
        assert!(USAGE_ESTIMATE_NOTE.contains("local midnight"));
    }

    #[test]
    fn claude_banked_reset_below_wall_is_informational_only() {
        let mut reset = BankedReset {
            provider: ResetProvider::Claude,
            account_label: Some("work".into()),
            available_count: 1,
            limit_reached: false,
            next_available_at: None,
        };
        assert!(!reset.offerable());
        reset.limit_reached = true;
        assert!(reset.offerable());
        reset.available_count = 0;
        assert!(!reset.offerable());
    }

    #[test]
    fn banked_resets_merge_per_login_and_only_redeemable_ones_are_offered() {
        let mut accounts = parse(SAMPLE).unwrap();
        merge_usage(
            &mut accounts,
            r#"{"providers":[
                {"provider_name":"OpenAI - work","limits":[],"extra_info":[["Account label","work"]],
                 "banked_reset":{"provider":"openai","account_label":"work","available_count":2,"limit_reached":true}},
                {"provider_name":"OpenAI - personal","limits":[],
                 "banked_reset":{"provider":"openai","account_label":"personal","available_count":1,"limit_reached":false}},
                {"provider_name":"OpenAI - broken","limits":[],"banked_reset":{"provider":"mystery","available_count":1}},
                {"provider_name":"Anthropic (Claude)","limits":[],
                 "banked_reset":{"provider":"claude","account_label":null,"available_count":0,"limit_reached":true,
                                 "next_available_at":"2099-01-08T00:00:00Z"}}
            ]}"#,
        );
        let openai = accounts
            .iter()
            .find(|account| account.id == "openai")
            .unwrap();
        let offered: Vec<_> = openai.offerable_resets().collect();
        assert_eq!(
            offered.len(),
            1,
            "unbound limits and unknown providers are not offered"
        );
        assert_eq!(offered[0].account_label.as_deref(), Some("work"));
        assert_eq!(offered[0].provider, ResetProvider::OpenAi);
        assert!(openai.usage_reports[2].banked_reset.is_none());
        let claude = accounts
            .iter()
            .find(|account| account.id == "claude")
            .unwrap();
        let spent = claude.usage_reports[0].banked_reset.as_ref().unwrap();
        assert!(!spent.offerable());
        assert_eq!(
            spent.next_available_at.as_deref(),
            Some("2099-01-08T00:00:00Z")
        );
    }

    #[test]
    fn usage_limits_merge_by_provider_and_preserve_every_limit() {
        let mut accounts = parse(SAMPLE).unwrap();
        merge_usage(
            &mut accounts,
            r#"{"providers":[{"provider_name":"OpenAI (ChatGPT) (a***@example.com)","limits":[
                {"name":"5 hour","usage_percent":24.5,"reset_in":"2h"},
                {"name":"Weekly","usage_percent":81.0,"reset_in":"4d"}
            ]}]}"#,
        );
        let openai = accounts
            .iter()
            .find(|account| account.id == "openai")
            .unwrap();
        assert_eq!(openai.limits.len(), 2);
        assert_eq!(openai.limits[0].name, "5 hour");
        assert_eq!(openai.limits[1].usage_percent, 81.0);
        assert_eq!(openai.limits[1].reset_in.as_deref(), Some("4d"));
        assert_eq!(openai.active_limits(), Some(openai.limits.as_slice()));
    }

    #[test]
    fn status_limits_select_active_login_and_refuse_ambiguous_reports() {
        let mut accounts =
            parse(r#"{"providers":[{"id":"claude","status":"available"}]}"#).unwrap();
        merge_usage(
            &mut accounts,
            r#"{"providers":[
            {"provider_name":"Anthropic - personal ✦","limits":[{"name":"5 hour","usage_percent":24.0}]},
            {"provider_name":"Anthropic - work","limits":[{"name":"5 hour","usage_percent":91.0}]}
        ]}"#,
        );
        assert_eq!(accounts[0].active_limits().unwrap()[0].usage_percent, 24.);
        accounts[0].usage_reports[0].provider_name = "Anthropic - personal".into();
        assert!(accounts[0].active_limits().is_none());
        accounts[0].usage_reports[1].provider_name.push_str(" ✦");
        assert_eq!(accounts[0].active_limits().unwrap()[0].usage_percent, 91.);
    }

    #[test]
    fn jcode_subscription_usage_attaches_daily_limits_and_upgrade_hint() {
        let mut accounts = parse(
            r#"{"any_available": true, "providers": [
                {"id": "jcode", "display_name": "Jcode", "status": "available",
                 "method": "API key", "auth_kind": "API key"}
            ]}"#,
        )
        .unwrap();
        merge_usage(
            &mut accounts,
            r#"{"providers":[{"provider_name":"Jcode subscription","limits":[
                {"name":"Memory recall (daily)","usage_percent":100.0,"reset_in":"20h 21m"},
                {"name":"Browser automation (daily)","usage_percent":0.05,"reset_in":"20h 21m"}
              ],"extra_info":[["Plan","Plus"],["Upgrade","Pro raises daily limits: https://jcode.sh/pricing"]]}]}"#,
        );
        let jcode = &accounts[0];
        assert_eq!(jcode.limits.len(), 2);
        assert_eq!(jcode.limits[0].usage_percent, 100.0);
        let report = &jcode.usage_reports[0];
        assert!(
            report
                .extra_info
                .iter()
                .any(|(key, value)| key == "Upgrade" && value.contains("https://jcode.sh/pricing"))
        );
    }

    #[test]
    fn upgrade_offer_only_for_jcode_with_jcode_sh_links() {
        let mut accounts = parse(
            r#"{"providers":[{"id":"jcode","display_name":"Jcode","status":"available","auth_kind":"API key"},
                             {"id":"openrouter","display_name":"OpenRouter","status":"available","auth_kind":"API key"}]}"#,
        )
        .unwrap();
        let jcode = accounts.iter().position(|a| a.id == "jcode").unwrap();
        let other = accounts.iter().position(|a| a.id == "openrouter").unwrap();
        for index in [jcode, other] {
            accounts[index].usage_reports.push(UsageReport {
                provider_name: "Jcode subscription".into(),
                account_label: None,
                banked_reset: None,
                limits: Vec::new(),
                extra_info: vec![(
                    "Upgrade".into(),
                    "Pro raises daily limits: https://jcode.sh/pricing".into(),
                )],
            });
        }
        assert_eq!(
            accounts[jcode].upgrade_offer(),
            Some((
                "Pro raises daily limits".into(),
                "https://jcode.sh/pricing".into()
            ))
        );
        assert_eq!(accounts[other].upgrade_offer(), None);
        accounts[jcode].usage_reports[0].extra_info[0].1 = "Pro: https://evil.example/pay".into();
        assert_eq!(accounts[jcode].upgrade_offer(), None);
        accounts[jcode].usage_reports[0].extra_info[0].1 = "no link here".into();
        assert_eq!(accounts[jcode].upgrade_offer(), None);
    }

    #[test]
    fn usage_merge_handles_duplicate_reports_empty_limits_and_bad_entries() {
        let mut accounts = parse(SAMPLE).unwrap();
        merge_usage(
            &mut accounts,
            r#"{"providers":[
                {"provider_name":"OpenAI (ChatGPT) first","limits":[
                    {"name":"5 hour","usage_percent":120.0,"reset_in":null},
                    {"name":"missing percent"}
                ]},
                {"provider_name":"OpenAI (ChatGPT) second","limits":[]},
                {"provider_name":"OpenAI (ChatGPT) third","limits":[
                    {"name":"Weekly","usage_percent":10.0,"reset_in":"6d"}
                ]},
                {"provider_name":"Unknown provider","limits":[
                    {"name":"Ignored","usage_percent":50.0}
                ]}
            ]}"#,
        );
        let openai = accounts
            .iter()
            .find(|account| account.id == "openai")
            .unwrap();
        assert_eq!(
            openai
                .limits
                .iter()
                .map(|limit| limit.name.as_str())
                .collect::<Vec<_>>(),
            ["5 hour", "Weekly"],
            "valid limits from duplicate credential reports accumulate"
        );
        assert_eq!(openai.limits[0].usage_percent, 120.0);
        assert_eq!(openai.limits[0].reset_in, None);
        assert!(
            accounts
                .iter()
                .filter(|account| account.id != "openai")
                .all(|account| account.limits.is_empty()),
            "unknown providers must not leak into another account"
        );
    }

    /// The refresh path: a poll between snapshots sees the latest one, stale
    /// intermediate snapshots are skipped, and an idle feed yields nothing, so
    /// the UI only repaints when the login state actually changed.
    #[test]
    fn the_feed_drains_to_the_newest_snapshot() {
        let (tx, rx) = channel();
        let feed = Feed {
            updates: Arc::new(Mutex::new(rx)),
        };
        assert_eq!(feed.latest(), None, "an idle feed reports no change");

        let snapshot = |id: &str| {
            vec![Account {
                id: id.into(),
                display_name: id.into(),
                status: "available".into(),
                auth_kind: "OAuth".into(),
                method: "OAuth".into(),
                usage_reports: Vec::new(),
                limits: Vec::new(),
            }]
        };
        tx.send(snapshot("stale")).unwrap();
        tx.send(snapshot("fresh")).unwrap();

        let latest = feed.latest().expect("two snapshots are pending");
        assert_eq!(latest[0].id, "fresh", "the poll skips stale snapshots");
        assert_eq!(feed.latest(), None, "and the queue is now drained");
    }

    /// Acceptance path: the real CLI's real report must parse and yield the
    /// credentials the runtime actually has. Ignored by default because it
    /// needs `jcode` on PATH and the user's credentials; run explicitly with
    /// `cargo test -- --ignored live_cli`.
    #[test]
    #[ignore = "requires the jcode CLI and user credentials"]
    fn live_cli_report_parses_and_lists_all_accounts() {
        let accounts = fetch().expect("jcode auth status --json should run and parse");
        assert!(
            !accounts.is_empty(),
            "the runtime provider catalog must not be empty even without credentials"
        );
        for account in &accounts {
            assert!(matches!(
                account.status.as_str(),
                "available" | "expired" | "not_configured"
            ));
            assert!(!account.display_name.is_empty());
            assert!(!account.auth_kind.is_empty());
        }
        let mut seen_expired = false;
        for account in &accounts {
            if account.available() {
                assert!(!seen_expired, "available accounts must sort before expired");
            } else {
                seen_expired = true;
            }
        }
    }

    fn acct(id: &str, display_name: &str) -> Account {
        Account {
            id: id.into(),
            display_name: display_name.into(),
            status: "available".into(),
            auth_kind: "OAuth".into(),
            method: String::new(),
            limits: Vec::new(),
            usage_reports: Vec::new(),
        }
    }

    fn limit(name: &str, usage_percent: f32) -> UsageLimit {
        UsageLimit {
            name: name.into(),
            usage_percent,
            reset_in: None,
        }
    }

    fn report(
        provider_name: &str,
        limits: Vec<UsageLimit>,
        extra_info: Vec<(&str, &str)>,
    ) -> UsageReport {
        UsageReport {
            provider_name: provider_name.into(),
            account_label: None,
            limits,
            extra_info: extra_info
                .into_iter()
                .map(|(k, v)| (k.into(), v.into()))
                .collect(),
            banked_reset: None,
        }
    }

    #[test]
    fn provider_matchers_cover_new_providers_without_cross_matching() {
        let cases: &[(&str, &str, &str, bool)] = &[
            ("copilot", "GitHub Copilot", "GitHub Copilot", true),
            ("copilot", "GitHub Copilot", "Copilot", true),
            ("copilot", "GitHub Copilot", "GitHub Copilot Pro", true),
            ("copilot", "GitHub Copilot", "Copilot individual", true),
            ("copilot", "GitHub Copilot", "OpenAI (ChatGPT)", false),
            ("gemini", "Google Gemini", "Gemini", true),
            ("gemini", "Google Gemini", "Google Gemini (OAuth) a@b", true),
            ("gemini", "Google Gemini", "Gemini Code Assist", true),
            ("gemini", "Google Gemini", "Google Gemini - personal", true),
            ("gemini", "Google Gemini", "Google Gemini (API key)", false),
            ("gemini", "Google Gemini", "Gemini API", false),
            (
                "gemini-api",
                "Google Gemini (API key)",
                "Google Gemini (API key)",
                true,
            ),
            ("gemini-api", "Google Gemini (API key)", "Gemini API", true),
            (
                "gemini-api",
                "Google Gemini (API key)",
                "Google Gemini (OAuth) a@b",
                false,
            ),
            ("zai", "Z.AI", "Z.AI", true),
            ("zai", "Z.AI", "Z.AI Coding Plan", true),
            ("zai", "Z.AI", "Zai", true),
            ("zai", "Z.AI", "Zai unlimited", true),
            ("zai", "Z.AI", "Moonshot AI", false),
            ("moonshotai", "Moonshot AI", "Moonshot AI", true),
            ("moonshotai", "Moonshot AI", "MoonshotAI", true),
            ("moonshotai", "Moonshot AI", "Moonshot AI (Kimi Code)", true),
            ("moonshotai", "Moonshot AI", "MoonshotAI premium", true),
            ("moonshotai", "Moonshot AI", "Kimi Code", false),
            ("kimi", "Kimi Code", "Kimi", true),
            ("kimi", "Kimi Code", "Kimi Code", true),
            ("kimi", "Kimi Code", "Moonshot AI", false),
            ("deepseek", "DeepSeek", "DeepSeek", true),
            ("deepseek", "DeepSeek", "DeepSeek V3", true),
            ("deepseek", "DeepSeek", "DeepSeek (API key)", true),
            ("deepseek", "DeepSeek", "OpenAI API", false),
            ("antigravity", "Antigravity", "Antigravity", true),
            ("antigravity", "Antigravity", "Antigravity Pro", true),
            ("antigravity", "Antigravity", "Gemini Code Assist", false),
            ("openai", "OpenAI", "OpenAI (ChatGPT) a@b", true),
            ("openai", "OpenAI", "OpenAI - personal", true),
            ("openai", "OpenAI", "OpenAI API", false),
            ("openai-api", "OpenAI API", "OpenAI API", true),
            ("openai-api", "OpenAI API", "OpenAI (ChatGPT) a@b", false),
            ("openai-api", "OpenAI API", "OpenAI - personal", false),
            ("claude", "Anthropic/Claude", "Anthropic (Claude)", true),
            ("claude", "Anthropic/Claude", "Anthropic - personal", true),
            ("claude", "Anthropic/Claude", "Anthropic API", false),
            ("anthropic-api", "Anthropic API", "Anthropic API", true),
            (
                "anthropic-api",
                "Anthropic API",
                "Anthropic (Claude)",
                false,
            ),
            ("jcode", "Jcode", "Jcode subscription", true),
            ("jcode", "Jcode", "Jcode router", false),
            ("meta-muse", "Meta Model API", "Meta Model API", true),
            (
                "meta-muse",
                "Meta Model API",
                "Meta Model API premium",
                true,
            ),
            ("meta-muse", "Meta Model API", "Muse Spark", true),
            ("meta-muse", "Meta Model API", "OpenAI API", false),
            ("openai-compatible", "OpenAI", "OpenAI", false),
            (
                "openai-compatible",
                "OpenAI",
                "OpenAI compatible local",
                true,
            ),
        ];
        for (id, display_name, provider_name, expected) in cases {
            let account = acct(id, display_name);
            assert_eq!(
                usage_provider_matches(&account, provider_name),
                *expected,
                "{id} vs {provider_name}"
            );
        }
    }

    #[test]
    fn usage_merge_attaches_new_providers_to_canonical_rows() {
        let mut accounts = parse(r#"{"providers":[
            {"id":"copilot","display_name":"GitHub Copilot","status":"available","auth_kind":"device code"},
            {"id":"gemini","display_name":"Google Gemini","status":"available","auth_kind":"OAuth"},
            {"id":"gemini-api","display_name":"Google Gemini (API key)","status":"available","auth_kind":"API key"},
            {"id":"zai","display_name":"Z.AI","status":"available","auth_kind":"API key"},
            {"id":"moonshotai","display_name":"Moonshot AI","status":"available","auth_kind":"API key"},
            {"id":"kimi","display_name":"Kimi Code","status":"available","auth_kind":"API key"},
            {"id":"deepseek","display_name":"DeepSeek","status":"available","auth_kind":"API key"},
            {"id":"antigravity","display_name":"Antigravity","status":"available","auth_kind":"API key"},
            {"id":"openai","display_name":"OpenAI","status":"available","auth_kind":"OAuth"},
            {"id":"openai-api","display_name":"OpenAI API","status":"available","auth_kind":"API key"}
        ]}"#).unwrap();
        merge_usage(
            &mut accounts,
            r#"{"providers":[
            {"provider_name":"GitHub Copilot","limits":[]},
            {"provider_name":"Google Gemini (OAuth) a@b","limits":[]},
            {"provider_name":"Google Gemini (API key)","limits":[]},
            {"provider_name":"Z.AI Coding Plan","limits":[]},
            {"provider_name":"Moonshot AI","limits":[]},
            {"provider_name":"Kimi Code","limits":[]},
            {"provider_name":"DeepSeek","limits":[]},
            {"provider_name":"Antigravity","limits":[]},
            {"provider_name":"OpenAI (ChatGPT) a@b","limits":[]},
            {"provider_name":"OpenAI API","limits":[]}
        ]}"#,
        );
        for account in &accounts {
            assert_eq!(
                account.usage_reports.len(),
                1,
                "{} should get exactly one report",
                account.id
            );
        }
    }

    #[test]
    fn usage_report_helpers_plan_balance_and_error() {
        let sample = report(
            "P",
            vec![],
            vec![("Plan", "  Plus  "), ("Balance", "  "), ("Credits", "$5")],
        );
        assert_eq!(sample.plan_label(), Some("Plus"));
        assert_eq!(sample.balance_summary(), Some(("Credits", "$5")));
        assert!(!sample.has_error());

        assert_eq!(report("P", vec![], vec![("Plan", "  ")]).plan_label(), None);
        assert_eq!(report("P", vec![], vec![]).plan_label(), None);
        for key in [
            "Balance",
            "Remaining",
            "Inference spending limit remaining",
            "Credits",
            "Credit balance",
        ] {
            let report = report("P", vec![], vec![(key, "value")]);
            assert_eq!(report.balance_summary(), Some((key, "value")), "{key}");
        }
        assert_eq!(
            report("P", vec![], vec![("Other", "x")]).balance_summary(),
            None
        );
        let failing = report("P", vec![], vec![(USAGE_ERROR_KEY, "boom")]);
        assert!(failing.has_error());
        assert_eq!(failing.usage_error().as_deref(), Some("boom"));
    }

    #[test]
    fn account_helpers_max_primary_and_fallback_rules() {
        let mut account = acct("claude", "Claude");
        account.limits = vec![
            limit("low", 10.),
            limit("high", 120.),
            limit("neg", -5.),
            limit("nan", f32::NAN),
            limit("inf", f32::INFINITY),
        ];
        assert_eq!(account.max_usage_percent(), Some(100.));
        assert_eq!(
            account.primary_limit().map(|l| l.name.as_str()),
            Some("high")
        );
        account.limits = vec![limit("a", 50.), limit("b", 50.)];
        assert_eq!(account.primary_limit().map(|l| l.name.as_str()), Some("a"));
        assert_eq!(account.max_usage_percent(), Some(50.));
        let empty = acct("claude", "Claude");
        assert_eq!(empty.max_usage_percent(), None);
        assert!(empty.primary_limit().is_none());
        let mut nan_only = acct("claude", "Claude");
        nan_only.limits = vec![limit("nan", f32::NAN)];
        assert_eq!(nan_only.max_usage_percent(), None);
        assert!(nan_only.primary_limit().is_none());
        let mut active = acct("claude", "Claude");
        active.limits = vec![limit("self", 90.)];
        active.usage_reports = vec![report(
            "Anthropic (Claude)",
            vec![limit("r1", 30.), limit("r2", 40.)],
            vec![],
        )];
        assert_eq!(active.max_usage_percent(), Some(40.));
        assert_eq!(active.primary_limit().map(|l| l.name.as_str()), Some("r2"));
        active.usage_reports[0].limits.clear();
        assert_eq!(active.max_usage_percent(), Some(90.));
        assert_eq!(
            active.primary_limit().map(|l| l.name.as_str()),
            Some("self")
        );
    }

    #[test]
    fn account_usage_error_prefers_active_then_any_report() {
        let mut account = acct("openai", "OpenAI");
        account.usage_reports = vec![
            report(
                "OpenAI - first",
                vec![],
                vec![(USAGE_ERROR_KEY, "first-boom")],
            ),
            report(
                "OpenAI - active \u{2726}",
                vec![],
                vec![(USAGE_ERROR_KEY, "active-boom")],
            ),
        ];
        assert_eq!(account.usage_error().as_deref(), Some("active-boom"));
        account.usage_reports[1].provider_name = "OpenAI - active".into();
        assert_eq!(account.usage_error().as_deref(), Some("first-boom"));
        account.usage_reports.clear();
        assert_eq!(account.usage_error(), None);
    }

    #[test]
    fn refresh_state_tracks_request_and_timestamp() {
        let was_refreshing = REFRESHING.load(Ordering::SeqCst);
        let was_updated = LAST_UPDATED_UNIX_MS.load(Ordering::SeqCst);
        REFRESHING.store(false, Ordering::SeqCst);
        LAST_UPDATED_UNIX_MS.store(0, Ordering::SeqCst);
        assert!(!is_refreshing());
        assert_eq!(last_updated_unix_ms(), None);
        LAST_UPDATED_UNIX_MS.store(1_700_000_000_123, Ordering::SeqCst);
        assert_eq!(last_updated_unix_ms(), Some(1_700_000_000_123));
        assert!(now_unix_ms() > 0);
        request_refresh();
        assert!(is_refreshing());
        REFRESHING.store(was_refreshing, Ordering::SeqCst);
        LAST_UPDATED_UNIX_MS.store(was_updated, Ordering::SeqCst);
    }

    /// 又当子进程替身又当普通（空转）测试：父测试以当前 exe 拉起本测试，
    /// 靠环境变量区分挂住模式与快速模式，避免依赖平台外部命令。
    #[test]
    fn command_timeout_helper_child() {
        match std::env::var("JCODE_ACCOUNT_CMD_TEST_MODE").as_deref() {
            Ok("hang") => std::thread::sleep(Duration::from_secs(10)),
            Ok("quick") => println!("account-command-ok"),
            _ => {}
        }
    }

    fn test_child_command(mode: &str) -> std::process::Command {
        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        command
            .env("JCODE_ACCOUNT_CMD_TEST_MODE", mode)
            .args([
                "--exact",
                "accounts::tests::command_timeout_helper_child",
                "--nocapture",
                "--test-threads=1",
            ]);
        command
    }

    #[test]
    fn command_output_times_out_kills_and_reaps_hung_child() {
        let started = std::time::Instant::now();
        let error =
            output_with_timeout(&mut test_child_command("hang"), Duration::from_millis(150))
                .expect_err("挂住的子进程必须在超时后返回错误，而不是无限等待");
        assert_eq!(error.kind(), std::io::ErrorKind::TimedOut, "{error}");
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "超时路径应杀掉并回收子进程，实际耗时 {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn command_output_returns_fast_child_output() {
        let output = output_with_timeout(&mut test_child_command("quick"), Duration::from_secs(10))
            .unwrap();
        assert!(output.status.success());
        assert!(
            String::from_utf8_lossy(&output.stdout).contains("account-command-ok"),
            "stdout 应透传子进程输出"
        );
    }

    #[test]
    fn refreshing_guard_resets_flag_on_drop_and_on_panic_unwind() {
        let flag = AtomicBool::new(false);
        {
            let _guard = RefreshingGuard::new(&flag);
            assert!(flag.load(Ordering::SeqCst));
        }
        assert!(!flag.load(Ordering::SeqCst), "正常返回后标志必须复位");
        let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = RefreshingGuard::new(&flag);
            assert!(flag.load(Ordering::SeqCst));
            panic!("模拟 fetch 中 panic");
        }));
        assert!(unwound.is_err());
        assert!(!flag.load(Ordering::SeqCst), "panic unwind 后标志必须复位");
    }

    #[test]
    fn every_shippable_provider_has_a_logo_and_the_rest_fall_back() {
        for id in [
            "claude",
            "jcode",
            "anthropic-api",
            "openai",
            "openai-api",
            "gemini",
            "google",
            "copilot",
            "openrouter",
            "bedrock",
            "azure",
            "cursor",
            "antigravity",
            "grok-build",
            "xai",
            "mistral",
            "deepseek",
            "moonshotai",
            "groq",
            "perplexity",
            "huggingface",
            "togetherai",
            "cerebras",
            "nvidia-nim",
            "lmstudio",
            "ollama",
        ] {
            let bytes = logo(id).unwrap_or_else(|| panic!("{id} should have a logo"));
            assert!(
                bytes.starts_with(b"<svg"),
                "{id}'s logo should be an svg document"
            );
        }
        assert!(logo("unknown-provider").is_none());
        assert!(logo("magpie").is_some());
        assert_eq!(lettermark("jcode router"), "J");
        assert_eq!(lettermark(""), "?");
    }

    #[test]
    fn merge_usage_isolates_magpie_relays_from_direct_oauth_and_matches_models() {
        let mut accounts = parse(
            r#"{"providers":[
                {"id":"openai","display_name":"OpenAI","status":"available","auth_kind":"OAuth"},
                {"id":"antigravity","display_name":"Antigravity","status":"available","auth_kind":"OAuth"},
                {"id":"claude","display_name":"Claude","status":"not_configured","auth_kind":"OAuth"}
            ]}"#,
        )
        .unwrap();
        merge_usage(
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
                        ["Magpie kind", "subscription"],
                        ["Plan", "Google AI Ultra"],
                        ["Last used", "just now"]
                    ],
                    "error": null
                },
                {
                    "provider_name": "Antigravity (o***n@gmail.com) [Magpie]",
                    "limits": [
                        {"name": "Gemini · 7 days", "usage_percent": 99.5, "reset_in": "5d 23h"}
                    ],
                    "extra_info": [
                        ["Magpie relay", "magpie"],
                        ["Magpie provider", "agy-cli"],
                        ["Magpie kind", "subscription"],
                        ["Plan", "Antigravity Starter Quota"],
                        ["Notice", "agy's sign-in is due to be renewed."]
                    ],
                    "error": null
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
                    ],
                    "error": null
                },
                {
                    "provider_name": "A6免费 (sk-R…hAwI) [Magpie]",
                    "limits": [],
                    "extra_info": [
                        ["Magpie relay", "magpie"],
                        ["Magpie provider", "a6"],
                        ["Magpie kind", "balance"],
                        ["Balance", "$3.84"]
                    ],
                    "error": null
                },
                {
                    "provider_name": "Antigravity",
                    "limits": [],
                    "extra_info": [["Recorded turns (this machine)", "18"]],
                    "error": null
                },
                {
                    "provider_name": "OpenAI (ChatGPT)",
                    "limits": [{"name": "Monthly window", "usage_percent": 7.0, "reset_in": "27d 16h"}],
                    "extra_info": [["Plan", "free"]],
                    "error": null
                }
            ]}"#,
        );

        // Direct OAuth Antigravity only gets its own direct report, never Magpie's.
        let direct_agy = accounts.iter().find(|a| a.id == "antigravity").unwrap();
        assert!(!direct_agy.is_relay_quota_only());
        assert_eq!(direct_agy.usage_reports.len(), 1);
        assert!(direct_agy.limits.is_empty());

        // Magpie relay sits with available accounts (before not_configured Claude).
        let magpie_pos = accounts.iter().position(|a| a.id == "magpie").unwrap();
        let claude_pos = accounts.iter().position(|a| a.id == "claude").unwrap();
        assert!(magpie_pos < claude_pos);

        let magpie = &accounts[magpie_pos];
        assert!(magpie.is_relay_quota_only());
        assert_eq!(magpie.display_name, "Magpie");
        assert_eq!(magpie.usage_reports.len(), 3);
        // The stale esseen report (renewal notice, same slug as the active
        // live account) is pruned at merge time.
        assert!(
            !magpie
                .usage_reports
                .iter()
                .any(|report| report.provider_name.contains("o***n@gmail.com"))
        );
        // Active `✦` report drives top-level max percent (50.6%), never the inactive 99.5%.
        assert_eq!(magpie.active_report().unwrap().display_title(), "Antigravity (q***4@gmail.com)");
        assert!((magpie.max_usage_percent().unwrap() - 50.6).abs() < 0.01);
        assert_eq!(magpie.active_report().unwrap().logo_provider_id(), Some("antigravity"));
        assert_eq!(
            magpie.usage_reports[2].balance_summary(),
            Some(("Balance", "$3.84"))
        );

        // Model prefix matching picks the exact upstream report.
        assert_eq!(
            magpie
                .report_for_model(Some("opencode-go/glm-5"))
                .unwrap()
                .display_title(),
            "OpenCode Go"
        );
        assert_eq!(
            magpie
                .report_for_model(Some("agy-cli/gemini-4-neon"))
                .unwrap()
                .display_title(),
            "Antigravity (q***4@gmail.com)"
        );
        // Routed `magpie:<upstream>/...` model strings resolve to the exact
        // upstream report (the first `/` segment here is `magpie:opencode-go`).
        assert_eq!(
            magpie
                .report_for_model(Some("magpie:opencode-go/muse-ember-1.1"))
                .unwrap()
                .display_title(),
            "OpenCode Go"
        );
        assert_eq!(
            magpie
                .report_for_model(Some("magpie:agy-cli/gemini-4-neon"))
                .unwrap()
                .display_title(),
            "Antigravity (q***4@gmail.com)"
        );
        assert_eq!(
            credential_id("openai-compatible:magpie", Some("openai-compatible:magpie")),
            "magpie"
        );
    }

    #[test]
    fn magpie_balance_only_active_report_does_not_leak_other_upstreams_limits() {
        let mut accounts = Vec::new();
        merge_usage(
            &mut accounts,
            r#"{"providers":[
                {
                    "provider_name": "A6免费 [Magpie] ✦",
                    "limits": [],
                    "extra_info": [
                        ["Magpie relay", "magpie"],
                        ["Magpie provider", "a6"],
                        ["Magpie kind", "balance"],
                        ["Balance", "$3.84"]
                    ]
                },
                {
                    "provider_name": "Antigravity [Magpie]",
                    "limits": [{"name": "Gemini · 7 days", "usage_percent": 99.0}],
                    "extra_info": [
                        ["Magpie relay", "magpie"],
                        ["Magpie provider", "agy-cli"]
                    ]
                }
            ]}"#,
        );
        let magpie = accounts.iter().find(|a| a.id == "magpie").unwrap();
        assert_eq!(magpie.max_usage_percent(), None);
        assert_eq!(
            magpie.active_report().unwrap().balance_summary(),
            Some(("Balance", "$3.84"))
        );
    }

    #[test]
    fn limits_for_model_isolates_disjoint_antigravity_pools_without_affecting_single_pool() {
        let agy_limits = vec![
            UsageLimit {
                name: "Gemini · 7 days".into(),
                usage_percent: 50.1,
                reset_in: Some("2d 22h".into()),
            },
            UsageLimit {
                name: "Gemini · 5 hours".into(),
                usage_percent: 8.5,
                reset_in: Some("3h 17m".into()),
            },
            UsageLimit {
                name: "Claude & GPT · 7 days".into(),
                usage_percent: 88.0,
                reset_in: Some("1d 22h".into()),
            },
            UsageLimit {
                name: "Claude & GPT · 5 hours".into(),
                usage_percent: 12.0,
                reset_in: None,
            },
        ];
        let gemini_only = limits_for_model(&agy_limits, Some("agy-cli/gemini-4-neon"));
        assert_eq!(gemini_only.len(), 2);
        assert!(gemini_only.iter().all(|l| l.name.starts_with("Gemini")));

        let claude_only = limits_for_model(&agy_limits, Some("agy-cli/claude-sonnet-4-6"));
        assert_eq!(claude_only.len(), 2);
        assert!(claude_only.iter().all(|l| l.name.starts_with("Claude & GPT")));

        let gpt_only = limits_for_model(&agy_limits, Some("gpt-5.4"));
        assert_eq!(gpt_only.len(), 2);
        assert!(gpt_only.iter().all(|l| l.name.starts_with("Claude & GPT")));

        // Unknown/absent model keeps all windows.
        assert_eq!(limits_for_model(&agy_limits, None).len(), 4);
        assert_eq!(limits_for_model(&agy_limits, Some("deepseek-r1")).len(), 4);

        // Single-pool providers (like Claude OAuth with Opus sub-window) keep all limits.
        let claude_limits = vec![
            UsageLimit {
                name: "5 hour".into(),
                usage_percent: 82.0,
                reset_in: Some("1h".into()),
            },
            UsageLimit {
                name: "7 day".into(),
                usage_percent: 45.0,
                reset_in: Some("3d".into()),
            },
            UsageLimit {
                name: "Claude Opus · 7 day".into(),
                usage_percent: 30.0,
                reset_in: Some("3d".into()),
            },
        ];
        assert_eq!(
            limits_for_model(&claude_limits, Some("claude-opus-4-6")).len(),
            3
        );
    }

    #[test]
    fn request_force_refresh_sets_flag_and_cached_snapshot_accessor_reads_extra_info() {
        let was_refreshing = REFRESHING.load(Ordering::SeqCst);
        let was_force = FORCE_REFRESH.load(Ordering::SeqCst);
        FORCE_REFRESH.store(false, Ordering::SeqCst);
        let generation = request_force_refresh().expect("manual refresh begins");
        assert_eq!(manual_refresh_in_flight_generation(), Some(generation));
        // A second click while in flight is rejected instead of queueing.
        assert_eq!(request_force_refresh(), None);
        assert!(FORCE_REFRESH.swap(was_force, Ordering::SeqCst));
        assert!(is_refreshing());
        REFRESHING.store(was_refreshing, Ordering::SeqCst);
        // Complete the generation so later tests are not blocked by it.
        let completed = manual_refresh_lock().complete(
            generation,
            now_unix_ms(),
            &[],
            None,
        );
        assert_eq!(completed.map(|outcome| outcome.generation), Some(generation));
        assert_eq!(manual_refresh_in_flight_generation(), None);

        let report = UsageReport {
            provider_name: "Antigravity (q***4@gmail.com) [Magpie] ✦".into(),
            account_label: None,
            limits: Vec::new(),
            extra_info: vec![(USAGE_CACHED_SNAPSHOT_KEY.into(), "12m ago".into())],
            banked_reset: None,
        };
        assert_eq!(report.cached_snapshot(), Some("12m ago"));
    }

    #[test]
    fn failed_manual_refresh_does_not_publish_over_cached_snapshot() {
        // 强制刷新失败时 usage 命令失败，只剩 auth 行（无额度）；该快照
        // 不得发布覆盖已缓存的旧额度快照。
        fn account(id: &str, with_limit: bool) -> Account {
            Account {
                id: id.into(),
                display_name: id.into(),
                status: "available".into(),
                auth_kind: "OAuth".into(),
                method: "OAuth".into(),
                limits: if with_limit {
                    vec![UsageLimit { name: "5h".into(), usage_percent: 42.0, reset_in: None }]
                } else {
                    Vec::new()
                },
                usage_reports: Vec::new(),
            }
        }
        let cached = vec![account("claude", true)];
        let limitless = vec![account("claude", false)];
        let (tx, rx) = channel();
        let poller = Poller {
            subscribers: Mutex::new(vec![tx]),
            latest: Mutex::new(Some(cached.clone())),
        };
        // 手动刷新 + usage 失败：抑制发布，旧快照原样保留且不下发。
        let usage_error = Some("jcode usage exited with exit code: 1");
        assert!(should_suppress_publish(Some(7), usage_error));
        if !should_suppress_publish(Some(7), usage_error) {
            poller.publish(limitless.clone());
        }
        assert_eq!(poller.latest.lock().unwrap().as_ref(), Some(&cached));
        assert!(rx.try_recv().is_err(), "suppressed snapshot must not be delivered");
        // 对照：非手动轮询失败、或手动刷新成功时照常发布。
        assert!(!should_suppress_publish(None, usage_error));
        assert!(!should_suppress_publish(Some(7), None));
        poller.publish(limitless.clone());
        assert_eq!(poller.latest.lock().unwrap().as_ref(), Some(&limitless));
        assert_eq!(rx.try_recv().unwrap(), limitless);
    }

    fn summary(relay: &str, attempted: u64, succeeded: u64, failed: u64) -> MagpieRefreshSummary {
        MagpieRefreshSummary {
            relay: relay.into(),
            attempted,
            succeeded,
            failed,
            error: (failed > 0).then(|| "HTTP 503".to_string()),
            refreshed_at: (succeeded > 0).then(|| "2026-12-24T06:07:30Z".to_string()),
        }
    }

    #[test]
    fn manual_refresh_state_rejects_double_click_and_stale_completion() {
        let mut state = ManualRefreshState::new();
        let generation = state.begin().expect("first click begins");
        assert_eq!(state.begin(), None, "double-click must not queue a second fetch");
        assert_eq!(state.in_flight_generation(), Some(generation));
        // Completion for a different generation is ignored.
        assert!(state
            .complete(generation + 1, 1000, &[], None)
            .is_none());
        assert_eq!(state.in_flight_generation(), Some(generation));
        let outcome = state
            .complete(generation, 1000, &[], None)
            .expect("matching completion records outcome");
        assert_eq!(outcome.kind, ManualRefreshOutcomeKind::Succeeded);
        assert!(!outcome.has_magpie_summary);
        assert_eq!(state.in_flight_generation(), None);
        assert_eq!(state.last_outcome(), Some(&outcome));
        assert!(state.begin().is_some(), "next refresh may begin after completion");
    }

    #[test]
    fn manual_refresh_outcome_classifies_magpie_summaries() {
        let mut state = ManualRefreshState::new();

        let generation = state.begin().unwrap();
        let outcome = state
            .complete(generation, 1000, &[summary("magpie", 4, 4, 0)], None)
            .unwrap();
        assert_eq!(outcome.kind, ManualRefreshOutcomeKind::Succeeded);
        assert_eq!((outcome.succeeded, outcome.attempted), (4, 4));
        assert_eq!(outcome.refreshed_at.as_deref(), Some("2026-12-24T06:07:30Z"));

        let generation = state.begin().unwrap();
        let outcome = state
            .complete(generation, 1000, &[summary("magpie", 5, 3, 2)], None)
            .unwrap();
        assert_eq!(outcome.kind, ManualRefreshOutcomeKind::PartiallyFailed);
        assert_eq!(outcome.error.as_deref(), Some("HTTP 503"));

        let generation = state.begin().unwrap();
        let outcome = state
            .complete(generation, 1000, &[summary("magpie", 2, 0, 2)], None)
            .unwrap();
        assert_eq!(outcome.kind, ManualRefreshOutcomeKind::Failed);
        assert_eq!(outcome.refreshed_at, None);

        // Command-level failure with no relay summary is a failure, not a silent success.
        let generation = state.begin().unwrap();
        let outcome = state
            .complete(generation, 1000, &[], Some("jcode usage exited with exit code: 1".into()))
            .unwrap();
        assert_eq!(outcome.kind, ManualRefreshOutcomeKind::Failed);
        assert_eq!(outcome.error.as_deref(), Some("jcode usage exited with exit code: 1"));
    }

    #[test]
    fn manual_refresh_post_success_refetch_failure_is_partial_not_success() {
        // H1: POST 成功但回拉失败时 `failed` 仍为 0、`error` 有值、
        // `refreshed_at` 被清零；不得按 `failed == 0` 误报成功。
        let refetch_failed = MagpieRefreshSummary {
            relay: "magpie".into(),
            attempted: 2,
            succeeded: 2,
            failed: 0,
            error: Some("refetch failed".into()),
            refreshed_at: None,
        };
        assert!(!refetch_failed.is_authoritative());
        let mut state = ManualRefreshState::new();
        let generation = state.begin().unwrap();
        let outcome = state.complete(generation, 1000, &[refetch_failed.clone()], None).unwrap();
        assert_eq!(outcome.kind, ManualRefreshOutcomeKind::PartiallyFailed);
        assert_eq!(outcome.refreshed_at, None);
        assert_eq!(outcome.error.as_deref(), Some("refetch failed"));

        // 一例都没刷成且回拉失败：Failed。
        let mut none_succeeded = refetch_failed;
        none_succeeded.succeeded = 0;
        let generation = state.begin().unwrap();
        let outcome = state.complete(generation, 1000, &[none_succeeded], None).unwrap();
        assert_eq!(outcome.kind, ManualRefreshOutcomeKind::Failed);
    }

    #[test]
    fn magpie_summary_authoritative_requires_success_no_error_and_timestamp() {
        let clean = summary("magpie", 1, 1, 0);
        assert!(clean.is_authoritative());
        let mut no_timestamp = clean.clone();
        no_timestamp.refreshed_at = None;
        assert!(!no_timestamp.is_authoritative());
        let mut with_error = clean.clone();
        with_error.error = Some("boom".into());
        assert!(!with_error.is_authoritative());
        let mut zero_succeeded = clean;
        zero_succeeded.succeeded = 0;
        assert!(!zero_succeeded.is_authoritative());
    }

    #[test]
    fn zero_zero_zero_terminal_row_with_error_is_kept_and_failed() {
        // 内核终局行：`force_refresh` 无可刷新目标时返回全零但带 error，
        // 不得在解析阶段被当作无信息行丢弃。
        let value: serde_json::Value = serde_json::json!({
            "attempted": 0, "succeeded": 0, "failed": 0,
            "error": "no refreshable quota targets", "refreshed_at": null
        });
        let parsed = MagpieRefreshSummary::parse("magpie".into(), &value)
            .expect("0/0/0 with error must be kept");
        assert_eq!((parsed.attempted, parsed.succeeded, parsed.failed), (0, 0, 0));
        assert_eq!(parsed.error.as_deref(), Some("no refreshable quota targets"));
        assert_eq!(parsed.refreshed_at, None);
        assert!(!parsed.is_authoritative());
        // 无 error 的 0/0/0（后台轮询）仍按旧行为丢弃。
        let bare: serde_json::Value = serde_json::json!({
            "attempted": 0, "succeeded": 0, "failed": 0, "refreshed_at": null
        });
        assert!(MagpieRefreshSummary::parse("magpie".into(), &bare).is_none());
        // 分类为 Failed，内核错误原文透传，不合成桌面自造文案。
        let mut state = ManualRefreshState::new();
        let generation = state.begin().unwrap();
        let outcome = state.complete(generation, 1000, &[parsed], None).unwrap();
        assert_eq!(outcome.kind, ManualRefreshOutcomeKind::Failed);
        assert_eq!(outcome.error.as_deref(), Some("no refreshable quota targets"));
        assert_eq!((outcome.attempted, outcome.succeeded, outcome.failed), (0, 0, 0));
        assert!(outcome.has_magpie_summary);
        assert_eq!(outcome.refreshed_at, None);
    }

    #[test]
    fn manual_refresh_zero_summary_uses_fetch_evidence() {
        let mut state = ManualRefreshState::new();
        // 已配置 Magpie 但本次没有返回任何真实额度窗口（含旧版二进制
        // 完全没有该字段且没有可用的报告）：不得伪装成功。
        let generation = state.begin().unwrap();
        let outcome = state
            .complete_with_evidence(
                generation,
                1000,
                &[],
                ManualRefreshEvidence {
                    has_configured_magpie: true,
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(outcome.kind, ManualRefreshOutcomeKind::Failed);
        assert!(outcome.error.is_some());
        assert!(!outcome.has_magpie_summary);

        // 已配置且已有无报错的实际窗口（旧版兼容路径）：允许成功。
        let generation = state.begin().unwrap();
        let outcome = state
            .complete_with_evidence(
                generation,
                1000,
                &[],
                ManualRefreshEvidence {
                    has_configured_magpie: true,
                    has_valid_magpie_window: true,
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(outcome.kind, ManualRefreshOutcomeKind::Succeeded);

        // 未配置 Magpie 的旧版二进制且命令成功：仍按旧行为成功。
        let generation = state.begin().unwrap();
        let outcome = state.complete_with_evidence(generation, 1000, &[], ManualRefreshEvidence::default()).unwrap();
        assert_eq!(outcome.kind, ManualRefreshOutcomeKind::Succeeded);

        // 报告级错误（无摘要）：Failed 并保留错误文本。
        let generation = state.begin().unwrap();
        let outcome = state
            .complete_with_evidence(
                generation,
                1000,
                &[],
                ManualRefreshEvidence {
                    has_configured_magpie: true,
                    report_error: Some("upstream 503".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(outcome.kind, ManualRefreshOutcomeKind::Failed);
        assert_eq!(outcome.error.as_deref(), Some("upstream 503"));

        // 命令级错误（INITIAL GET 失败，无摘要）：Failed。
        let generation = state.begin().unwrap();
        let outcome = state
            .complete_with_evidence(
                generation,
                1000,
                &[],
                ManualRefreshEvidence {
                    command_error: Some("jcode usage failed".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(outcome.kind, ManualRefreshOutcomeKind::Failed);
    }

    #[test]
    fn relay_authoritative_ignores_refetch_failed_summary() {
        let account = Account {
            id: "magpie".into(),
            display_name: "Magpie".into(),
            status: "available".into(),
            auth_kind: MAGPIE_RELAY_AUTH_KIND.into(),
            method: "Magpie relay".into(),
            limits: Vec::new(),
            usage_reports: vec![UsageReport {
                provider_name: "Antigravity [Magpie]".into(),
                account_label: None,
                limits: vec![UsageLimit {
                    name: "Gemini".into(),
                    usage_percent: 10.0,
                    reset_in: None,
                }],
                extra_info: vec![
                    (MAGPIE_RELAY_KEY.into(), "magpie".into()),
                    (MAGPIE_PROVIDER_KEY.into(), "agy-cli".into()),
                ],
                banked_reset: None,
            }],
        };
        let accounts = [account];
        let clean = summary("magpie", 1, 1, 0);
        assert!(relay_refresh_is_authoritative(&accounts, &["agy-cli"], &[clean]));
        // POST 成功但回拉失败：不能把本地 T3 缓存挡在权威快照之外。
        let refetch_failed = MagpieRefreshSummary {
            error: Some("refetch failed".into()),
            refreshed_at: None,
            ..summary("magpie", 1, 1, 0)
        };
        assert!(!relay_refresh_is_authoritative(
            &accounts,
            &["agy-cli"],
            &[refetch_failed]
        ));
    }

    #[test]
    fn merge_usage_dedupes_magpie_refresh_per_relay() {
        let mut accounts = parse(
            r#"{"providers":[
                {"id":"antigravity","display_name":"Google (Antigravity)","status":"available","auth_kind":"OAuth","method":"OAuth"}
            ]}"#,
        )
        .unwrap();
        let json = r#"{"providers":[
            {"provider_name":"Antigravity [Magpie]","limits":[{"name":"5h","usage_percent":10.0,"reset_in":null}],
             "extra_info":[["Magpie relay","magpie"],["Magpie provider","agy-cli"]],
             "magpie_refresh":{"attempted":5,"succeeded":3,"failed":2,"error":"HTTP 503","refreshed_at":"2026-12-24T06:07:30Z"}},
            {"provider_name":"OpenCode Go [Magpie]","limits":[{"name":"5h","usage_percent":20.0,"reset_in":null}],
             "extra_info":[["Magpie relay","magpie"],["Magpie provider","opencode-go"]],
             "magpie_refresh":{"attempted":5,"succeeded":3,"failed":2,"error":"HTTP 503","refreshed_at":"2026-12-24T06:07:30Z"}},
            {"provider_name":"WorkBuddy [Magpie]","limits":[{"name":"Total","usage_percent":30.0,"reset_in":null}],
             "extra_info":[["Magpie relay","other"],["Magpie provider","workbuddy"]],
             "magpie_refresh":{"attempted":1,"succeeded":1,"failed":0,"refreshed_at":"2026-12-24T06:07:31Z"}}
        ]}"#;
        let summaries = merge_usage(&mut accounts, json);
        assert_eq!(summaries.len(), 2, "same relay entries must not duplicate the summary");
        let mut state = ManualRefreshState::new();
        let generation = state.begin().unwrap();
        let outcome = state.complete(generation, 1000, &summaries, None).unwrap();
        assert_eq!((outcome.attempted, outcome.succeeded, outcome.failed), (6, 4, 2));
        assert_eq!(outcome.kind, ManualRefreshOutcomeKind::PartiallyFailed);

        // Missing field (legacy binary / background poll) yields no summaries.
        let mut accounts = parse(
            r#"{"providers":[
                {"id":"claude","display_name":"Claude","status":"available","auth_kind":"OAuth","method":"OAuth"}
            ]}"#,
        )
        .unwrap();
        let summaries = merge_usage(
            &mut accounts,
            r#"{"providers":[{"provider_name":"Claude","limits":[{"name":"5h","usage_percent":1.0,"reset_in":null}],"extra_info":[]}]}"#,
        );
        assert!(summaries.is_empty());
    }

    #[test]
    fn forced_magpie_snapshot_is_not_overwritten_by_newer_t3_cache() {
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path();
        // T3 checked one minute ago, relay snapshot label says 2h ago: by
        // timestamps alone T3 would win and strip the relay upstream.
        std::fs::write(
            cache.join("antigravity.json"),
            r#"{"usageLimits":{"checkedAt":"2026-12-22T09:54:04.000Z","windows":[
                {"id":"gemini-5h","kind":"session","label":"Session","usedPercent":99.0}
            ]}}"#,
        )
        .unwrap();
        let mut accounts = parse(
            r#"{"providers":[
                {"id":"antigravity","display_name":"Google (Antigravity)","status":"not_configured","auth_kind":"OAuth","method":"OAuth"}
            ]}"#,
        )
        .unwrap();
        accounts.push(Account {
            id: "magpie".into(),
            display_name: "Magpie".into(),
            status: "available".into(),
            auth_kind: MAGPIE_RELAY_AUTH_KIND.into(),
            method: "Magpie relay".into(),
            limits: vec![UsageLimit { name: "Gemini · 7 days".into(), usage_percent: 65.0, reset_in: None }],
            usage_reports: vec![UsageReport {
                provider_name: "Antigravity [Magpie]".into(),
                account_label: None,
                limits: vec![UsageLimit { name: "Gemini · 7 days".into(), usage_percent: 65.0, reset_in: None }],
                extra_info: vec![
                    (MAGPIE_RELAY_KEY.into(), "magpie".into()),
                    (MAGPIE_PROVIDER_KEY.into(), "agy-cli".into()),
                    (USAGE_CACHED_SNAPSHOT_KEY.into(), "2h ago".into()),
                ],
                banked_reset: None,
            }],
        });
        let now = parse_utc_timestamp_ms("2026-12-22T09:55:04.000Z").unwrap();
        let summaries = vec![summary("magpie", 1, 1, 0)];
        merge_local_usage_from(&mut accounts, cache, now, &summaries, true);
        let magpie = accounts.iter().find(|account| account.id == "magpie").expect("relay kept");
        assert_eq!(magpie.usage_reports.len(), 1);
        assert_eq!(magpie.limits[0].usage_percent, 65.0);
        let antigravity = accounts.iter().find(|account| account.id == "antigravity").unwrap();
        assert!(antigravity.limits.is_empty(), "newer T3 cache must not overwrite the forced Magpie snapshot");
    }

    #[test]
    fn local_t3_usage_replaces_magpie_entries_and_marks_accounts_quota_only() {
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path();
        std::fs::write(
            cache.join("antigravity.json"),
            r#"{"usageLimits":{"checkedAt":"2026-12-22T09:49:56.000Z","windows":[
                {"id":"gemini-5h","kind":"session","label":"Session","usedPercent":26.04,"resetsAt":"2026-12-22T10:09:18.000Z"},
                {"id":"gemini-weekly","kind":"weekly","label":"Weekly","usedPercent":60.57,"resetsAt":"2026-12-24T15:01:22.000Z"},
                {"id":"3p-5h","kind":"session","label":"Claude and GPT session","usedPercent":0},
                {"id":"3p-weekly","kind":"weekly","label":"Claude and GPT weekly","usedPercent":50.62,"resetsAt":"2026-12-23T15:14:37.000Z"}
            ]}}"#,
        )
        .unwrap();
        std::fs::write(
            cache.join("opencode.json"),
            r#"{"usageLimits":{"checkedAt":"2026-12-22T09:45:04.000Z","windows":[
                {"id":"go_rolling","kind":"session","label":"Go session","usedPercent":10,"resetsAt":"2026-12-22T10:32:11.000Z"},
                {"id":"go_weekly","kind":"weekly","label":"Go weekly","usedPercent":25,"resetsAt":"2026-12-28T00:00:00.000Z"},
                {"id":"go_monthly","kind":"monthly","label":"Go monthly","usedPercent":17,"resetsAt":"2027-01-19T13:34:18.000Z"}
            ]}}"#,
        )
        .unwrap();
        let mut accounts = parse(
            r#"{"providers":[
                {"id":"antigravity","display_name":"Google (Antigravity)","status":"available","auth_kind":"OAuth","method":"OAuth"},
                {"id":"opencode-go","display_name":"OpenCode Go","status":"not_configured","auth_kind":"API key","method":"not configured"}
            ]}"#,
        )
        .unwrap();
        accounts.push(Account {
            id: "magpie".into(),
            display_name: "Magpie".into(),
            status: "available".into(),
            auth_kind: MAGPIE_RELAY_AUTH_KIND.into(),
            method: "Magpie relay".into(),
            limits: Vec::new(),
            usage_reports: vec![
                UsageReport {
                    provider_name: "Antigravity (q***4@gmail.com) [Magpie]".into(),
                    account_label: None,
                    limits: vec![UsageLimit { name: "Gemini · 7 days".into(), usage_percent: 99.0, reset_in: None }],
                    extra_info: vec![
                        (MAGPIE_PROVIDER_KEY.into(), "agy-cli".into()),
                        (USAGE_CACHED_SNAPSHOT_KEY.into(), "2h ago".into()),
                    ],
                    banked_reset: None,
                },
                UsageReport {
                    provider_name: "OpenCode Go [Magpie]".into(),
                    account_label: None,
                    limits: vec![UsageLimit { name: "7 days".into(), usage_percent: 99.0, reset_in: None }],
                    extra_info: vec![
                        (MAGPIE_PROVIDER_KEY.into(), "opencode-go".into()),
                        (USAGE_CACHED_SNAPSHOT_KEY.into(), "2h ago".into()),
                    ],
                    banked_reset: None,
                },
            ],
        });
        let now = parse_utc_timestamp_ms("2026-12-22T09:55:04.000Z").unwrap();
        merge_local_usage_from(&mut accounts, cache, now, &[], false);
        assert!(!accounts.iter().any(|account| account.id == "magpie"));
        let antigravity = accounts.iter().find(|account| account.id == "antigravity").unwrap();
        let names: Vec<_> = antigravity.limits.iter().map(|limit| limit.name.as_str()).collect();
        assert_eq!(names, ["Gemini · 5h", "Gemini · Weekly", "Claude & GPT · 5h", "Claude & GPT · Weekly"]);
        assert_eq!(antigravity.limits[0].reset_in.as_deref(), Some("14m"));
        assert_eq!(antigravity.limits[3].reset_in.as_deref(), Some("1d 5h"));
        assert_eq!(antigravity.usage_reports.len(), 1);
        let opencode = accounts.iter().find(|account| account.id == "opencode-go").unwrap();
        assert!(opencode.available());
        assert!(opencode.is_local_quota_only());
        assert!(opencode.is_quota_only());
        assert_eq!(opencode.limits.len(), 3);
        assert_eq!(opencode.limits[1].name, "Go · Weekly");
        assert_eq!(opencode.usage_reports[0].cached_snapshot(), Some("10m ago"));
    }

    #[test]
    fn local_t3_usage_does_not_overwrite_live_cli_limits() {
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path();
        std::fs::write(
            cache.join("antigravity.json"),
            r#"{"usageLimits":{"checkedAt":"2026-12-22T09:00:00.000Z","windows":[
                {"id":"gemini-5h","kind":"session","label":"Session","usedPercent":99.0,"resetsAt":"2026-12-22T10:09:18.000Z"}
            ]}}"#,
        )
        .unwrap();
        let mut accounts = parse(
            r#"{"providers":[
                {"id":"antigravity","display_name":"Google (Antigravity)","status":"available","auth_kind":"OAuth","method":"OAuth"}
            ]}"#,
        )
        .unwrap();
        let live_limit = UsageLimit {
            name: "Gemini · 5h".into(),
            usage_percent: 4.0,
            reset_in: Some("2h 44m".into()),
        };
        accounts[0].limits = vec![live_limit.clone()];
        accounts[0].usage_reports = vec![UsageReport {
            provider_name: "Antigravity".into(),
            account_label: None,
            limits: vec![live_limit],
            extra_info: Vec::new(),
            banked_reset: None,
        }];
        let now = parse_utc_timestamp_ms("2026-12-22T09:55:04.000Z").unwrap();
        merge_local_usage_from(&mut accounts, cache, now, &[], false);
        let antigravity = accounts.iter().find(|account| account.id == "antigravity").unwrap();
        assert_eq!(antigravity.limits.len(), 1);
        assert_eq!(antigravity.limits[0].usage_percent, 4.0);
        assert!(antigravity.usage_reports[0].cached_snapshot().is_none());
    }

    #[test]
    fn live_magpie_upstreams_win_over_stale_t3_snapshots() {
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path();
        // T3 snapshots checked two hours ago with wrong (stale) percents.
        std::fs::write(
            cache.join("antigravity.json"),
            r#"{"usageLimits":{"checkedAt":"2026-12-22T07:55:04.000Z","windows":[
                {"id":"gemini-5h","kind":"session","label":"Session","usedPercent":99.0}
            ]}}"#,
        )
        .unwrap();
        std::fs::write(
            cache.join("opencode.json"),
            r#"{"usageLimits":{"checkedAt":"2026-12-22T07:55:04.000Z","windows":[
                {"id":"go_rolling","kind":"session","label":"Go session","usedPercent":98}
            ]}}"#,
        )
        .unwrap();
        let mut accounts = parse(
            r#"{"providers":[
                {"id":"antigravity","display_name":"Google (Antigravity)","status":"available","auth_kind":"OAuth","method":"OAuth"},
                {"id":"opencode-go","display_name":"OpenCode Go","status":"not_configured","auth_kind":"API key","method":"not configured"}
            ]}"#,
        )
        .unwrap();
        accounts.push(Account {
            id: "magpie".into(),
            display_name: "Magpie".into(),
            status: "available".into(),
            auth_kind: MAGPIE_RELAY_AUTH_KIND.into(),
            method: "Magpie relay".into(),
            limits: Vec::new(),
            usage_reports: vec![
                UsageReport {
                    provider_name: "Antigravity (q***4@gmail.com) [Magpie] ✦".into(),
                    account_label: None,
                    limits: vec![UsageLimit { name: "Gemini · 7 days".into(), usage_percent: 65.0, reset_in: None }],
                    extra_info: vec![
                        (MAGPIE_PROVIDER_KEY.into(), "agy-cli".into()),
                        (USAGE_CACHED_SNAPSHOT_KEY.into(), "1m ago".into()),
                    ],
                    banked_reset: None,
                },
                UsageReport {
                    provider_name: "OpenCode Go [Magpie]".into(),
                    account_label: None,
                    limits: vec![UsageLimit { name: "5 hours".into(), usage_percent: 13.0, reset_in: None }],
                    extra_info: vec![(MAGPIE_PROVIDER_KEY.into(), "opencode-go".into())],
                    banked_reset: None,
                },
                UsageReport {
                    provider_name: "WorkBuddy [Magpie]".into(),
                    account_label: None,
                    limits: vec![UsageLimit { name: "Total credits".into(), usage_percent: 79.0, reset_in: None }],
                    extra_info: vec![(MAGPIE_PROVIDER_KEY.into(), "workbuddy".into())],
                    banked_reset: None,
                },
            ],
        });
        let now = parse_utc_timestamp_ms("2026-12-22T09:55:04.000Z").unwrap();
        merge_local_usage_from(&mut accounts, cache, now, &[], false);

        // Relay account and both live upstreams survive; the stale T3 rows
        // neither strip them nor create dedicated local accounts.
        let magpie = accounts.iter().find(|account| account.id == "magpie").unwrap();
        assert_eq!(magpie.usage_reports.len(), 3);
        assert_eq!(
            magpie.report_for_model(Some("magpie:agy-cli/gemini-4-neon")).unwrap().limits[0].usage_percent,
            65.0
        );
        assert_eq!(
            magpie.report_for_model(Some("magpie:opencode-go/muse-ember-1.1")).unwrap().limits[0].usage_percent,
            13.0
        );
        let antigravity = accounts.iter().find(|account| account.id == "antigravity").unwrap();
        assert!(antigravity.limits.is_empty());
        let opencode = accounts.iter().find(|account| account.id == "opencode-go").unwrap();
        assert!(opencode.limits.is_empty());
        assert!(!opencode.is_local_quota_only());
    }

    #[test]
    fn relay_upstream_age_missing_label_depends_on_force_refresh() {
        fn relay_account(snapshot: Option<&str>) -> Account {
            let mut extra_info = vec![
                (MAGPIE_RELAY_KEY.into(), "magpie".into()),
                (MAGPIE_PROVIDER_KEY.into(), "agy-cli".into()),
            ];
            if let Some(label) = snapshot {
                extra_info.push((USAGE_CACHED_SNAPSHOT_KEY.into(), label.into()));
            }
            Account {
                id: "magpie".into(),
                display_name: "Magpie".into(),
                status: "available".into(),
                auth_kind: MAGPIE_RELAY_AUTH_KIND.into(),
                method: "Magpie relay".into(),
                limits: Vec::new(),
                usage_reports: vec![UsageReport {
                    provider_name: "Antigravity [Magpie]".into(),
                    account_label: None,
                    limits: vec![UsageLimit {
                        name: "Gemini".into(),
                        usage_percent: 10.0,
                        reset_in: None,
                    }],
                    extra_info,
                    banked_reset: None,
                }],
            }
        }
        // 无标签：普通轮询是本轮实时拉取，age 0；强制刷新时回拉失败
        // 残留的缓存报告可能无标签，年龄未知、不得当 age 0 压过 T3。
        let live = [relay_account(None)];
        assert_eq!(relay_upstream_age_ms(&live, &["agy-cli"], false), Some(0));
        assert_eq!(relay_upstream_age_ms(&live, &["agy-cli"], true), None);
        assert!(!relay_upstream_is_fresher(
            &live,
            &["agy-cli"],
            Some("2026-12-22T09:49:56.000Z"),
            parse_utc_timestamp_ms("2026-12-22T09:55:04.000Z").unwrap(),
            true,
        ));
        // Parseable label keeps its age.
        let cached = [relay_account(Some("12m ago"))];
        assert_eq!(relay_upstream_age_ms(&cached, &["agy-cli"], true), Some(12 * 60_000));
        // Unparseable label: unknown age, never misjudged as freshest.
        let unknown = [relay_account(Some("sometime last week"))];
        assert_eq!(relay_upstream_age_ms(&unknown, &["agy-cli"], false), None);
        assert!(!relay_upstream_is_fresher(
            &unknown,
            &["agy-cli"],
            Some("2026-12-22T09:49:56.000Z"),
            parse_utc_timestamp_ms("2026-12-22T09:55:04.000Z").unwrap(),
            false,
        ));
    }
}
