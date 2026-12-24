//! Tests for the workspace quota pill and popover (`workspace_quota_bar.rs`).
use super::quota_bar::{
    format_cached_snapshot_label_with, format_pill_numeric_label, freshness_label_at,
    headline_account, hidden_quota_entry_label, localize_quota_notice_with,
    localized_window_name_with, manual_refresh_busy, manual_refresh_feedback_text,
    pill_brand_and_limit, pill_brand_and_limit_detailed, quota_account_hide_key,
    quota_bar_fill_ratio, quota_filter_chip_text, quota_limit_detail_text, quota_mode_label, quota_pill_width_tier, quota_relay_report_hide_key, relay_brand_for_report,
    routed_magpie_account_id, short_brand, short_window_tag, unrouted_fallback_caption,
    visible_quota_accounts, threshold_color,
};
use super::*;
use crate::config::QuotaDisplayMode;

static HIDDEN_QUOTA_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

struct HiddenQuotaTestGuard(std::sync::MutexGuard<'static, ()>);

impl HiddenQuotaTestGuard {
    fn acquire() -> Self {
        let guard = HIDDEN_QUOTA_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _ = crate::config::restore_all_hidden_quota_entries();
        Self(guard)
    }
}

impl Drop for HiddenQuotaTestGuard {
    fn drop(&mut self) {
        let _ = crate::config::restore_all_hidden_quota_entries();
        let _ = &self.0;
    }
}

fn limit(name: &str, usage_percent: f32, reset_in: Option<&str>) -> accounts::UsageLimit {
    accounts::UsageLimit {
        name: name.into(),
        usage_percent,
        reset_in: reset_in.map(str::to_string),
    }
}

fn report(
    provider_name: &str,
    limits: Vec<accounts::UsageLimit>,
    extra_info: Vec<(&str, &str)>,
) -> accounts::UsageReport {
    accounts::UsageReport {
        provider_name: provider_name.into(),
        account_label: None,
        limits,
        extra_info: extra_info
            .into_iter()
            .map(|(key, value)| (key.to_string(), value.to_string()))
            .collect(),
        banked_reset: None,
    }
}

fn account(
    id: &str,
    display_name: &str,
    status: &str,
    limits: Vec<accounts::UsageLimit>,
    usage_reports: Vec<accounts::UsageReport>,
) -> accounts::Account {
    accounts::Account {
        id: id.into(),
        display_name: display_name.into(),
        status: status.into(),
        auth_kind: "OAuth".into(),
        method: String::new(),
        limits,
        usage_reports,
    }
}

/// OpenAI at 7% monthly, Claude at 82% (5h) with a banked reset,
/// Antigravity connected without numeric limits, and an expired Copilot.
fn seed_accounts() -> Vec<accounts::Account> {
    vec![
        account(
            "openai",
            "OpenAI",
            "available",
            vec![limit("Monthly window", 7.0, Some("in 20 days"))],
            Vec::new(),
        ),
        account(
            "claude",
            "Claude",
            "available",
            Vec::new(),
            vec![accounts::UsageReport {
                banked_reset: Some(accounts::BankedReset {
                    provider: accounts::ResetProvider::Claude,
                    account_label: None,
                    available_count: 1,
                    limit_reached: true,
                    next_available_at: None,
                }),
                ..report(
                    "Claude",
                    vec![
                        limit("5 hour", 82.0, Some("in 2h")),
                        limit("Weekly", 30.0, Some("in 3d")),
                    ],
                    vec![("Plan", "Max")],
                )
            }],
        ),
        account(
            "antigravity",
            "Antigravity",
            "available",
            Vec::new(),
            vec![report(
                "Antigravity",
                Vec::new(),
                vec![
                    ("Account", "user@example.com"),
                    ("Tracking", "Verbose tracking disclaimer that stays hidden"),
                ],
            )],
        ),
        account("copilot", "Copilot", "expired", Vec::new(), Vec::new()),
    ]
}

fn seeded_window<'a>(
    cx: &'a mut gpui::TestAppContext,
) -> (gpui::Entity<Workspace>, &'a mut gpui::VisualTestContext) {
    let (workspace, vcx) = cx.add_window_view(|_, cx| {
        let mut workspace = Workspace::for_test(learning::Coach::new(), cx);
        workspace.set_test_accounts(seed_accounts());
        workspace.push_test_panel("First", cx);
        workspace
    });
    (workspace, vcx)
}

#[test]
fn pill_width_tiers_reserve_full_compact_and_hidden_slots() {
    assert_eq!(quota_pill_width_tier(0.0), 0.0);
    assert_eq!(quota_pill_width_tier(159.0), 0.0);
    assert_eq!(quota_pill_width_tier(160.0), 66.0);
    assert_eq!(quota_pill_width_tier(259.0), 66.0);
    assert_eq!(quota_pill_width_tier(260.0), 106.0);
    assert_eq!(quota_pill_width_tier(459.0), 106.0);
    assert_eq!(quota_pill_width_tier(460.0), 184.0);
    assert_eq!(quota_pill_width_tier(1200.0), 184.0);
}

#[test]
fn headline_prefers_active_credential_over_higher_percent() {
    let accounts = seed_accounts();
    let headline = headline_account(&accounts, Some("openai")).unwrap();
    assert_eq!(headline.id, "openai");
}

#[test]
fn headline_falls_back_to_highest_percent_then_first_connected_or_expired() {
    let accounts = seed_accounts();
    // No active credential: Claude's 82% wins over OpenAI's 7%.
    assert_eq!(headline_account(&accounts, None).unwrap().id, "claude");
    // An unknown active id does not change the fallback.
    assert_eq!(
        headline_account(&accounts, Some("missing")).unwrap().id,
        "claude"
    );

    // Ties keep the first account in slice order.
    let tied = vec![
        account(
            "one",
            "One",
            "available",
            vec![limit("Daily", 50.0, None)],
            Vec::new(),
        ),
        account(
            "two",
            "Two",
            "available",
            vec![limit("Daily", 50.0, None)],
            Vec::new(),
        ),
    ];
    assert_eq!(headline_account(&tied, None).unwrap().id, "one");

    // No numeric limits anywhere: first connected or expired account wins,
    // skipping not-configured rows.
    let quiet = vec![
        account("off", "Off", "not_configured", Vec::new(), Vec::new()),
        account("gone", "Gone", "expired", Vec::new(), Vec::new()),
        account("on", "On", "available", Vec::new(), Vec::new()),
    ];
    assert_eq!(headline_account(&quiet, None).unwrap().id, "gone");
    assert!(headline_account(&[], None).is_none());
}

#[test]
fn headline_prefers_active_account_with_error_over_numeric_fallback() {
    let mut accounts = seed_accounts();
    accounts.push(account(
        "broken",
        "Broken",
        "available",
        Vec::new(),
        vec![report(
            "Broken",
            Vec::new(),
            vec![("Usage error", "service unavailable")],
        )],
    ));
    let headline = headline_account(&accounts, Some("broken")).unwrap();
    assert_eq!(headline.id, "broken");
}

#[test]
fn window_names_localize_for_chinese_and_preserve_english() {
    assert_eq!(localized_window_name_with("5 hour", true), "5 小时窗口");
    assert_eq!(localized_window_name_with("Weekly", true), "每周窗口");
    assert_eq!(
        localized_window_name_with("Monthly window", true),
        "月度窗口"
    );
    assert_eq!(localized_window_name_with("Session", true), "会话窗口");
    assert_eq!(localized_window_name_with("Daily", true), "每日窗口");
    assert_eq!(localized_window_name_with("7 days", true), "7 天窗口");
    assert_eq!(
        localized_window_name_with("Gemini · 7 days", true),
        "Gemini · 7 天"
    );
    assert_eq!(
        localized_window_name_with("Gemini · 5 hours", true),
        "Gemini · 5 小时"
    );
    assert_eq!(
        localized_window_name_with("Claude & GPT · 7 days", true),
        "Claude & GPT · 7 天"
    );
    assert_eq!(
        localized_window_name_with("Gemini · 5h", true),
        "Gemini · 5 小时"
    );
    assert_eq!(
        localized_window_name_with("Gemini · Weekly", true),
        "Gemini · 每周"
    );
    assert_eq!(
        localized_window_name_with("Claude & GPT · Weekly", true),
        "Claude & GPT · 每周"
    );
    assert_eq!(localized_window_name_with("5h", true), "5 小时窗口");
    assert_eq!(localized_window_name_with("7d", true), "7 天窗口");
    assert_eq!(localized_window_name_with("Mystery", true), "Mystery");
    assert_eq!(localized_window_name_with("5 hour", false), "5 hour");
    assert_eq!(localized_window_name_with("Weekly", false), "Weekly");
    assert_eq!(
        localized_window_name_with("Gemini · 7 days", false),
        "Gemini · 7 days"
    );
}

#[test]
fn freshness_labels_cover_waiting_recent_minutes_and_hours() {
    let now = 1_700_000_000_000;
    assert_eq!(freshness_label_at(None, now, true), "等待同步…");
    assert_eq!(freshness_label_at(None, now, false), "Waiting to sync…");
    assert_eq!(freshness_label_at(Some(now - 1_000), now, true), "刚刚更新");
    assert_eq!(
        freshness_label_at(Some(now - 5 * 60_000), now, true),
        "5 分钟前"
    );
    assert_eq!(
        freshness_label_at(Some(now - 5 * 60_000), now, false),
        "5m ago"
    );
    assert_eq!(
        freshness_label_at(Some(now - 2 * 3_600_000), now, true),
        "2 小时前"
    );
}

#[test]
fn short_brands_match_pill_examples() {
    let accounts = seed_accounts();
    assert_eq!(short_brand(&accounts[0]), "OpenAI");
    assert_eq!(short_brand(&accounts[1]), "Claude");
    assert_eq!(short_brand(&accounts[3]), "Copilot");
}

#[gpui::test]
fn quota_pill_width_method_hides_when_empty_in_tests(cx: &mut gpui::TestAppContext) {
    let (workspace, vcx) = cx.add_window_view(|_, cx| {
        let mut workspace = Workspace::for_test(learning::Coach::new(), cx);
        workspace.push_test_panel("First", cx);
        workspace
    });
    assert_eq!(
        workspace.read_with(vcx, |w, cx| w.quota_pill_width(1200.0, cx)),
        0.0
    );
    vcx.update(|_, cx| workspace.update(cx, |w, _| w.set_test_accounts(seed_accounts())));
    assert_eq!(
        workspace.read_with(vcx, |w, cx| w.quota_pill_width(1200.0, cx)),
        184.0
    );
    assert_eq!(
        workspace.read_with(vcx, |w, cx| w.quota_pill_width(300.0, cx)),
        106.0
    );
    assert_eq!(
        workspace.read_with(vcx, |w, cx| w.quota_pill_width(200.0, cx)),
        66.0
    );
    assert_eq!(
        workspace.read_with(vcx, |w, cx| w.quota_pill_width(100.0, cx)),
        0.0
    );
}

#[gpui::test]
fn quota_pill_sits_between_tabs_and_new_session_with_hover_tooltip(cx: &mut gpui::TestAppContext) {
    let _hidden_guard = HiddenQuotaTestGuard::acquire();
    let (_workspace, vcx) = seeded_window(cx);
    let handle = vcx.update(|window, _| window.window_handle());
    vcx.simulate_window_resize(handle, gpui::size(px(1200.0), px(700.0)));
    vcx.run_until_parked();

    let pill = vcx.debug_bounds("quota-monitor-pill").unwrap();
    let tabs = vcx.debug_bounds("live-session-tabs").unwrap();
    let plus = vcx.debug_bounds("tab-new-session").unwrap();
    assert!(
        vcx.debug_bounds("workspace-tab-row").is_some(),
        "pill renders inside the tab row"
    );
    assert!(tabs.right() <= pill.left(), "tabs={tabs:?} pill={pill:?}");
    assert!(pill.right() <= plus.left(), "pill={pill:?} plus={plus:?}");
    assert!(pill.size.width > px(0.0));

    // Hovering the closed pill shows the quick-overview tooltip.
    assert!(vcx.debug_bounds("quota-monitor-tooltip").is_none());
    vcx.simulate_mouse_move(pill.center(), None, gpui::Modifiers::default());
    vcx.run_until_parked();
    vcx.executor().advance_clock(Duration::from_secs(1));
    vcx.run_until_parked();
    assert!(vcx.debug_bounds("quota-monitor-tooltip").is_some());
}

#[gpui::test]
fn quota_popover_opens_filters_refreshes_and_closes(cx: &mut gpui::TestAppContext) {
    let _hidden_guard = HiddenQuotaTestGuard::acquire();
    let (workspace, vcx) = seeded_window(cx);
    let handle = vcx.update(|window, _| window.window_handle());
    vcx.simulate_window_resize(handle, gpui::size(px(1200.0), px(700.0)));
    vcx.run_until_parked();
    assert!(vcx.debug_bounds("quota-monitor-popover").is_none());

    let pill = vcx.debug_bounds("quota-monitor-pill").unwrap();
    vcx.simulate_click(pill.center(), gpui::Modifiers::default());
    vcx.run_until_parked();
    assert!(vcx.debug_bounds("quota-monitor-popover").is_some());
    assert!(vcx.debug_bounds("quota-popover-filters").is_some());
    assert!(vcx.debug_bounds("quota-filter-all").is_some());
    assert!(vcx.debug_bounds("quota-filter-claude").is_some());
    // Quota card (with reset), quiet connected card, and expired card.
    assert!(vcx.debug_bounds("quota-account-claude").is_some());
    assert!(vcx.debug_bounds("quota-account-openai").is_some());
    assert!(vcx.debug_bounds("quota-account-antigravity").is_some());
    assert!(vcx.debug_bounds("quota-account-copilot").is_some());
    assert!(vcx.debug_bounds("quota-reset-claude-0").is_some());

    // Filtering to Claude narrows the list to that login only.
    let chip = vcx.debug_bounds("quota-filter-claude").unwrap();
    vcx.simulate_click(chip.center(), gpui::Modifiers::default());
    vcx.run_until_parked();
    assert!(vcx.debug_bounds("quota-account-claude").is_some());
    assert!(vcx.debug_bounds("quota-account-openai").is_none());
    assert!(vcx.debug_bounds("quota-account-antigravity").is_none());
    assert!(vcx.debug_bounds("quota-account-copilot").is_none());
    assert_eq!(
        workspace.read_with(vcx, |w, _| w.quota_bar.selected_provider.clone()),
        Some("claude".to_string())
    );

    // Back to all providers.
    let all = vcx.debug_bounds("quota-filter-all").unwrap();
    vcx.simulate_click(all.center(), gpui::Modifiers::default());
    vcx.run_until_parked();
    assert!(vcx.debug_bounds("quota-account-openai").is_some());

    // Manual refresh records a request and flips the button to busy state.
    let refresh = vcx.debug_bounds("quota-popover-refresh").unwrap();
    vcx.simulate_click(refresh.center(), gpui::Modifiers::default());
    vcx.run_until_parked();
    assert!(workspace.read_with(vcx, |w, _| {
        w.quota_bar.manual_refresh_generation.is_some()
    }));

    // Complete the generation so the process-wide tracker does not leak an
    // in-flight refresh into later tests.
    let generation = workspace.read_with(vcx, |w, _| w.quota_bar.manual_refresh_generation);
    if let Some(generation) = generation {
        accounts::complete_manual_refresh_for_tests(generation, &[], None);
    }

    // Escape closes the popover.
    let focus = workspace.read_with(vcx, |w, _| w.focus_handle.clone());
    vcx.update(|window, cx| window.focus(&focus, cx));
    vcx.simulate_keystrokes("escape");
    vcx.run_until_parked();
    assert!(vcx.debug_bounds("quota-monitor-popover").is_none());
    assert!(!workspace.read_with(vcx, |w, _| w.quota_bar.open));

    // The pill reopens it, and the close button dismisses it again.
    let pill = vcx.debug_bounds("quota-monitor-pill").unwrap();
    vcx.simulate_click(pill.center(), gpui::Modifiers::default());
    vcx.run_until_parked();
    assert!(vcx.debug_bounds("quota-monitor-popover").is_some());
    let close = vcx.debug_bounds("quota-popover-close").unwrap();
    vcx.simulate_click(close.center(), gpui::Modifiers::default());
    vcx.run_until_parked();
    assert!(vcx.debug_bounds("quota-monitor-popover").is_none());

    // Reopen once more: Manage accounts closes the popover.
    let pill = vcx.debug_bounds("quota-monitor-pill").unwrap();
    vcx.simulate_click(pill.center(), gpui::Modifiers::default());
    vcx.run_until_parked();
    assert!(vcx.debug_bounds("quota-monitor-popover").is_some());
    let manage = vcx.debug_bounds("quota-popover-manage-accounts").unwrap();
    vcx.simulate_click(manage.center(), gpui::Modifiers::default());
    vcx.run_until_parked();
    assert!(vcx.debug_bounds("quota-monitor-popover").is_none());
    assert!(!workspace.read_with(vcx, |w, _| w.quota_bar.open));
}

#[gpui::test]
fn quota_pill_hides_at_narrow_window_width(cx: &mut gpui::TestAppContext) {
    let _hidden_guard = HiddenQuotaTestGuard::acquire();
    let (_workspace, vcx) = seeded_window(cx);
    let handle = vcx.update(|window, _| window.window_handle());
    vcx.simulate_window_resize(handle, gpui::size(px(1200.0), px(700.0)));
    vcx.run_until_parked();
    assert!(vcx.debug_bounds("quota-monitor-pill").is_some());

    vcx.simulate_window_resize(handle, gpui::size(px(380.0), px(600.0)));
    vcx.run_until_parked();
    assert!(
        vcx.debug_bounds("quota-monitor-pill").is_none(),
        "narrow windows keep the tab row usable"
    );
    assert!(vcx.debug_bounds("tab-new-session").is_some());
}

#[gpui::test]
fn single_panel_quota_pill_shows_wide_and_hides_narrow(cx: &mut gpui::TestAppContext) {
    let _hidden_guard = HiddenQuotaTestGuard::acquire();
    let (_workspace, vcx) = cx.add_window_view(|_, cx| {
        let mut workspace = Workspace::for_test(learning::Coach::new(), cx);
        workspace.single_panel = true;
        workspace.set_test_accounts(seed_accounts());
        workspace.open_startup_draft(cx);
        workspace
    });
    let handle = vcx.update(|window, _| window.window_handle());
    vcx.simulate_window_resize(handle, gpui::size(px(900.0), px(700.0)));
    vcx.run_until_parked();
    assert!(vcx.debug_bounds("quota-monitor-pill").is_some());

    vcx.simulate_window_resize(handle, gpui::size(px(320.0), px(600.0)));
    vcx.run_until_parked();
    assert!(vcx.debug_bounds("quota-monitor-pill").is_none());
}

#[gpui::test]
fn magpie_relay_surfaces_in_quota_popover_and_stays_isolated_from_accounts(
    cx: &mut gpui::TestAppContext,
) {
    let _hidden_guard = HiddenQuotaTestGuard::acquire();
    let mut accounts = accounts::parse(
        r#"{"providers":[
            {"id":"openai","display_name":"OpenAI","status":"available","auth_kind":"OAuth"},
            {"id":"antigravity","display_name":"Antigravity","status":"available","auth_kind":"OAuth"}
        ]}"#,
    )
    .unwrap();
    accounts::merge_usage_for_tests(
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
                    ["Plan", "Google AI Ultra"]
                ]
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
                    ["Notice", "agy's sign-in is due to be renewed."]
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
            },
            {
                "provider_name": "A6免费 (sk-R…hAwI) [Magpie]",
                "limits": [],
                "extra_info": [
                    ["Magpie relay", "magpie"],
                    ["Magpie provider", "a6"],
                    ["Magpie kind", "balance"],
                    ["Balance", "$3.84"]
                ]
            }
        ]}"#,
    );

    let (workspace, vcx) = cx.add_window_view(|_, cx| {
        let mut workspace = Workspace::for_test(learning::Coach::new(), cx);
        workspace.set_test_accounts(accounts.clone());
        workspace.push_test_panel("MagpieSession", cx);
        workspace.test_panel(0).unwrap().update(cx, |panel, _| {
            panel.provider = Some("magpie".into());
            panel.auth_method = Some("openai-compatible:magpie".into());
            panel.model = Some("opencode-go/glm-5".into());
        });
        workspace
    });
    let handle = vcx.update(|window, _| window.window_handle());
    vcx.simulate_window_resize(handle, gpui::size(px(1200.0), px(700.0)));
    vcx.run_until_parked();

    let pill = vcx.debug_bounds("quota-monitor-pill").unwrap();
    vcx.simulate_click(pill.center(), gpui::Modifiers::default());
    vcx.run_until_parked();
    assert!(vcx.debug_bounds("quota-monitor-popover").is_some());
    assert!(vcx.debug_bounds("quota-filter-magpie").is_some());
    assert!(vcx.debug_bounds("quota-account-magpie").is_some());
    assert!(vcx.debug_bounds("quota-magpie-upstream-0").is_some());
    // The stale esseen Antigravity sibling is pruned at merge time, so the
    // relay renders three upstreams (live agy-cli, opencode-go, A6).
    assert!(vcx.debug_bounds("quota-magpie-upstream-2").is_some());
    assert!(vcx.debug_bounds("quota-magpie-upstream-3").is_none());

    let chip = vcx.debug_bounds("quota-filter-magpie").unwrap();
    vcx.simulate_click(chip.center(), gpui::Modifiers::default());
    vcx.run_until_parked();
    assert!(vcx.debug_bounds("quota-account-magpie").is_some());
    assert!(vcx.debug_bounds("quota-account-antigravity").is_none());

    // Sidebar account management must never include the synthetic Magpie relay.
    let close = vcx.debug_bounds("quota-popover-close").unwrap();
    vcx.simulate_click(close.center(), gpui::Modifiers::default());
    vcx.run_until_parked();
    workspace.update(vcx, |w, cx| {
        w.sidebar_view = SidebarView::Accounts;
        cx.notify();
    });
    vcx.run_until_parked();
    assert!(vcx.debug_bounds("account-openai").is_some());
    assert!(vcx.debug_bounds("account-antigravity").is_some());
    assert!(vcx.debug_bounds("account-magpie").is_none());
}

fn magpie_test_accounts() -> Vec<accounts::Account> {
    vec![
        account(
            "openai",
            "OpenAI",
            "available",
            vec![limit("Monthly window", 7.0, None)],
            Vec::new(),
        ),
        account(
            "magpie",
            "Magpie",
            "available",
            Vec::new(),
            vec![
                report(
                    "ChatGPT [Magpie]",
                    vec![limit("Monthly", 50.0, None)],
                    vec![
                        ("Magpie relay", "magpie"),
                        ("Magpie provider", "chatgpt"),
                    ],
                ),
                report(
                    "Antigravity [Magpie]",
                    vec![limit("Gemini · Weekly", 47.8, None)],
                    vec![
                        ("Magpie relay", "magpie"),
                        ("Magpie provider", "agy-cli"),
                    ],
                ),
            ],
        ),
    ]
}

#[test]
fn pill_numeric_labels_cover_width_tiers_languages_and_brands() {
    // Wide tier: brand + window + used meaning, in both languages.
    assert_eq!(
        format_pill_numeric_label("Antigravity", "Gemini · Weekly", 50.0, 176.0, QuotaDisplayMode::Used, true),
        "Antigravity 周 已用50%"
    );
    assert_eq!(
        format_pill_numeric_label("Antigravity", "Gemini · Weekly", 50.0, 176.0, QuotaDisplayMode::Used, false),
        "Antigravity Wk 50% used"
    );
    assert_eq!(
        format_pill_numeric_label("Claude", "5 hour", 82.0, 176.0, QuotaDisplayMode::Used, true),
        "Claude 5h 已用82%"
    );
    assert_eq!(
        format_pill_numeric_label("Claude", "5 hour", 82.0, 176.0, QuotaDisplayMode::Used, false),
        "Claude 5h 82% used"
    );
    assert_eq!(
        format_pill_numeric_label("OpenAI", "Monthly window", 7.0, 176.0, QuotaDisplayMode::Used, true),
        "OpenAI 月 已用7%"
    );
    assert_eq!(
        format_pill_numeric_label("OpenAI", "Usage", 7.0, 176.0, QuotaDisplayMode::Used, false),
        "OpenAI 7% used"
    );
    // Standard tier: Antigravity compacts to AGY, no window tag.
    assert_eq!(
        format_pill_numeric_label("Antigravity", "Gemini · Weekly", 50.0, 98.0, QuotaDisplayMode::Used, true),
        "AGY 用50%"
    );
    assert_eq!(
        format_pill_numeric_label("Antigravity", "Gemini · Weekly", 50.0, 98.0, QuotaDisplayMode::Used, false),
        "AGY 50%"
    );
    assert_eq!(
        format_pill_numeric_label("Claude", "5 hour", 82.0, 98.0, QuotaDisplayMode::Used, true),
        "Claude 用82%"
    );
    // Narrow tier: bare percent only.
    assert_eq!(
        format_pill_numeric_label("Antigravity", "Gemini · Weekly", 50.0, 58.0, QuotaDisplayMode::Used, true),
        "50%"
    );
    assert_eq!(
        format_pill_numeric_label("OpenAI", "Monthly", 50.0, 58.0, QuotaDisplayMode::Used, false),
        "50%"
    );
    assert_eq!(short_window_tag("Weekly", true), "周");
    assert_eq!(short_window_tag("Weekly", false), "Wk");
    assert_eq!(short_window_tag("5h", true), "5h");
    assert_eq!(short_window_tag("Session", true), "会话");
    assert_eq!(short_window_tag("Mystery", true), "");
}

#[test]
fn relay_pill_brand_resolves_upstream_and_skips_hidden_reports() {
    let accounts = magpie_test_accounts();
    let relay = &accounts[1];
    assert_eq!(quota_account_hide_key(&accounts[0]), "account:openai");
    assert_eq!(
        quota_relay_report_hide_key(&relay, &relay.usage_reports[0]),
        "relay:magpie:chatgpt"
    );
    assert_eq!(
        quota_relay_report_hide_key(&relay, &relay.usage_reports[1]),
        "relay:magpie:agy-cli"
    );
    assert_eq!(relay_brand_for_report(&relay.usage_reports[0]), "OpenAI");
    assert_eq!(
        relay_brand_for_report(&relay.usage_reports[1]),
        "Antigravity"
    );

    // Highest visible percent wins: ChatGPT at 50% over Antigravity at 47.8%.
    let (brand, limit_info) = pill_brand_and_limit(relay, None, &[]);
    assert_eq!(brand, "OpenAI");
    assert_eq!(limit_info, Some(("Monthly".to_string(), 50.0)));

    // Hiding the ChatGPT upstream falls through to Antigravity.
    let (brand, limit_info) = pill_brand_and_limit(relay, None, &["relay:magpie:chatgpt".into()]);
    assert_eq!(brand, "Antigravity");
    assert_eq!(limit_info, Some(("Gemini · Weekly".to_string(), 47.8)));
    assert_eq!(
        format_pill_numeric_label(&brand, &limit_info.as_ref().unwrap().0, 47.8, 176.0, QuotaDisplayMode::Used, true),
        "Antigravity 周 已用48%"
    );

    // Direct accounts keep their own brand and busiest limit.
    let seed = seed_accounts();
    let (brand, limit_info) = pill_brand_and_limit(&seed[1], None, &[]);
    assert_eq!(brand, "Claude");
    assert_eq!(limit_info, Some(("5 hour".to_string(), 82.0)));
}

#[test]
fn hidden_entries_filter_visible_accounts_and_label_for_restore() {
    let seed = seed_accounts();
    let visible = visible_quota_accounts(&seed, &["account:openai".into()]);
    assert!(!visible.iter().any(|account| account.id == "openai"));
    // The pill headline no longer speaks for the hidden active account.
    assert_eq!(headline_account(&visible, Some("openai")).unwrap().id, "claude");
    assert_eq!(
        hidden_quota_entry_label("account:openai", &seed),
        "OpenAI"
    );

    let magpie_accounts = magpie_test_accounts();
    let visible = visible_quota_accounts(&magpie_accounts, &["relay:magpie:chatgpt".into()]);
    let relay = visible.iter().find(|account| account.id == "magpie").unwrap();
    assert_eq!(relay.usage_reports.len(), 1);
    assert_eq!(
        relay_brand_for_report(&relay.usage_reports[0]),
        "Antigravity"
    );
    assert_eq!(
        hidden_quota_entry_label("relay:magpie:chatgpt", &magpie_accounts),
        "Magpie · ChatGPT"
    );

    // Hiding every upstream removes the relay account from the visible list.
    let visible = visible_quota_accounts(
        &magpie_accounts,
        &[
            "relay:magpie:chatgpt".into(),
            "relay:magpie:agy-cli".into(),
        ],
    );
    assert!(!visible.iter().any(|account| account.id == "magpie"));
    assert!(!hidden_quota_entry_label("account:missing-provider", &seed)
        .trim()
        .is_empty());
    assert_eq!(
        hidden_quota_entry_label("relay:magpie:unknownslug", &seed),
        "Magpie · unknownslug"
    );

    // Distinct Magpie accounts sharing one provider slug must not share a hide key.
    let multi_agy = account(
        "magpie",
        "Magpie",
        "available",
        Vec::new(),
        vec![
            report(
                "Antigravity (q***4@gmail.com) [Magpie] ✦",
                vec![limit("Gemini · 7 days", 47.8, None)],
                vec![
                    ("Magpie relay", "magpie"),
                    ("Magpie provider", "agy-cli"),
                ],
            ),
            report(
                "Antigravity (o***n@gmail.com) [Magpie]",
                vec![limit("Gemini · 7 days", 99.5, None)],
                vec![
                    ("Magpie relay", "magpie"),
                    ("Magpie provider", "agy-cli"),
                ],
            ),
        ],
    );
    let key_primary = quota_relay_report_hide_key(&multi_agy, &multi_agy.usage_reports[0]);
    let key_secondary = quota_relay_report_hide_key(&multi_agy, &multi_agy.usage_reports[1]);
    assert_eq!(key_primary, "relay:magpie:agy-cli:q***4@gmail.com");
    assert_eq!(key_secondary, "relay:magpie:agy-cli:o***n@gmail.com");
    let visible = visible_quota_accounts(std::slice::from_ref(&multi_agy), &[key_secondary.clone()]);
    assert_eq!(visible.len(), 1);
    assert_eq!(visible[0].usage_reports.len(), 1);
    assert_eq!(
        visible[0].usage_reports[0].display_title(),
        "Antigravity (q***4@gmail.com)"
    );
    assert_eq!(
        hidden_quota_entry_label(&key_secondary, std::slice::from_ref(&multi_agy)),
        "Magpie · Antigravity (o***n@gmail.com)"
    );
}

    #[test]
    fn balance_only_active_report_keeps_seeded_limits() {
        let seeded = vec![limit("Seeded window", 10.0, None)];
        let relay = account(
            "magpie",
            "Magpie",
            "available",
            seeded.clone(),
            vec![report(
                "A6 (sk-R...hAwI) [Magpie] \u{2726}",
                Vec::new(),
                vec![
                    ("Magpie relay", "magpie"),
                    ("Magpie provider", "a6"),
                    ("Magpie kind", "balance"),
                    ("Balance", "$3.84"),
                ],
            )],
        );
        let visible = visible_quota_accounts(std::slice::from_ref(&relay), &[]);
        assert_eq!(visible.len(), 1);
        assert_eq!(
            visible[0].limits.iter().map(|l| l.name.as_str()).collect::<Vec<_>>(),
            ["Seeded window"],
            "Balance-only active report must not wipe seeded limits"
        );

        // An active report WITH limits still resyncs top-level limits.
        let relay_with_limits = account(
            "magpie",
            "Magpie",
            "available",
            seeded,
            vec![report(
                "OpenCode Go [Magpie] \u{2726}",
                vec![limit("7 days", 42.0, None)],
                vec![
                    ("Magpie relay", "magpie"),
                    ("Magpie provider", "opencode-go"),
                    ("Magpie kind", "plan"),
                ],
            )],
        );
        let visible = visible_quota_accounts(std::slice::from_ref(&relay_with_limits), &[]);
        assert_eq!(visible[0].limits.len(), 1);
        assert_eq!(visible[0].limits[0].name, "7 days");
    }
#[gpui::test]
fn hidden_account_leaves_popover_and_restores_from_hidden_section(
    cx: &mut gpui::TestAppContext,
) {
    let _hidden_guard = HiddenQuotaTestGuard::acquire();
    let (workspace, vcx) = seeded_window(cx);
    let handle = vcx.update(|window, _| window.window_handle());
    vcx.simulate_window_resize(handle, gpui::size(px(1200.0), px(700.0)));
    vcx.run_until_parked();

    let pill = vcx.debug_bounds("quota-monitor-pill").unwrap();
    vcx.simulate_click(pill.center(), gpui::Modifiers::default());
    vcx.run_until_parked();
    assert!(vcx.debug_bounds("quota-hide-account-openai").is_some());

    // Select OpenAI, then hide it: the selection must clear immediately.
    let chip = vcx.debug_bounds("quota-filter-openai").unwrap();
    vcx.simulate_click(chip.center(), gpui::Modifiers::default());
    vcx.run_until_parked();
    assert_eq!(
        workspace.read_with(vcx, |w, _| w.quota_bar.selected_provider.clone()),
        Some("openai".to_string())
    );
    let hide = vcx.debug_bounds("quota-hide-account-openai").unwrap();
    vcx.simulate_click(hide.center(), gpui::Modifiers::default());
    vcx.run_until_parked();
    assert_eq!(
        workspace.read_with(vcx, |w, _| w.quota_bar.selected_provider.clone()),
        None
    );
    assert!(vcx.debug_bounds("quota-account-openai").is_none());
    assert!(vcx.debug_bounds("quota-account-claude").is_some());
    assert!(vcx.debug_bounds("quota-hidden-section").is_some());
    assert!(vcx.debug_bounds("quota-restore-all").is_some());
    assert!(vcx.debug_bounds("quota-restore-0").is_some());

    // The hidden section sits at the bottom of the scrollable popover body;
    // scroll to the bottom so the restore button is inside the clipped viewport.
    workspace.update(vcx, |w, cx| {
        let max = f32::from(w.quota_bar.scroll.max_offset().y).max(0.0);
        w.quota_bar.scroll.set_offset(gpui::point(px(0.0), px(-max)));
        cx.notify();
    });
    vcx.run_until_parked();

    let restore = vcx.debug_bounds("quota-restore-0").unwrap();
    vcx.simulate_click(restore.center(), gpui::Modifiers::default());
    vcx.run_until_parked();
    assert!(vcx.debug_bounds("quota-account-openai").is_some());
    assert!(vcx.debug_bounds("quota-restore-all").is_none());
    crate::config::restore_all_hidden_quota_entries().unwrap();
}

#[gpui::test]
fn hidden_magpie_upstream_leaves_popover_and_restores_from_hidden_section(
    cx: &mut gpui::TestAppContext,
) {
    let _hidden_guard = HiddenQuotaTestGuard::acquire();
    let (_workspace, vcx) = cx.add_window_view(|_, cx| {
        let mut workspace = Workspace::for_test(learning::Coach::new(), cx);
        workspace.set_test_accounts(magpie_test_accounts());
        workspace.push_test_panel("MagpieSession", cx);
        workspace
    });
    let handle = vcx.update(|window, _| window.window_handle());
    vcx.simulate_window_resize(handle, gpui::size(px(1200.0), px(700.0)));
    vcx.run_until_parked();

    let pill = vcx.debug_bounds("quota-monitor-pill").unwrap();
    vcx.simulate_click(pill.center(), gpui::Modifiers::default());
    vcx.run_until_parked();
    assert!(vcx.debug_bounds("quota-account-magpie").is_some());
    assert!(vcx.debug_bounds("quota-magpie-upstream-0").is_some());
    assert!(vcx.debug_bounds("quota-magpie-upstream-1").is_some());
    assert!(vcx.debug_bounds("quota-hide-upstream-0").is_some());

    let hide = vcx.debug_bounds("quota-hide-upstream-0").unwrap();
    vcx.simulate_click(hide.center(), gpui::Modifiers::default());
    vcx.run_until_parked();
    // One upstream remains under the relay card; the other is in the restore list.
    assert!(vcx.debug_bounds("quota-account-magpie").is_some());
    assert!(vcx.debug_bounds("quota-magpie-upstream-0").is_some());
    assert!(vcx.debug_bounds("quota-magpie-upstream-1").is_none());
    assert!(vcx.debug_bounds("quota-restore-all").is_some());
    assert!(vcx.debug_bounds("quota-restore-0").is_some());

    let restore = vcx.debug_bounds("quota-restore-0").unwrap();
    vcx.simulate_click(restore.center(), gpui::Modifiers::default());
    vcx.run_until_parked();
    assert!(vcx.debug_bounds("quota-magpie-upstream-1").is_some());
    assert!(vcx.debug_bounds("quota-restore-all").is_none());
    crate::config::restore_all_hidden_quota_entries().unwrap();
}

#[test]
fn routed_magpie_live_upstream_wins_over_stale_local_accounts() {
    // Relay with live agy-cli + opencode-go upstreams, an unrelated
    // WorkBuddy at 79%, and a stale esseen Antigravity sibling. Dedicated
    // local accounts carry stale T3-style percents (98/99).
    let relay = account(
        "magpie",
        "Magpie",
        "available",
        Vec::new(),
        vec![
            report(
                "WorkBuddy [Magpie]",
                vec![limit("Total credits", 79.0, None)],
                vec![("Magpie relay", "magpie"), ("Magpie provider", "workbuddy")],
            ),
            report(
                "Antigravity (o***n@gmail.com) [Magpie]",
                vec![limit("Gemini · 7 days", 99.5, None)],
                vec![
                    ("Magpie relay", "magpie"),
                    ("Magpie provider", "agy-cli"),
                    ("Notice", "agy's sign-in is due to be renewed."),
                ],
            ),
            report(
                "Antigravity (q***4@gmail.com) [Magpie] ✦",
                vec![
                    limit("Gemini · 7 days", 65.0, None),
                    limit("Gemini · 5 hours", 7.0, None),
                ],
                vec![("Magpie relay", "magpie"), ("Magpie provider", "agy-cli")],
            ),
            report(
                "OpenCode Go [Magpie]",
                vec![limit("5 hours", 13.0, None)],
                vec![
                    ("Magpie relay", "magpie"),
                    ("Magpie provider", "opencode-go"),
                ],
            ),
        ],
    );
    let accounts = vec![
        account(
            "opencode-go",
            "OpenCode Go",
            "available",
            vec![limit("Go · 5h", 98.0, None)],
            Vec::new(),
        ),
        account(
            "antigravity",
            "Antigravity",
            "available",
            vec![limit("Gemini · 5h", 99.0, None)],
            Vec::new(),
        ),
        relay.clone(),
    ];

    // Routed sessions resolve to the relay (live upstream), not the stale
    // dedicated local accounts.
    assert_eq!(
        routed_magpie_account_id(&accounts, Some("magpie"), Some("opencode-go/muse-ember-1.1")),
        Some("magpie".to_string())
    );
    assert_eq!(
        routed_magpie_account_id(&accounts, None, Some("magpie:opencode-go/muse-ember-1.1")),
        Some("magpie".to_string())
    );
    assert_eq!(
        routed_magpie_account_id(&accounts, Some("magpie"), Some("agy-cli/gemini-4-neon")),
        Some("magpie".to_string())
    );
    assert_eq!(
        routed_magpie_account_id(&accounts, None, Some("magpie:agy-cli/gemini-4-neon")),
        Some("magpie".to_string())
    );
    // Direct (non-Magpie) sessions are not routed to the relay.
    assert_eq!(
        routed_magpie_account_id(&accounts, Some("opencode-go"), Some("opencode-go/muse-ember-1.1")),
        None
    );
    // Unknown routed upstream: no relay claim (caller falls back locally).
    assert_eq!(
        routed_magpie_account_id(&accounts, Some("magpie"), Some("magpie:unknownslug/x")),
        None
    );

    let headline = headline_account(&accounts, Some("magpie"));
    assert_eq!(headline.map(|account| account.id.as_str()), Some("magpie"));

    // Pill shows the exact upstream, never WorkBuddy (79%) or stale T3.
    let (brand, chosen) = pill_brand_and_limit(&relay, Some("magpie:opencode-go/muse-ember-1.1"), &[]);
    assert_eq!(brand, "OpenCode Go");
    assert_eq!(chosen, Some(("5 hours".to_string(), 13.0)));
    let (brand, chosen) = pill_brand_and_limit(&relay, Some("magpie:agy-cli/gemini-4-neon"), &[]);
    assert_eq!(brand, "Antigravity");
    assert_eq!(chosen, Some(("Gemini · 7 days".to_string(), 65.0)));
    // Missing upstream: no unrelated fallback limit.
    let (brand, chosen) = pill_brand_and_limit(&relay, Some("magpie:unknownslug/x"), &[]);
    assert_ne!(brand, "WorkBuddy");
    assert_eq!(chosen, None);

    // Popover-visible accounts prune the stale esseen sibling card.
    let visible = visible_quota_accounts(std::slice::from_ref(&relay), &[]);
    assert_eq!(visible.len(), 1);
    assert_eq!(visible[0].usage_reports.len(), 3);
    assert!(
        !visible[0]
            .usage_reports
            .iter()
            .any(|report| report.provider_name.contains("o***n@gmail.com"))
    );
    assert_eq!(
        visible[0]
            .report_for_model(Some("magpie:agy-cli/gemini-4-neon"))
            .unwrap()
            .limits[0]
            .usage_percent,
        65.0
    );
}

#[test]
fn pill_scopes_antigravity_limits_to_active_model_pool_and_localizes_cache_hints() {
    let agy_relay = account(
        "magpie",
        "Magpie",
        "available",
        Vec::new(),
        vec![report(
            "Antigravity (q***4@gmail.com) [Magpie] ✦",
            vec![
                limit("Gemini · 7 days", 50.1, None),
                limit("Gemini · 5 hours", 8.5, None),
                limit("Claude & GPT · 7 days", 88.4, None),
                limit("Claude & GPT · 5 hours", 12.0, None),
            ],
            vec![
                ("Magpie relay", "magpie"),
                ("Magpie provider", "agy-cli"),
            ],
        )],
    );
    // Gemini session uses the Gemini pool (50.1%), never the busier Claude & GPT pool (88.4%).
    let (brand, chosen) = pill_brand_and_limit(&agy_relay, Some("agy-cli/gemini-4-neon"), &[]);
    assert_eq!(brand, "Antigravity");
    assert_eq!(chosen, Some(("Gemini · 7 days".to_string(), 50.1)));

    // Claude session switches to the Claude & GPT pool (88.4%).
    let (brand, chosen) = pill_brand_and_limit(&agy_relay, Some("agy-cli/claude-sonnet-4-6"), &[]);
    assert_eq!(brand, "Antigravity");
    assert_eq!(chosen, Some(("Claude & GPT · 7 days".to_string(), 88.4)));

    // Direct native Antigravity account also narrows by model pool.
    let direct_agy = account(
        "antigravity",
        "Google (Antigravity)",
        "available",
        vec![
            limit("Gemini · Weekly", 51.3, None),
            limit("Claude & GPT · Weekly", 91.0, None),
        ],
        Vec::new(),
    );
    let (brand, chosen) = pill_brand_and_limit(&direct_agy, Some("gemini-3.1-pro"), &[]);
    assert_eq!(brand, "Antigravity");
    assert_eq!(chosen, Some(("Gemini · Weekly".to_string(), 51.3)));

    assert_eq!(
        format_cached_snapshot_label_with("8h 54m ago", true),
        "快照时间：8h 54m 前"
    );
    assert_eq!(
        format_cached_snapshot_label_with("just now", true),
        "快照时间：刚刚"
    );
    assert_eq!(
        format_cached_snapshot_label_with("12m ago", false),
        "Cached snapshot: 12m ago"
    );
    assert!(
        localize_quota_notice_with(
            "Cached by Magpie (deferred read); click Refresh to update.",
            true
        )
        .contains("刷新")
    );
    assert!(
        localize_quota_notice_with("agy's sign-in is due to be renewed.", true).contains("续期")
    );
}

#[test]
fn manual_refresh_busy_waits_for_its_own_generation() {
    // Same generation in flight: busy, however long the fetch takes.
    assert!(manual_refresh_busy(Some(3), Some(3)));
    // A different generation in flight (this window's already finished):
    // not busy for this window's stale generation.
    assert!(!manual_refresh_busy(Some(3), Some(4)));
    // Generation completed: not busy.
    assert!(!manual_refresh_busy(Some(3), None));
    // Another window started a refresh: genuinely refreshing.
    assert!(manual_refresh_busy(None, Some(5)));
    assert!(!manual_refresh_busy(None, None));
}

fn refresh_outcome(
    kind: accounts::ManualRefreshOutcomeKind,
    attempted: u64,
    succeeded: u64,
    failed: u64,
    error: Option<&str>,
) -> accounts::ManualRefreshOutcome {
    accounts::ManualRefreshOutcome {
        generation: 1,
        completed_unix_ms: 1000,
        kind,
        has_magpie_summary: attempted > 0,
        attempted,
        succeeded,
        failed,
        error: error.map(str::to_string),
        refreshed_at: None,
    }
}

#[test]
fn manual_refresh_feedback_text_covers_success_partial_and_failure() {
    use accounts::ManualRefreshOutcomeKind::*;
    // Legacy binary (no magpie_refresh): completion time still shown.
    let legacy = refresh_outcome(Succeeded, 0, 0, 0, None);
    assert_eq!(
        manual_refresh_feedback_text(&legacy, "Just updated", false),
        "Refreshed · Just updated"
    );
    assert_eq!(
        manual_refresh_feedback_text(&legacy, "刚刚更新", true),
        "已刷新 · 刚刚更新"
    );
    // Magpie success shows the refreshed account count.
    let magpie_ok = refresh_outcome(Succeeded, 4, 4, 0, None);
    assert_eq!(
        manual_refresh_feedback_text(&magpie_ok, "Just updated", false),
        "Refreshed · Just updated · 4/4"
    );
    let partial = refresh_outcome(PartiallyFailed, 5, 3, 2, Some("HTTP 503"));
    assert_eq!(
        manual_refresh_feedback_text(&partial, "Just updated", false),
        "Some accounts failed to refresh (3/5): HTTP 503"
    );
    assert_eq!(
        manual_refresh_feedback_text(&partial, "刚刚更新", true),
        "部分账号刷新失败（3/5）：HTTP 503"
    );
    let failed = refresh_outcome(Failed, 2, 0, 2, Some("HTTP 503"));
    assert_eq!(
        manual_refresh_feedback_text(&failed, "Just updated", false),
        "Upstream refresh failed, showing cached data: HTTP 503"
    );
    assert_eq!(
        manual_refresh_feedback_text(&failed, "刚刚更新", true),
        "上游刷新失败，当前显示缓存数据：HTTP 503"
    );
}

#[test]
fn manual_refresh_feedback_never_reports_refetch_failure_as_success() {
    use accounts::ManualRefreshOutcomeKind::*;
    // H1: POST 成功但回拉失败的摘要 `failed` 为 0，outcome 已分类为
    // PartiallyFailed；反馈文案必须展示失败原因，不能显示「已刷新」。
    let refetch_failed = refresh_outcome(PartiallyFailed, 2, 2, 0, Some("refetch failed"));
    let en = manual_refresh_feedback_text(&refetch_failed, "Just updated", false);
    assert_eq!(en, "Some accounts failed to refresh (2/2): refetch failed");
    assert!(!en.starts_with("Refreshed"));
    let zh = manual_refresh_feedback_text(&refetch_failed, "刚刚更新", true);
    assert_eq!(zh, "部分账号刷新失败（2/2）：refetch failed");
    assert!(!zh.starts_with("已刷新"));
    // 零摘要且已配置 Magpie 无可用窗口：Failed 并展示合成错误。
    let zero_summary = refresh_outcome(Failed, 0, 0, 0, Some("no usable Magpie quota data returned"));
    assert_eq!(
        manual_refresh_feedback_text(&zero_summary, "刚刚更新", true),
        "上游刷新失败，当前显示缓存数据：no usable Magpie quota data returned"
    );
}

#[test]
fn manual_refresh_feedback_zero_zero_zero_terminal_row_shows_kernel_error_without_counts() {
    use accounts::ManualRefreshOutcomeKind::*;
    // 内核终局行 0/0/0 + error：归类 Failed，透出内核原文，胶囊无 `0/0`。
    let terminal = refresh_outcome(Failed, 0, 0, 0, Some("no refreshable quota targets"));
    let zh = manual_refresh_feedback_text(&terminal, "刚刚更新", true);
    assert_eq!(zh, "上游刷新失败，当前显示缓存数据：no refreshable quota targets");
    assert!(!zh.contains("0/0"), "{zh}");
    let en = manual_refresh_feedback_text(&terminal, "Just updated", false);
    assert_eq!(en, "Upstream refresh failed, showing cached data: no refreshable quota targets");
    assert!(!en.contains("0/0"), "{en}");
    // 防御：PartiallyFailed 且 attempted 为 0 时同样不渲染计数。
    let partial_zero = refresh_outcome(PartiallyFailed, 0, 0, 0, Some("no refreshable quota targets"));
    let zh_partial = manual_refresh_feedback_text(&partial_zero, "刚刚更新", true);
    assert_eq!(zh_partial, "部分账号刷新失败：no refreshable quota targets");
    assert!(!zh_partial.contains("0/0"), "{zh_partial}");
}

#[test]
fn unrouted_fallback_names_its_upstream_and_routed_models_stay_exact() {
    let relay = account(
        "magpie",
        "Magpie",
        "available",
        Vec::new(),
        vec![
            report(
                "WorkBuddy [Magpie]",
                vec![limit("Total credits", 79.0, None)],
                vec![("Magpie relay", "magpie"), ("Magpie provider", "workbuddy")],
            ),
            report(
                "OpenCode Go [Magpie]",
                vec![limit("5 hours", 13.0, None)],
                vec![
                    ("Magpie relay", "magpie"),
                    ("Magpie provider", "opencode-go"),
                ],
            ),
        ],
    );
    // No routed model: busiest upstream (WorkBuddy), explicitly labelled.
    let detailed = pill_brand_and_limit_detailed(&relay, None, &[]);
    assert!(detailed.unrouted_fallback);
    assert_eq!(detailed.brand, "WorkBuddy");
    assert_eq!(detailed.limit, Some(("Total credits".to_string(), 79.0)));
    assert_eq!(
        unrouted_fallback_caption(&detailed.brand, true),
        "未绑定当前模型 · 显示最忙上游：WorkBuddy"
    );
    assert_eq!(
        unrouted_fallback_caption(&detailed.brand, false),
        "No model bound · busiest upstream: WorkBuddy"
    );
    // Routed models keep exact matches and are never labelled unrouted.
    for model in ["magpie:opencode-go/muse-ember-1.1", "opencode-go/muse-ember-1.1"] {
        let detailed = pill_brand_and_limit_detailed(&relay, Some(model), &[]);
        assert!(!detailed.unrouted_fallback, "{model}");
        assert_eq!(detailed.brand, "OpenCode Go", "{model}");
        assert_eq!(detailed.limit, Some(("5 hours".to_string(), 13.0)), "{model}");
    }
    // Routed but missing upstream: no fallback figure at all.
    let detailed = pill_brand_and_limit_detailed(&relay, Some("magpie:unknownslug/x"), &[]);
    assert!(!detailed.unrouted_fallback);
    assert_eq!(detailed.limit, None);
}

#[test]
fn quota_bar_fill_ratio_is_remaining_charge() {
    let cases = [
        (0.0, 1.0),
        (3.0, 0.97),
        (85.0, 0.15),
        (90.0, 0.10),
        (100.0, 0.0),
        (-25.0, 1.0),
        (250.0, 0.0),
    ];
    for (used, expected) in cases {
        let got = quota_bar_fill_ratio(used);
        assert!((got - expected).abs() < 1e-6, "used={used} got={got} want={expected}");
    }
}

#[test]
fn pill_numeric_labels_remaining_mode_three_tiers_both_languages() {
    let rem = QuotaDisplayMode::Remaining;
    assert_eq!(
        format_pill_numeric_label("Antigravity", "Gemini · Weekly", 50.0, 176.0, rem, true),
        "Antigravity 周 剩50%"
    );
    assert_eq!(
        format_pill_numeric_label("Antigravity", "Gemini · Weekly", 50.0, 176.0, rem, false),
        "Antigravity Wk 50% left"
    );
    assert_eq!(
        format_pill_numeric_label("Claude", "5 hour", 82.0, 176.0, rem, true),
        "Claude 5h 剩18%"
    );
    assert_eq!(
        format_pill_numeric_label("Claude", "5 hour", 82.0, 176.0, rem, false),
        "Claude 5h 18% left"
    );
    assert_eq!(
        format_pill_numeric_label("OpenAI", "Usage", 7.0, 176.0, rem, false),
        "OpenAI 93% left"
    );
    assert_eq!(
        format_pill_numeric_label("Antigravity", "Gemini · Weekly", 50.0, 98.0, rem, true),
        "AGY 剩50%"
    );
    assert_eq!(
        format_pill_numeric_label("Antigravity", "Gemini · Weekly", 50.0, 98.0, rem, false),
        "AGY 50%"
    );
    assert_eq!(
        format_pill_numeric_label("Claude", "5 hour", 82.0, 98.0, rem, true),
        "Claude 剩18%"
    );
    assert_eq!(
        format_pill_numeric_label("Claude", "5 hour", 82.0, 58.0, rem, true),
        "18%"
    );
    assert_eq!(
        format_pill_numeric_label("Claude", "5 hour", 82.0, 58.0, rem, false),
        "18%"
    );
}

#[test]
fn quota_detail_filter_and_mode_texts_follow_mode() {
    let rem = QuotaDisplayMode::Remaining;
    let used_mode = QuotaDisplayMode::Used;
    assert_eq!(quota_limit_detail_text(85.0, rem, true), "剩 15% · 已用 85%");
    assert_eq!(quota_limit_detail_text(85.0, rem, false), "15% left · 85% used");
    assert_eq!(quota_limit_detail_text(85.0, used_mode, true), "已用 85% · 剩 15%");
    assert_eq!(quota_limit_detail_text(85.0, used_mode, false), "85% used · 15% left");
    assert_eq!(quota_filter_chip_text(85.0, rem, true), "剩 15%");
    assert_eq!(quota_filter_chip_text(85.0, used_mode, true), "用 85%");
    assert_eq!(quota_filter_chip_text(85.0, rem, false), "15% left");
    assert_eq!(quota_filter_chip_text(85.0, used_mode, false), "85% used");
    assert_eq!(quota_mode_label(85.0, rem, true), "剩 15%");
    assert_eq!(quota_mode_label(85.0, used_mode, true), "已用 85%");
    assert_eq!(quota_mode_label(85.0, rem, false), "15% left");
    assert_eq!(quota_mode_label(85.0, used_mode, false), "85% used");
}

#[test]
fn quota_threshold_color_keys_on_used_not_remaining() {
    let theme = Theme::global();
    assert_eq!(threshold_color(95.0, theme), theme.ERROR);
    assert_eq!(threshold_color(90.0, theme), theme.ERROR);
    assert_eq!(threshold_color(75.0, theme), theme.WARN);
    assert_eq!(threshold_color(70.0, theme), theme.WARN);
    assert_eq!(threshold_color(10.0, theme), theme.ACCENT);
    assert_eq!(threshold_color(69.0, theme), theme.ACCENT);
}
