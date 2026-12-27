//! [INPUT]: 依赖 workspace 的 Theme / SidebarView / bridge 与命令通道，依赖 input 的 PromptInput 与 login_input 的掩码输入；惰性读取 jcode_base 配置的 `providers` / `provider` / `features` 字段，并通过 workspace 跨泳道契约读取活跃会话模型信息、选用模型与刷新全部模型目录。
//! [OUTPUT]: 提供 Workspace.providers 状态与 Settings「模型与供应商」结构化管理区：顶部概览与全局刷新、新开会话默认模型/默认思考强度（按模型能力过滤档位并无损写回 `[provider].default_reasoning_effort`）、自定义供应商卡（含一键拉取 `/models`）、OpenCode 风格模型浏览器（搜索/供应商筛选/选用/设为默认/单条增删）、渠道显隐、始终中文与 KV 缓存提示开关，以及向全部打开面板广播运行时刷新。
//! [POS]: workspace 的 Settings 子视图模块；无后台线程/轮询，仅在设置渲染与用户动作时惰性读取配置；测试与离线截图模式零真实磁盘写入、零 bridge 发送。
//! [PROTOCOL]: Update this header on change, then check CLAUDE.md

use super::*;
use crate::login_input::LoginInput;
use std::cell::{Cell, RefCell};

/// 自动探测渠道（内置/本机登录）列表，可在 Part B 一键隐藏。
const CHANNELS: [(&str, &str); 9] = [
    ("openai", "OpenAI"),
    ("gemini", "Gemini"),
    ("antigravity", "Antigravity"),
    ("anthropic", "Claude"),
    ("copilot", "Copilot"),
    ("cursor", "Cursor"),
    ("openrouter", "OpenRouter"),
    ("bedrock", "Bedrock"),
    ("grok-build", "Grok Build"),
];

#[derive(Clone, Copy, PartialEq, Eq)]
enum PillKind {
    Primary,
    Secondary,
    Danger,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FeatureToggle {
    AlwaysReplyZh,
    KvCacheNotices,
}

#[derive(Clone)]
struct ProviderRow {
    id: String,
    base_url: String,
    models: Vec<String>,
    default_model: Option<String>,
    supports_reasoning_effort: bool,
}

#[derive(Clone, Default)]
struct Snapshot {
    providers: Vec<ProviderRow>,
    default_provider: Option<String>,
    default_model: Option<String>,
    default_reasoning_effort: Option<String>,
    hidden_providers: Vec<String>,
    always_reply_zh: bool,
    kv_cache_miss_notices: bool,
}

impl Snapshot {
    fn load() -> Self {
        if !live() {
            return Self::fixture();
        }
        Self::from_config(&jcode_base::config::Config::load())
    }

    fn from_config(cfg: &jcode_base::config::Config) -> Self {
        Self {
            providers: cfg
                .providers
                .iter()
                .map(|(id, profile)| ProviderRow {
                    id: id.clone(),
                    base_url: profile.base_url.clone(),
                    models: profile.models.iter().map(|model| model.id.clone()).collect(),
                    default_model: profile.default_model.clone(),
                    supports_reasoning_effort: profile.supports_reasoning_effort.unwrap_or(false),
                })
                .collect(),
            default_provider: cfg.provider.default_provider.clone(),
            default_model: cfg.provider.default_model.clone(),
            default_reasoning_effort: normalize_default_effort(
                cfg.provider.default_reasoning_effort.as_deref(),
            ),
            hidden_providers: cfg.provider.hidden_providers.clone(),
            always_reply_zh: cfg.features.always_reply_zh,
            kv_cache_miss_notices: cfg.features.kv_cache_miss_notices,
        }
    }

    /// 离线截图与测试的固定样本，不触碰真实 `~/.jcode`。
    fn fixture() -> Self {
        Self {
            providers: vec![ProviderRow {
                id: "magpie".into(),
                base_url: "https://api.magpie.example/v1".into(),
                models: vec![
                    "a6/gpt-6.2-sol".into(),
                    "work/deepseek-v4.1-flash".into(),
                    "work/qwen3.5-coder".into(),
                ],
                default_model: Some("a6/gpt-6.2-sol".into()),
                supports_reasoning_effort: true,
            }],
            default_provider: Some("magpie".into()),
            default_model: Some("a6/gpt-6.2-sol".into()),
            default_reasoning_effort: Some("high".into()),
            hidden_providers: Vec::new(),
            always_reply_zh: true,
            kv_cache_miss_notices: true,
        }
    }
}

struct Form {
    /// 编辑已有供应商时的原 id；新建时为 None。
    editing: Option<String>,
    id_input: Entity<PromptInput>,
    url_input: Entity<PromptInput>,
    models_input: Entity<PromptInput>,
    key_input: Entity<LoginInput>,
    set_default: bool,
    reasoning_enabled: bool,
    /// 打开表单时的「支持思考深度 / 编排」取值，用于只在用户真正切换时改写
    /// `supports_reasoning_effort`。
    reasoning_initial: bool,
    /// 表单内拉取 `/models` 时取走的 Key 暂存；保存时输入框为空则复用。
    stashed_key: Option<String>,
}

/// `/models` 拉取的发起位置，决定结果落到配置文件还是编辑表单输入框。
#[derive(Clone, PartialEq, Eq)]
enum FetchTarget {
    Provider(String),
    Form,
}

pub(crate) struct State {
    pub(super) expanded: bool,
    loaded: Cell<bool>,
    snapshot: RefCell<Snapshot>,
    form: Option<Form>,
    delete_pending: Option<String>,
    error: Option<String>,
    notice: Option<String>,
    refreshing_all: bool,
    refresh_task: Option<gpui::Task<()>>,
    fetching: Option<FetchTarget>,
    fetch_task: Option<gpui::Task<()>>,
    search_input: RefCell<Option<Entity<PromptInput>>>,
    add_model_input: RefCell<Option<Entity<PromptInput>>>,
    add_model_target: RefCell<Option<String>>,
    browser_filter: RefCell<Option<String>>,
    scroll: ScrollHandle,
}

impl Default for State {
    fn default() -> Self {
        Self {
            // 折叠态只在 Settings 里保留一行入口；模型弹层的「管理模型与供应商 →」
            // 会通过 focus_section() 展开并滚到顶部。
            expanded: false,
            loaded: Cell::new(false),
            snapshot: RefCell::new(Snapshot::default()),
            form: None,
            delete_pending: None,
            error: None,
            notice: None,
            refreshing_all: false,
            refresh_task: None,
            fetching: None,
            fetch_task: None,
            search_input: RefCell::new(None),
            add_model_input: RefCell::new(None),
            add_model_target: RefCell::new(None),
            browser_filter: RefCell::new(None),
            scroll: ScrollHandle::new(),
        }
    }
}

impl State {
    fn ensure_loaded(&self) {
        if self.loaded.get() {
            return;
        }
        self.loaded.set(true);
        *self.snapshot.borrow_mut() = Snapshot::load();
    }

    /// 进入 Settings 时刷新一次；测试/截图只保留内存状态，避免丢弃尚未持久化的改动。
    pub(super) fn refresh_now(&self) {
        if !self.loaded.get() {
            self.ensure_loaded();
            return;
        }
        if live() {
            *self.snapshot.borrow_mut() = Snapshot::load();
        }
    }

    /// 模型弹层的「管理模型与供应商 →」落点：展开卡片并把设置滚动条拉回顶部。
    pub(super) fn focus_section(&mut self) {
        self.expanded = true;
        self.error = None;
        self.delete_pending = None;
        self.scroll.set_offset(gpui::point(px(0.0), px(0.0)));
    }

    pub(super) fn scroll_handle(&self) -> &ScrollHandle {
        &self.scroll
    }

    fn reload_from_config(&self) {
        *self.snapshot.borrow_mut() = Snapshot::load();
    }

    /// 后端 `RefreshModels` 结算到达时同步结束 Settings 的全局刷新加载态并更新反馈。
    pub(super) fn on_models_refreshed(
        &mut self,
        ok: bool,
        model_count: usize,
        message: Option<&str>,
    ) -> bool {
        if live() && self.loaded.get() {
            self.reload_from_config();
        }
        if !self.refreshing_all {
            return self.expanded;
        }
        self.refreshing_all = false;
        self.refresh_task = None;
        let text =
            crate::panel::model_popover::models_refresh_feedback_text(ok, model_count, message);
        if ok {
            self.error = None;
            self.notice = Some(text);
        } else {
            self.notice = None;
            self.error = Some(text);
        }
        true
    }
}

impl Workspace {
    pub(super) fn render_providers_section(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        self.providers.ensure_loaded();
        let zh = jcode_desktop_i18n::is_zh();
        let theme = Theme::global();
        let snapshot = self.providers.snapshot.borrow().clone();
        let expanded = self.providers.expanded;
        let toggle_label = if expanded {
            provider_text(zh, "收起", "Collapse")
        } else {
            provider_text(zh, "展开管理", "Manage")
        };

        let mut card = div()
            .id("settings-providers-section")
            .debug_selector(|| "settings-providers-section".into())
            .flex_none()
            .flex()
            .flex_col()
            .gap_2()
            .p_3()
            .rounded(Theme::radius_card())
            .bg(theme.surface_panel_bg())
            .border_1()
            .border_color(theme.surface_panel_border())
            .text_size(crate::ui_scale::px(11.0))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap(px(2.0))
                            .child(
                                div()
                                    .text_size(crate::ui_scale::px(12.0))
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(theme.TEXT)
                                    .child(provider_text(zh, "模型与供应商", "Models & Providers")),
                            )
                            .child(
                                div()
                                    .text_size(crate::ui_scale::px(10.0))
                                    .line_height(crate::ui_scale::px(14.0))
                                    .text_color(theme.TEXT_DIM)
                                    .child(provider_text(
                                        zh,
                                        "管理自定义 API 中转站与渠道可见性",
                                        "Manage custom API relays and channel visibility",
                                    )),
                            ),
                    )
                    .child(
                        provider_pill(
                            "providers-toggle".to_string(),
                            toggle_label,
                            PillKind::Secondary,
                        )
                        .on_mouse_down(
                            gpui::MouseButton::Left,
                            cx.listener(|this, _, _, cx| {
                                this.providers.expanded = !this.providers.expanded;
                                if this.providers.expanded {
                                    this.ensure_search_input(cx);
                                    this.ensure_add_model_input(cx);
                                }
                                cx.notify();
                            }),
                        ),
                    ),
            );

        if let Some(error) = self
            .providers
            .error
            .clone()
            .filter(|error| !error.trim().is_empty())
        {
            card = card.child(
                div()
                    .debug_selector(|| "providers-error".into())
                    .w_full()
                    .min_w_0()
                    .px_2p5()
                    .py_1()
                    .rounded(Theme::radius_media())
                    .bg(theme.ERROR_BG)
                    .text_color(theme.ERROR)
                    .text_size(crate::ui_scale::px(10.0))
                    .child(error),
            );
        }

        if let Some(notice) = self.providers.notice.clone().filter(|n| !n.trim().is_empty()) {
            card = card.child(
                div()
                    .debug_selector(|| "providers-notice".into())
                    .w_full()
                    .min_w_0()
                    .px_2()
                    .py_1()
                    .rounded_full()
                    .bg(theme.ACCENT_DIM)
                    .text_color(theme.ACCENT)
                    .text_size(crate::ui_scale::px(10.0))
                    .child(notice),
            );
        }

        // 顶部概览：当前会话模型/供应商、配置规模与全局刷新。聚合结果同时
        // 供下方模型浏览器使用（自定义配置模型即使守护进程未同步也先可见）。
        let (current_provider, current_model, live_routes) = self.active_session_model_info(cx);
        let browser_models = build_browser_models(
            &snapshot.providers,
            &live_routes,
            current_provider.as_deref(),
            current_model.as_deref(),
            snapshot.default_provider.as_deref(),
            snapshot.default_model.as_deref(),
        );
        let configured_model_count: usize =
            snapshot.providers.iter().map(|row| row.models.len()).sum();
        let current_label = match (current_provider.as_deref(), current_model.as_deref()) {
            (Some(provider), Some(model)) if !provider.is_empty() && !model.is_empty() => {
                format!("{provider} · {model}")
            }
            (Some(provider), _) if !provider.is_empty() => provider.to_string(),
            (_, Some(model)) if !model.is_empty() => model.to_string(),
            _ => provider_owned(zh, "无活跃会话", "No active session"),
        };
        let overview_counts = if zh {
            format!(
                "已配置 {} 个供应商 · {} 个模型（可用 {} 个）",
                snapshot.providers.len(),
                configured_model_count,
                browser_models.len()
            )
        } else {
            format!(
                "{} providers · {} configured models ({} available)",
                snapshot.providers.len(),
                configured_model_count,
                browser_models.len()
            )
        };
        let refreshing_all = self.providers.refreshing_all;
        card = card.child(
            div()
                .id("providers-overview")
                .debug_selector(|| "providers-overview".into())
                .w_full()
                .min_w_0()
                .flex()
                .flex_col()
                .gap_1()
                .p_2p5()
                .rounded(Theme::radius_card())
                .bg(theme.surface_panel_bg())
                .border_1()
                .border_color(theme.surface_panel_border())
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_1()
                        .min_w_0()
                        .child(
                            div()
                                .flex_none()
                                .text_size(crate::ui_scale::px(9.5))
                                .text_color(theme.TEXT_FAINT)
                                .child(provider_text(zh, "当前使用", "In use")),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_size(crate::ui_scale::px(10.5))
                                .text_color(theme.TEXT)
                                .child(current_label),
                        )
                        .child(
                            provider_pill(
                                "providers-refresh-all".to_string(),
                                if refreshing_all {
                                    provider_text(zh, "刷新中…", "Refreshing…")
                                } else {
                                    provider_text(zh, "刷新全部模型", "Refresh all")
                                },
                                PillKind::Primary,
                            )
                            .on_mouse_down(
                                gpui::MouseButton::Left,
                                cx.listener(|this, _, _, cx| this.refresh_all_models_clicked(cx)),
                            ),
                        ),
                )
                .child(
                    div()
                        .text_size(crate::ui_scale::px(9.5))
                        .text_color(theme.TEXT_DIM)
                        .child(overview_counts),
                ),
        );

        // 新开会话默认配置：默认供应商/模型（与供应商卡片「设为默认」双向同步）
        // 与默认思考强度（按当前默认模型合法档位过滤；自动表示清除该键）。
        {
            let default_provider = snapshot.default_provider.clone();
            let default_model = snapshot.default_model.clone();
            let custom_supports = default_provider
                .as_deref()
                .and_then(|id| {
                    snapshot
                        .providers
                        .iter()
                        .find(|row| row.id.eq_ignore_ascii_case(id))
                        .map(|row| row.supports_reasoning_effort)
                })
                .unwrap_or(false);
            let effort_ladder = default_effort_ladder(
                default_provider.as_deref(),
                default_model.as_deref(),
                custom_supports,
            );
            let effective_effort =
                effective_default_effort(snapshot.default_reasoning_effort.as_deref(), &effort_ladder);
            let default_label = match (default_provider.as_deref(), default_model.as_deref()) {
                (Some(provider), Some(model)) if !provider.is_empty() && !model.is_empty() => {
                    format!("{provider} · {model}")
                }
                (Some(provider), _) if !provider.is_empty() => provider.to_string(),
                (_, Some(model)) if !model.is_empty() => model.to_string(),
                _ => crate::tr("No default model configured").to_string(),
            };
            let mut defaults = div()
                .id("providers-new-session-defaults")
                .debug_selector(|| "providers-new-session-defaults".into())
                .w_full()
                .min_w_0()
                .flex()
                .flex_col()
                .gap_1()
                .px_2()
                .child(
                    div()
                        .text_size(crate::ui_scale::px(11.0))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(theme.TEXT)
                        .child(crate::tr("New session defaults")),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_1()
                        .min_w_0()
                        .child(
                            div()
                                .flex_none()
                                .text_size(crate::ui_scale::px(9.5))
                                .text_color(theme.TEXT_FAINT)
                                .child(crate::tr("Default model")),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_size(crate::ui_scale::px(10.5))
                                .text_color(theme.TEXT)
                                .child(default_label),
                        ),
                );
            // 默认模型胶囊：点击任一已配置模型即设为新开会话默认（与卡片按钮同步）。
            let mut model_pills = div().flex().flex_row().flex_wrap().gap_1().w_full().min_w_0();
            let mut any_model_pill = false;
            for row in &snapshot.providers {
                for model in &row.models {
                    let model = model.trim();
                    if model.is_empty() {
                        continue;
                    }
                    any_model_pill = true;
                    let is_active = default_provider
                        .as_deref()
                        .is_some_and(|id| id.eq_ignore_ascii_case(&row.id))
                        && default_model.as_deref() == Some(model);
                    let pill_provider = row.id.clone();
                    let pill_model = model.to_string();
                    let pill_label = format!("{} · {}", row.id, model);
                    model_pills = model_pills.child(
                        provider_pill(
                            format!("providers-default-model-{}-{model}", row.id),
                            pill_label,
                            if is_active {
                                PillKind::Primary
                            } else {
                                PillKind::Secondary
                            },
                        )
                        .on_mouse_down(
                            gpui::MouseButton::Left,
                            cx.listener(move |this, _, _, cx| {
                                this.set_default_model(&pill_provider, &pill_model, cx)
                            }),
                        ),
                    );
                }
            }
            if any_model_pill {
                defaults = defaults.child(model_pills);
            }
            defaults = defaults.child(
                div()
                    .text_size(crate::ui_scale::px(9.5))
                    .text_color(theme.TEXT_FAINT)
                    .child(crate::tr("Default reasoning effort")),
            );
            if effort_ladder.is_empty() {
                defaults = defaults.child(
                    div()
                        .text_size(crate::ui_scale::px(10.0))
                        .text_color(theme.TEXT_DIM)
                        .child(crate::tr(
                            "This model does not support a separate reasoning effort",
                        )),
                );
            } else {
                let mut effort_pills =
                    div().flex().flex_row().flex_wrap().gap_1().w_full().min_w_0();
                effort_pills = effort_pills.child(
                    provider_pill(
                        "providers-default-effort-auto".to_string(),
                        crate::tr("Auto (follow model default)"),
                        if effective_effort.is_none() {
                            PillKind::Primary
                        } else {
                            PillKind::Secondary
                        },
                    )
                    .on_mouse_down(
                        gpui::MouseButton::Left,
                        cx.listener(|this, _, _, cx| this.set_default_reasoning_effort(None, cx)),
                    ),
                );
                for &level in &effort_ladder {
                    let is_active = effective_effort.as_deref() == Some(level);
                    effort_pills = effort_pills.child(
                        provider_pill(
                            format!("providers-default-effort-{level}"),
                            default_effort_label(zh, level),
                            if is_active {
                                PillKind::Primary
                            } else {
                                PillKind::Secondary
                            },
                        )
                        .on_mouse_down(
                            gpui::MouseButton::Left,
                            cx.listener(move |this, _, _, cx| {
                                this.set_default_reasoning_effort(Some(level), cx)
                            }),
                        ),
                    );
                }
                defaults = defaults.child(effort_pills);
            }
            card = card.child(defaults);
        }

        if !expanded {
            return card.into_any_element();
        }

        // Part A — 自定义供应商列表 + 内联表单。
        let mut custom = div().flex().flex_col().gap_1().w_full().min_w_0().child(
            div()
                .text_size(crate::ui_scale::px(10.0))
                .text_color(theme.TEXT_DIM)
                .child(provider_text(zh, "自定义供应商", "Custom providers")),
        );
        if snapshot.providers.is_empty() {
            custom = custom.child(
                div()
                    .text_size(crate::ui_scale::px(10.0))
                    .text_color(theme.TEXT_FAINT)
                    .child(provider_text(
                        zh,
                        "尚未配置自定义供应商",
                        "No custom providers configured yet",
                    )),
            );
        }
        for row in &snapshot.providers {
            let row_id = row.id.clone();
            let is_default = snapshot.default_provider.as_deref() == Some(row.id.as_str());
            let delete_pending = self.providers.delete_pending.as_deref() == Some(row.id.as_str());
            let model_count = if zh {
                format!("{} 个模型", row.models.len())
            } else {
                format!("{} models", row.models.len())
            };
            let host = trimmed_host(&row.base_url);
            let is_current_provider = current_provider
                .as_deref()
                .is_some_and(|provider| provider.eq_ignore_ascii_case(row.id.as_str()));
            let is_local_relay = is_local_base_url(&row.base_url);
            let is_connected = live_routes.iter().any(|route| {
                route.provider.eq_ignore_ascii_case(row.id.as_str())
                    || route
                        .api_method
                        .strip_prefix("openai-compatible:")
                        .is_some_and(|name| name.eq_ignore_ascii_case(row.id.as_str()))
            });
            let filter_active =
                self.providers.browser_filter.borrow().as_deref() == Some(row.id.as_str());
            let fetching_this =
                self.providers.fetching == Some(FetchTarget::Provider(row_id.clone()));

            let mut actions = div().flex().flex_wrap().items_center().gap_1();
            {
                let view_id = row_id.clone();
                actions = actions.child(
                    provider_pill(
                        format!("providers-models-{row_id}"),
                        if filter_active {
                            provider_text(zh, "收起模型", "Hide models")
                        } else {
                            provider_text(zh, "查看模型", "View models")
                        },
                        if filter_active {
                            PillKind::Primary
                        } else {
                            PillKind::Secondary
                        },
                    )
                    .on_mouse_down(
                        gpui::MouseButton::Left,
                        cx.listener(move |this, _, _, cx| {
                            let next = if this
                                .providers
                                .browser_filter
                                .borrow()
                                .as_deref()
                                == Some(view_id.as_str())
                            {
                                None
                            } else {
                                Some(view_id.clone())
                            };
                            *this.providers.browser_filter.borrow_mut() = next;
                            cx.notify();
                        }),
                    ),
                );
            }
            {
                let fetch_id = row_id.clone();
                actions = actions.child(
                    provider_pill(
                        format!("providers-fetch-{row_id}"),
                        if fetching_this {
                            provider_text(zh, "拉取中…", "Fetching…")
                        } else {
                            provider_text(zh, "拉取 /models", "Fetch models")
                        },
                        PillKind::Secondary,
                    )
                    .on_mouse_down(
                        gpui::MouseButton::Left,
                        cx.listener(move |this, _, _, cx| {
                            this.fetch_provider_models(&fetch_id, cx)
                        }),
                    ),
                );
            }
            {
                let edit_id = row_id.clone();
                actions = actions.child(
                    provider_pill(
                        format!("providers-edit-{row_id}"),
                        provider_text(zh, "编辑", "Edit"),
                        PillKind::Secondary,
                    )
                    .on_mouse_down(
                        gpui::MouseButton::Left,
                        cx.listener(move |this, _, window, cx| {
                            this.start_provider_form(Some(edit_id.clone()), window, cx);
                        }),
                    ),
                );
            }
            if !is_default {
                let default_id = row_id.clone();
                actions = actions.child(
                    provider_pill(
                        format!("providers-default-{row_id}"),
                        provider_text(zh, "设为默认", "Set default"),
                        PillKind::Secondary,
                    )
                    .on_mouse_down(
                        gpui::MouseButton::Left,
                        cx.listener(move |this, _, _, cx| {
                            this.set_default_provider(&default_id, cx);
                        }),
                    ),
                );
            }
            {
                let delete_id = row_id.clone();
                actions = actions.child(
                    provider_pill(
                        format!("providers-delete-{row_id}"),
                        if delete_pending {
                            provider_text(zh, "确认删除？", "Confirm delete?")
                        } else {
                            provider_text(zh, "删除", "Delete")
                        },
                        if delete_pending {
                            PillKind::Danger
                        } else {
                            PillKind::Secondary
                        },
                    )
                    .on_mouse_down(
                        gpui::MouseButton::Left,
                        cx.listener(move |this, _, _, cx| {
                            this.delete_provider_confirmed(&delete_id, cx);
                        }),
                    ),
                );
            }

            custom = custom.child(
                div()
                    .debug_selector({
                        let debug_id = row_id.clone();
                        move || format!("providers-row-{debug_id}")
                    })
                    .w_full()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .p_2p5()
                    .rounded(Theme::radius_card())
                    .bg(theme.surface_panel_bg())
                    .border_1()
                    .border_color(theme.surface_panel_border())
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_1()
                            .min_w_0()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_color(theme.TEXT)
                                    .child(row_id.clone()),
                            )
                            .when(is_default, |el| {
                                el.child(
                                    div()
                                        .flex_none()
                                        .px_1p5()
                                        .py(px(1.0))
                                        .rounded_full()
                                        .bg(theme.ACCENT_DIM)
                                        .text_color(theme.ACCENT)
                                        .text_size(crate::ui_scale::px(9.0))
                                        .child(provider_text(zh, "默认", "default")),
                                )
                            })
                            .when(is_current_provider, |el| {
                                el.child(model_badge(
                                    theme,
                                    provider_text(zh, "当前供应商", "in use"),
                                    true,
                                ))
                            })
                            .when(is_connected, |el| {
                                el.child(model_badge(
                                    theme,
                                    provider_text(zh, "已连接", "connected"),
                                    false,
                                ))
                            })
                            .when(is_local_relay, |el| {
                                el.child(model_badge(
                                    theme,
                                    provider_text(zh, "本地中转", "local relay"),
                                    false,
                                ))
                            })
                            .child(
                                div()
                                    .flex_none()
                                    .text_size(crate::ui_scale::px(9.5))
                                    .text_color(theme.TEXT_FAINT)
                                    .child(model_count),
                            ),
                    )
                    .child(
                        div()
                            .text_size(crate::ui_scale::px(10.0))
                            .text_color(theme.TEXT_DIM)
                            .truncate()
                            .child(host),
                    )
                    .child(actions),
            );
        }
        custom = custom.child(
            provider_pill(
                "providers-add-custom".to_string(),
                provider_text(zh, "+ 添加自定义供应商", "+ Add custom provider"),
                PillKind::Primary,
            )
            .on_mouse_down(
                gpui::MouseButton::Left,
                cx.listener(|this, _, window, cx| this.start_provider_form(None, window, cx)),
            ),
        );
        card = card.child(custom);

        if let Some(form) = self.providers.form.as_ref() {
            let title = if form.editing.is_some() {
                provider_text(zh, "编辑供应商", "Edit provider")
            } else {
                provider_text(zh, "添加自定义供应商", "Add custom provider")
            };
            let set_default_label = format!(
                "{} {}",
                if form.set_default { "✓" } else { "·" },
                provider_text(zh, "设为默认供应商", "Set as default provider")
            );
            let reasoning_label = format!(
                "{} {}",
                if form.reasoning_enabled { "✓" } else { "·" },
                provider_text(zh, "支持思考深度 / 编排", "Reasoning depth / orchestration")
            );
            let form_box = div()
                .debug_selector(|| "providers-form".into())
                .w_full()
                .min_w_0()
                .flex()
                .flex_col()
                .gap_1p5()
                .p_2p5()
                .rounded(Theme::radius_card())
                .bg(theme.surface_panel_bg())
                .border_1()
                .border_color(theme.surface_panel_border())
                .child(div().text_size(crate::ui_scale::px(10.5)).text_color(theme.TEXT).child(title))
                .child(field_label(
                    zh,
                    "供应商标识（如 magpie / my-relay）",
                    "Provider ID (e.g. magpie / my-relay)",
                ))
                .child(input_field(theme, form.id_input.clone()))
                .child(field_label(zh, "接口地址（Base URL）", "Base URL"))
                .child(input_field(theme, form.url_input.clone()))
                .child(field_label(
                    zh,
                    "模型 ID（逗号 / 空格 / 换行分隔，可批量粘贴）",
                    "Model IDs (comma, space or newline separated)",
                ))
                .child(input_field(theme, form.models_input.clone()))
                .child(field_label(zh, "API Key", "API key"))
                .child(secret_field(theme, form.key_input.clone()))
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap_1()
                        .child(
                            toggle_pill(
                                "providers-form-set-default".to_string(),
                                set_default_label,
                                form.set_default,
                            )
                            .on_mouse_down(
                                gpui::MouseButton::Left,
                                cx.listener(|this, _, _, cx| {
                                    if let Some(form) = this.providers.form.as_mut() {
                                        form.set_default = !form.set_default;
                                    }
                                    cx.notify();
                                }),
                            ),
                        )
                        .child(
                            toggle_pill(
                                "providers-form-reasoning".to_string(),
                                reasoning_label,
                                form.reasoning_enabled,
                            )
                            .on_mouse_down(
                                gpui::MouseButton::Left,
                                cx.listener(|this, _, _, cx| {
                                    if let Some(form) = this.providers.form.as_mut() {
                                        form.reasoning_enabled = !form.reasoning_enabled;
                                    }
                                    cx.notify();
                                }),
                            ),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_1()
                        .child(
                            provider_pill(
                                "providers-form-save".to_string(),
                                provider_text(zh, "保存", "Save"),
                                PillKind::Primary,
                            )
                            .on_mouse_down(
                                gpui::MouseButton::Left,
                                cx.listener(|this, _, _, cx| this.save_provider_form(cx)),
                            ),
                        )
                        .child(
                            provider_pill(
                                "providers-form-cancel".to_string(),
                                provider_text(zh, "取消", "Cancel"),
                                PillKind::Secondary,
                            )
                            .on_mouse_down(
                                gpui::MouseButton::Left,
                                cx.listener(|this, _, _, cx| {
                                    this.providers.form = None;
                                    this.providers.error = None;
                                    cx.notify();
                                }),
                            ),
                        )
                        .child(
                            provider_pill(
                                "providers-form-fetch-models".to_string(),
                                if self.providers.fetching == Some(FetchTarget::Form) {
                                    provider_text(zh, "拉取中…", "Fetching…")
                                } else {
                                    provider_text(zh, "拉取 /models", "Fetch models")
                                },
                                PillKind::Secondary,
                            )
                            .on_mouse_down(
                                gpui::MouseButton::Left,
                                cx.listener(|this, _, _, cx| {
                                    this.fetch_provider_models_from_form(cx)
                                }),
                            ),
                        ),
                );
            card = card.child(form_box);
        }

        // Part A2 — 结构化模型浏览器：聚合活跃路由与自定义配置，搜索 + 筛选 +
        // 一键选用/设为默认/单条移除，底部内联添加模型。
        {
            self.ensure_search_input(cx);
            self.ensure_add_model_input(cx);
            let search_input = self.providers.search_input.borrow().clone();
            let add_input = self.providers.add_model_input.borrow().clone();
            let query = search_input
                .as_ref()
                .map(|input| input.read(cx).content.trim().to_string())
                .unwrap_or_default();
            let active_filter = self.providers.browser_filter.borrow().clone();
            let filtered = filter_browser_models(&browser_models, &query, active_filter.as_deref());
            let shown = filtered.len().min(80);

            let mut browser = div()
                .id("providers-browser")
                .debug_selector(|| "providers-browser".into())
                .w_full()
                .min_w_0()
                .flex()
                .flex_col()
                .gap_1()
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .child(
                            div()
                                .text_size(crate::ui_scale::px(10.0))
                                .text_color(theme.TEXT_DIM)
                                .child(provider_text(zh, "模型浏览器", "Model browser")),
                        )
                        .child(
                            div()
                                .text_size(crate::ui_scale::px(9.5))
                                .text_color(theme.TEXT_FAINT)
                                .child(if zh {
                                    format!("共 {} 个 · 显示 {}", browser_models.len(), shown)
                                } else {
                                    format!("{} total · showing {}", browser_models.len(), shown)
                                }),
                        ),
                );

            if let Some(search_input) = search_input {
                browser = browser.child(input_field(theme, search_input));
            }

            // 供应商筛选标签：全部 + 自定义供应商 + 有活跃路由的内置供应商。
            let mut filter_tags: Vec<Option<String>> = vec![None];
            for row in &snapshot.providers {
                filter_tags.push(Some(row.id.clone()));
            }
            for model_row in &browser_models {
                let provider = model_row.provider.clone();
                if !provider.is_empty()
                    && !filter_tags.iter().any(|tag| {
                        tag.as_deref().is_some_and(|t| t.eq_ignore_ascii_case(&provider))
                    })
                {
                    filter_tags.push(Some(provider));
                }
            }
            let mut tag_row = div().flex().flex_wrap().items_center().gap_1();
            for tag in filter_tags {
                let tag_value = tag.clone();
                let selector = match tag.as_deref() {
                    Some(id) => format!("providers-filter-{id}"),
                    None => "providers-filter-all".to_string(),
                };
                let label = match tag.as_deref() {
                    Some(id) => id.to_string(),
                    None => provider_owned(zh, "全部", "All"),
                };
                let is_active = active_filter == tag;
                tag_row = tag_row.child(
                    toggle_pill(selector, label, is_active).on_mouse_down(
                        gpui::MouseButton::Left,
                        cx.listener(move |this, _, _, cx| {
                            *this.providers.browser_filter.borrow_mut() = tag_value.clone();
                            cx.notify();
                        }),
                    ),
                );
            }
            browser = browser.child(tag_row);

            if filtered.is_empty() {
                browser = browser.child(
                    div()
                        .text_size(crate::ui_scale::px(10.0))
                        .text_color(theme.TEXT_FAINT)
                        .child(provider_text(
                            zh,
                            "没有符合条件的模型，可调整搜索或筛选，或在下方添加模型",
                            "No models match, adjust search/filter or add one below",
                        )),
                );
            }
            for model_row in filtered.iter().take(80) {
                let provider_label = if model_row.provider.is_empty() {
                    provider_owned(zh, "未知供应商", "Unknown provider")
                } else {
                    model_row.provider.clone()
                };
                let status = if model_row.is_current {
                    Some((provider_text(zh, "当前使用", "in use"), true))
                } else if model_row.is_default {
                    Some((provider_text(zh, "默认", "default"), true))
                } else if model_row.live && model_row.available {
                    Some((provider_text(zh, "已同步", "synced"), false))
                } else if model_row.live {
                    Some((provider_text(zh, "不可用", "unavailable"), false))
                } else {
                    Some((provider_text(zh, "已配置", "configured"), false))
                };
                let mut row_actions = div().flex().flex_wrap().items_center().gap_1();
                {
                    let picked = model_row.clone();
                    row_actions = row_actions.child(
                        provider_pill(
                            format!(
                                "providers-model-use-{}-{}",
                                model_row.provider, model_row.model
                            ),
                            if model_row.is_current {
                                provider_text(zh, "当前", "Current")
                            } else {
                                provider_text(zh, "选用", "Use")
                            },
                            if model_row.is_current {
                                PillKind::Secondary
                            } else {
                                PillKind::Primary
                            },
                        )
                        .on_mouse_down(
                            gpui::MouseButton::Left,
                            cx.listener(move |this, _, _, cx| this.use_browser_model(&picked, cx)),
                        ),
                    );
                }
                if let Some(custom_id) = model_row.custom_provider.as_deref() {
                    if !model_row.is_default {
                        let default_id = custom_id.to_string();
                        let default_model = model_row.model.clone();
                        row_actions = row_actions.child(
                            provider_pill(
                                format!("providers-model-default-{custom_id}-{}", model_row.model),
                                provider_text(zh, "设为默认", "Set default"),
                                PillKind::Secondary,
                            )
                            .on_mouse_down(
                                gpui::MouseButton::Left,
                                cx.listener(move |this, _, _, cx| {
                                    this.set_default_model(&default_id, &default_model, cx)
                                }),
                            ),
                        );
                    }
                    let remove_id = custom_id.to_string();
                    let remove_model = model_row.model.clone();
                    row_actions = row_actions.child(
                        provider_pill(
                            format!("providers-model-remove-{custom_id}-{}", model_row.model),
                            provider_text(zh, "移除 ×", "Remove ×"),
                            PillKind::Danger,
                        )
                        .on_mouse_down(
                            gpui::MouseButton::Left,
                            cx.listener(move |this, _, _, cx| {
                                this.remove_custom_model(&remove_id, &remove_model, cx)
                            }),
                        ),
                    );
                }

                let row_el = div()
                    .debug_selector({
                        let selector =
                            format!("providers-model-row-{}-{}", model_row.provider, model_row.model);
                        move || selector.clone()
                    })
                    .w_full()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .px_2()
                    .py_1()
                    .rounded_full()
                    .bg(theme.TOOL_BG.opacity(0.55))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_1()
                            .min_w_0()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_color(theme.TEXT)
                                    .child(model_row.model.clone()),
                            )
                            .child(model_badge(theme, provider_label, false)),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_1()
                            .min_w_0()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap_1()
                                    .when_some(status, |el, (text, accent)| {
                                        el.child(model_badge(theme, text, accent))
                                    })
                                    .when(!model_row.detail.is_empty(), |el| {
                                        el.child(
                                            div()
                                                .flex_none()
                                                .text_size(crate::ui_scale::px(9.0))
                                                .text_color(theme.TEXT_FAINT)
                                                .child(trimmed_host(&model_row.detail)),
                                        )
                                    }),
                            )
                            .child(row_actions),
                    );
                browser = browser.child(row_el);
            }
            if filtered.len() > shown {
                browser = browser.child(
                    div()
                        .text_size(crate::ui_scale::px(9.5))
                        .text_color(theme.TEXT_FAINT)
                        .child(provider_text(
                            zh,
                            "结果较多，仅显示前 80 个，请输入关键词缩小范围",
                            "Many results, showing the first 80, refine your search",
                        )),
                );
            }

            // 内联添加模型：选目标自定义供应商 + 输入模型 ID，回车或点添加即落盘。
            if !snapshot.providers.is_empty() {
                let stored_target = self.providers.add_model_target.borrow().clone();
                let effective_target = resolve_add_target(&snapshot, stored_target.as_deref());
                let mut add_bar = div()
                    .debug_selector(|| "providers-add-model-bar".into())
                    .w_full()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .p_2p5()
                    .rounded(Theme::radius_card())
                    .bg(theme.surface_panel_bg())
                    .border_1()
                    .border_color(theme.surface_panel_border())
                    .child(
                        div()
                            .text_size(crate::ui_scale::px(10.0))
                            .text_color(theme.TEXT_DIM)
                            .child(provider_text(zh, "+ 添加模型", "+ Add model")),
                    );
                let mut target_row = div().flex().flex_wrap().items_center().gap_1();
                for row in &snapshot.providers {
                    let target_id = row.id.clone();
                    target_row = target_row.child(
                        toggle_pill(
                            format!("providers-add-target-{}", row.id),
                            row.id.clone(),
                            effective_target.as_deref() == Some(row.id.as_str()),
                        )
                        .on_mouse_down(
                            gpui::MouseButton::Left,
                            cx.listener(move |this, _, _, cx| {
                                *this.providers.add_model_target.borrow_mut() =
                                    Some(target_id.clone());
                                cx.notify();
                            }),
                        ),
                    );
                }
                add_bar = add_bar.child(target_row);
                if let Some(add_input) = add_input {
                    add_bar = add_bar
                        .child(input_field(theme, add_input))
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap_1()
                                .child(
                                    provider_pill(
                                        "providers-add-model-submit".to_string(),
                                        provider_text(zh, "添加", "Add"),
                                        PillKind::Primary,
                                    )
                                    .on_mouse_down(
                                        gpui::MouseButton::Left,
                                        cx.listener(|this, _, _, cx| {
                                            this.add_inline_models_from_input(cx)
                                        }),
                                    ),
                                )
                                .child(
                                    div()
                                        .text_size(crate::ui_scale::px(9.5))
                                        .text_color(theme.TEXT_FAINT)
                                        .child(provider_text(
                                            zh,
                                            "回车或点击添加，立即写入配置并刷新模型目录",
                                            "Enter or Add to save and refresh the catalog",
                                        )),
                                ),
                        );
                }
                browser = browser.child(add_bar);
            }
            card = card.child(browser);
        }

        // Part B — 自动探测渠道显隐开关。
        let mut channels = div().flex().flex_wrap().items_center().gap_1();
        for (id, label) in CHANNELS {
            let hidden = snapshot
                .hidden_providers
                .iter()
                .any(|entry| entry.eq_ignore_ascii_case(id));
            let text = if hidden {
                if zh {
                    format!("{label} · 隐")
                } else {
                    format!("{label} · hidden")
                }
            } else {
                format!("✓ {label}")
            };
            let channel_id = id.to_string();
            channels = channels.child(
                toggle_pill(format!("providers-channel-{id}"), text, !hidden).on_mouse_down(
                    gpui::MouseButton::Left,
                    cx.listener(move |this, _, _, cx| {
                        this.toggle_hidden_provider(&channel_id, cx);
                    }),
                ),
            );
        }
        card = card.child(
            div()
                .flex()
                .flex_col()
                .gap_1()
                .w_full()
                .min_w_0()
                .child(
                    div()
                        .text_size(crate::ui_scale::px(10.0))
                        .line_height(crate::ui_scale::px(14.0))
                        .text_color(theme.TEXT_DIM)
                        .child(provider_text(
                            zh,
                            "渠道显示控制（不想用的本机登录渠道可一键隐藏）",
                            "Channel visibility (hide detected local login channels you don't use)",
                        )),
                )
                .child(channels),
        );

        // Part C — 账户快捷入口与对话行为开关。
        let on_off = |enabled: bool| {
            div()
                .flex_none()
                .text_color(if enabled {
                    theme.ACCENT
                } else {
                    theme.TEXT_DIM
                })
                .child(if enabled {
                    provider_text(zh, "开", "On")
                } else {
                    provider_text(zh, "关", "Off")
                })
        };
        card = card
            .child(
                div().flex().flex_wrap().items_center().gap_1().child(
                    provider_pill(
                        "providers-open-accounts".to_string(),
                        provider_text(
                            zh,
                            "打开账户与 OAuth 登录 →",
                            "Open accounts & OAuth sign-in →",
                        ),
                        PillKind::Secondary,
                    )
                    .on_mouse_down(
                        gpui::MouseButton::Left,
                        cx.listener(|this, _, window, cx| {
                            this.open_accounts_for_active(window, cx);
                        }),
                    ),
                ),
            )
            .child(
                div()
                    .id("settings-always-reply-zh")
                    .debug_selector(|| "settings-always-reply-zh".into())
                    .flex_none()
                    .px_3()
                    .py_1p5()
                    .rounded_full()
                    .flex()
                    .justify_between()
                    .items_center()
                    .gap_2()
                    .cursor_pointer()
                    .bg(theme.surface_pill_bg(snapshot.always_reply_zh))
                    .border_1()
                    .border_color(theme.surface_pill_border(snapshot.always_reply_zh))
                    .hover(|el| el.bg(Theme::global().TOOL_BG))
                    .on_mouse_down(
                        gpui::MouseButton::Left,
                        cx.listener(|this, _, _, cx| this.toggle_always_reply_zh(cx)),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap(px(2.0))
                            .child(
                                div()
                                    .text_color(Theme::global().TEXT)
                                    .child(provider_text(
                                        zh,
                                        "始终用简体中文回复",
                                        "Always reply in Simplified Chinese",
                                    )),
                            )
                            .child(
                                div()
                                    .text_size(crate::ui_scale::px(9.5))
                                    .line_height(crate::ui_scale::px(13.0))
                                    .text_color(Theme::global().TEXT_DIM)
                                    .child(provider_text(
                                        zh,
                                        "新对话轮次立即生效（含中途汇报与最终结论）",
                                        "Applies to new turns immediately (including progress updates and final answers)",
                                    )),
                            ),
                    )
                    .child(on_off(snapshot.always_reply_zh)),
            )
            .child(
                div()
                    .id("settings-kv-cache-notices")
                    .debug_selector(|| "settings-kv-cache-notices".into())
                    .flex_none()
                    .px_3()
                    .py_1p5()
                    .rounded_full()
                    .flex()
                    .justify_between()
                    .items_center()
                    .gap_2()
                    .cursor_pointer()
                    .bg(theme.surface_pill_bg(false))
                    .border_1()
                    .border_color(theme.surface_pill_border(false))
                    .hover(|el| el.bg(Theme::global().TOOL_BG))
                    .on_mouse_down(
                        gpui::MouseButton::Left,
                        cx.listener(|this, _, _, cx| this.toggle_kv_cache_notices(cx)),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_color(Theme::global().TEXT)
                            .child(provider_text(
                                zh,
                                "显示 KV 缓存未命中提示",
                                "Show KV cache miss notices",
                            )),
                    )
                    .child(on_off(snapshot.kv_cache_miss_notices)),
            );

        card.into_any_element()
    }

    fn start_provider_form(
        &mut self,
        editing: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.providers.ensure_loaded();
        let zh = jcode_desktop_i18n::is_zh();
        let row = editing.as_deref().and_then(|id| {
            self.providers
                .snapshot
                .borrow()
                .providers
                .iter()
                .find(|row| row.id.as_str() == id)
                .cloned()
        });
        let id_text = row.as_ref().map(|row| row.id.clone()).unwrap_or_default();
        let url_text = row
            .as_ref()
            .map(|row| row.base_url.clone())
            .unwrap_or_default();
        let models_text = row
            .as_ref()
            .map(|row| row.models.join(", "))
            .unwrap_or_default();
        let reasoning_initial = match editing.as_deref() {
            Some(id) if live() => jcode_base::config::Config::load()
                .providers
                .get(id)
                .and_then(|profile| profile.supports_reasoning_effort)
                .unwrap_or(true),
            _ => true,
        };

        let id_placeholder = provider_text(zh, "magpie / my-relay", "magpie / my-relay");
        let url_placeholder =
            provider_text(zh, "https://api.example.com/v1", "https://api.example.com/v1");
        let models_placeholder = provider_text(
            zh,
            "a6/gpt-6.2-sol, work/deepseek-v4.1-flash（逗号/空格/换行分隔）",
            "a6/gpt-6.2-sol, work/deepseek-v4.1-flash (comma/space/newline separated)",
        );

        let weak_id = cx.weak_entity();
        let id_input = cx.new(|cx| {
            PromptInput::new(cx, id_placeholder, move |_, _, _, app| {
                let weak = weak_id.clone();
                app.defer(move |app| {
                    let _ = weak.update(app, |this, cx| this.save_provider_form(cx));
                });
            })
            .without_command_completion()
            .without_chrome()
        });
        let weak_url = cx.weak_entity();
        let url_input = cx.new(|cx| {
            PromptInput::new(cx, url_placeholder, move |_, _, _, app| {
                let weak = weak_url.clone();
                app.defer(move |app| {
                    let _ = weak.update(app, |this, cx| this.save_provider_form(cx));
                });
            })
            .without_command_completion()
            .without_chrome()
        });
        let weak_models = cx.weak_entity();
        let models_input = cx.new(|cx| {
            PromptInput::new(cx, models_placeholder, move |_, _, _, app| {
                let weak = weak_models.clone();
                app.defer(move |app| {
                    let _ = weak.update(app, |this, cx| this.save_provider_form(cx));
                });
            })
            .without_command_completion()
            .without_chrome()
        });
        let key_placeholder = if editing.is_some() {
            provider_text(
                zh,
                "留空则保持原 API Key 不变",
                "Leave blank to keep the existing API key",
            )
        } else {
            provider_text(
                zh,
                "API Key（localhost 可留空）",
                "API key (optional for localhost)",
            )
        };
        let key_input = cx.new(|cx| LoginInput::new(cx, key_placeholder));

        if !id_text.is_empty() {
            id_input.update(cx, |input, cx| input.set_content(id_text.clone(), cx));
        }
        if !url_text.is_empty() {
            url_input.update(cx, |input, cx| input.set_content(url_text.clone(), cx));
        }
        if !models_text.is_empty() {
            models_input.update(cx, |input, cx| input.set_content(models_text.clone(), cx));
        }

        let focus = id_input.read(cx).focus_handle.clone();
        self.providers.form = Some(Form {
            editing,
            id_input,
            url_input,
            models_input,
            key_input,
            set_default: false,
            reasoning_enabled: reasoning_initial,
            reasoning_initial,
            stashed_key: None,
        });
        self.providers.error = None;
        self.providers.delete_pending = None;
        self.providers.expanded = true;
        window.focus(&focus, cx);
        cx.notify();
    }

    fn save_provider_form(&mut self, cx: &mut Context<Self>) {
        let zh = jcode_desktop_i18n::is_zh();
        let extracted = self.providers.form.as_ref().map(|form| {
            let id = form.id_input.read(cx).content.trim().to_string();
            let base_url = form.url_input.read(cx).content.trim().to_string();
            let model_ids = parse_model_ids(&form.models_input.read(cx).content);
            let key_empty = form.key_input.read(cx).content_empty();
            (
                form.editing.clone(),
                id,
                base_url,
                model_ids,
                key_empty,
                form.set_default,
                form.reasoning_enabled,
                form.reasoning_initial,
            )
        });
        let Some((
            editing,
            id,
            base_url,
            model_ids,
            key_empty,
            set_default,
            reasoning_enabled,
            reasoning_initial,
        )) = extracted
        else {
            return;
        };

        let validation_error = if id.is_empty() {
            Some(provider_owned(
                zh,
                "请先填写供应商标识",
                "Enter a provider ID",
            ))
        } else if !id
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_')
        {
            Some(provider_owned(
                zh,
                "供应商标识只能包含字母、数字、- 与 _",
                "Provider ID may only contain letters, digits, - and _",
            ))
        } else if !(base_url.starts_with("http://") || base_url.starts_with("https://")) {
            Some(provider_owned(
                zh,
                "接口地址需以 http:// 或 https:// 开头",
                "Base URL must start with http:// or https://",
            ))
        } else if model_ids.is_empty() {
            Some(provider_owned(
                zh,
                "请至少填写一个模型 ID",
                "Enter at least one model ID",
            ))
        } else if key_empty && editing.is_none() && !is_local_base_url(&base_url) {
            Some(provider_owned(
                zh,
                "请填写 API Key（localhost / 127.0.0.1 可留空）",
                "Enter an API key (optional for localhost / 127.0.0.1)",
            ))
        } else {
            None
        };
        if let Some(error) = validation_error {
            self.providers.error = Some(error);
            cx.notify();
            return;
        }

        let live_mode = live();
        let mut cfg = if live_mode {
            jcode_base::config::Config::invalidate_cache();
            match load_config_for_update() {
                Ok(cfg) => Some(cfg),
                Err(error) => {
                    self.providers.error = Some(if zh {
                        format!("保存配置失败：{error}")
                    } else {
                        format!("Could not save config: {error}")
                    });
                    cx.notify();
                    return;
                }
            }
        } else {
            None
        };
        let renaming = editing.as_deref() != Some(id.as_str());
        let duplicate = match cfg.as_ref() {
            Some(cfg) => renaming && cfg.providers.contains_key(&id),
            None => {
                let snapshot = self.providers.snapshot.borrow();
                renaming && snapshot.providers.iter().any(|row| row.id.as_str() == id)
            }
        };
        if duplicate {
            self.providers.error = Some(provider_owned(
                zh,
                "已存在同名供应商，请换一个标识",
                "A provider with this ID already exists",
            ));
            cx.notify();
            return;
        }

        let mut key = self
            .providers
            .form
            .as_ref()
            .map(|form| form.key_input.update(cx, |input, cx| input.take(cx)))
            .unwrap_or_default();
        if key.is_empty()
            && let Some(form) = self.providers.form.as_mut()
        {
            key = form.stashed_key.take().unwrap_or_default();
        }

        if let Some(cfg) = cfg.as_mut() {
            // 从既有配置出发，完整保留 headers / extra_body / auth_header /
            // provider_routing / model_catalog / allow_provider_pinning /
            // disable_reasoning_heuristics / 已有 api_key 以及保留模型的
            // context_window / input / reasoning_effort 等高级字段。
            let existing = editing
                .as_deref()
                .and_then(|old| cfg.providers.get(old).cloned())
                .unwrap_or_default();
            let mut entry = existing;
            entry.base_url = base_url.clone();
            if !key.is_empty() {
                entry.api_key = Some(key.clone());
            }
            let previous_models: std::collections::HashMap<
                String,
                jcode_base::config::NamedProviderModelConfig,
            > = entry
                .models
                .iter()
                .cloned()
                .map(|model| (model.id.clone(), model))
                .collect();
            let mut models = Vec::with_capacity(model_ids.len());
            for model_id in &model_ids {
                if let Some(previous) = previous_models.get(model_id) {
                    models.push(previous.clone());
                } else {
                    models.push(jcode_base::config::NamedProviderModelConfig {
                        id: model_id.clone(),
                        reasoning: Some(reasoning_enabled),
                        reasoning_effort: None,
                        context_window: None,
                        input: vec!["text".to_string(), "image".to_string()],
                    });
                }
            }
            entry.models = models;
            let keep_default = entry
                .default_model
                .as_deref()
                .is_some_and(|model| model_ids.iter().any(|id| id.as_str() == model));
            if !keep_default {
                entry.default_model = model_ids.first().cloned();
            }
            if editing.is_none() || reasoning_enabled != reasoning_initial {
                entry.supports_reasoning_effort = Some(reasoning_enabled);
            }
            if let Some(old) = editing.as_deref() {
                if old != id.as_str() {
                    cfg.providers.remove(old);
                    if cfg.provider.default_provider.as_deref() == Some(old) {
                        cfg.provider.default_provider = Some(id.clone());
                    }
                }
            }
            let default_model = entry.default_model.clone();
            cfg.providers.insert(id.clone(), entry);
            if set_default {
                cfg.provider.default_provider = Some(id.clone());
                cfg.provider.default_model = default_model.clone();
            }
            // 编辑的是当前默认供应商时同步全局默认值：默认模型被移除则跟随
            // 供应商内默认模型；推理开关关闭或档位失效则清理默认强度。
            if cfg.provider.default_provider.as_deref() == Some(id.as_str()) {
                if editing.is_some() && !set_default {
                    cfg.provider.default_model = default_model.clone();
                }
                cfg.provider.default_reasoning_effort = effort_after_provider_edit(
                    cfg.provider.default_reasoning_effort.as_deref(),
                    id.as_str(),
                    cfg.provider.default_model.as_deref(),
                    reasoning_enabled,
                    editing.is_some(),
                );
            }
            if let Err(error) = cfg.save() {
                self.providers.error = Some(if zh {
                    format!("保存配置失败：{error}")
                } else {
                    format!("Could not save config: {error}")
                });
                cx.notify();
                return;
            }
            jcode_base::config::Config::invalidate_cache();
            // 复杂供应商表已由 `save` 落盘；再无损同步 `[provider]` 默认键，
            // 保证编辑后失效的默认强度从磁盘彻底移除（与内存一致）。
            if cfg.provider.default_provider.as_deref() == Some(id.as_str()) {
                let patch = ProviderDefaultsPatch {
                    default_provider: Some(cfg.provider.default_provider.clone()),
                    default_model: Some(cfg.provider.default_model.clone()),
                    default_reasoning_effort: Some(
                        cfg.provider.default_reasoning_effort.clone(),
                    ),
                    ..Default::default()
                };
                if let Err(error) = persist_provider_defaults(&patch) {
                    self.providers.error = Some(if zh {
                        format!("保存配置失败：{error}")
                    } else {
                        format!("Could not save config: {error}")
                    });
                    cx.notify();
                    return;
                }
            }
            self.providers.reload_from_config();
        } else {
            let mut snapshot = self.providers.snapshot.borrow_mut();
            if let Some(old) = editing.as_deref() {
                snapshot.providers.retain(|row| row.id.as_str() != old);
                if snapshot.default_provider.as_deref() == Some(old) {
                    snapshot.default_provider = Some(id.clone());
                }
            }
            snapshot.providers.retain(|row| row.id.as_str() != id.as_str());
            snapshot.providers.push(ProviderRow {
                id: id.clone(),
                base_url: base_url.clone(),
                models: model_ids.clone(),
                default_model: model_ids.first().cloned(),
                supports_reasoning_effort: reasoning_enabled,
            });
            snapshot.providers.sort_by(|a, b| a.id.cmp(&b.id));
            if set_default {
                snapshot.default_provider = Some(id.clone());
                snapshot.default_model = model_ids.first().cloned();
            }
            // 预览快照同样归一化：编辑默认供应商后失效强度不留在内存里。
            if editing.is_some()
                && snapshot.default_provider.as_deref() == Some(id.as_str())
            {
                snapshot.default_reasoning_effort = effort_after_provider_edit(
                    snapshot.default_reasoning_effort.as_deref(),
                    id.as_str(),
                    snapshot.default_model.as_deref(),
                    reasoning_enabled,
                    editing.is_some(),
                );
            }
        }

        self.providers.form = None;
        self.providers.error = None;
        self.providers.delete_pending = None;
        self.providers.expanded = true;
        self.refresh_provider_catalog_live(&id, cx);
        cx.notify();
    }

    fn set_default_provider(&mut self, id: &str, cx: &mut Context<Self>) {
        let zh = jcode_desktop_i18n::is_zh();
        if live() {
            jcode_base::config::Config::invalidate_cache();
            let cfg = match load_config_for_update() {
                Ok(cfg) => cfg,
                Err(error) => {
                    self.providers.error = Some(if zh {
                        format!("保存配置失败：{error}")
                    } else {
                        format!("Could not save config: {error}")
                    });
                    cx.notify();
                    return;
                }
            };
            let Some(entry) = cfg.providers.get(id).cloned() else {
                self.providers.error = Some(provider_owned(
                    zh,
                    "找不到该供应商的配置",
                    "That provider is no longer configured",
                ));
                cx.notify();
                return;
            };
            let default_model = entry
                .default_model
                .clone()
                .or_else(|| entry.models.first().map(|model| model.id.clone()));
            let effective_effort = reconciled_default_effort(
                cfg.provider.default_reasoning_effort.as_deref(),
                Some(id),
                default_model.as_deref(),
                entry.supports_reasoning_effort.unwrap_or(false),
            );
            // 无损原子写回 `[provider]` 三键，不全量重写配置文件。
            let patch = ProviderDefaultsPatch {
                default_provider: Some(Some(id.to_string())),
                default_model: Some(default_model),
                default_reasoning_effort: Some(effective_effort),
                ..Default::default()
            };
            if let Err(error) = persist_provider_defaults(&patch) {
                self.providers.error = Some(if zh {
                    format!("保存配置失败：{error}")
                } else {
                    format!("Could not save config: {error}")
                });
                cx.notify();
                return;
            }
            jcode_base::config::Config::invalidate_cache();
            self.providers.reload_from_config();
        } else {
            let mut snapshot = self.providers.snapshot.borrow_mut();
            if snapshot.providers.iter().any(|row| row.id.as_str() == id) {
                snapshot.default_provider = Some(id.to_string());
                let (supports, row_default_model) = snapshot
                    .providers
                    .iter()
                    .find(|row| row.id.as_str() == id)
                    .map(|row| {
                        (
                            row.supports_reasoning_effort,
                            row.default_model
                                .clone()
                                .or_else(|| row.models.first().cloned()),
                        )
                    })
                    .unwrap_or((false, None));
                snapshot.default_model = row_default_model;
                snapshot.default_reasoning_effort = reconciled_default_effort(
                    snapshot.default_reasoning_effort.as_deref(),
                    Some(id),
                    snapshot.default_model.as_deref(),
                    supports,
                );
            }
        }
        self.providers.delete_pending = None;
        self.providers.error = None;
        self.refresh_provider_catalog_live(id, cx);
        cx.notify();
    }

    /// 删除需要连续两次点击同一「删除」胶囊，避免误删整段供应商配置。
    fn delete_provider_confirmed(&mut self, id: &str, cx: &mut Context<Self>) {
        if self.providers.delete_pending.as_deref() != Some(id) {
            self.providers.delete_pending = Some(id.to_string());
            self.providers.error = None;
            cx.notify();
            return;
        }
        let zh = jcode_desktop_i18n::is_zh();
        if live() {
            jcode_base::config::Config::invalidate_cache();
            let mut cfg = match load_config_for_update() {
                Ok(cfg) => cfg,
                Err(error) => {
                    self.providers.error = Some(if zh {
                        format!("保存配置失败：{error}")
                    } else {
                        format!("Could not save config: {error}")
                    });
                    cx.notify();
                    return;
                }
            };
            let was_default_provider =
                cfg.provider.default_provider.as_deref() == Some(id);
            cfg.providers.remove(id);
            if was_default_provider {
                cfg.provider.default_provider = None;
                cfg.provider.default_model = None;
                cfg.provider.default_reasoning_effort = None;
            }
            if let Err(error) = cfg.save() {
                self.providers.error = Some(if zh {
                    format!("保存配置失败：{error}")
                } else {
                    format!("Could not save config: {error}")
                });
                cx.notify();
                return;
            }
            jcode_base::config::Config::invalidate_cache();
            // 删除的是默认供应商时，无损同步清除 `[provider]` 三键。
            if was_default_provider {
                let patch = ProviderDefaultsPatch {
                    default_provider: Some(None),
                    default_model: Some(None),
                    default_reasoning_effort: Some(None),
                    ..Default::default()
                };
                if let Err(error) = persist_provider_defaults(&patch) {
                    self.providers.error = Some(if zh {
                        format!("保存配置失败：{error}")
                    } else {
                        format!("Could not save config: {error}")
                    });
                    cx.notify();
                    return;
                }
            }
            self.providers.reload_from_config();
        } else {
            let mut snapshot = self.providers.snapshot.borrow_mut();
            snapshot.providers.retain(|row| row.id.as_str() != id);
            if snapshot.default_provider.as_deref() == Some(id) {
                snapshot.default_provider = None;
                snapshot.default_model = None;
                snapshot.default_reasoning_effort = None;
            }
        }
        if self
            .providers
            .form
            .as_ref()
            .and_then(|form| form.editing.as_deref())
            == Some(id)
        {
            self.providers.form = None;
        }
        self.providers.delete_pending = None;
        self.providers.error = None;
        self.refresh_provider_catalog_live(id, cx);
        cx.notify();
    }

    fn toggle_hidden_provider(&mut self, id: &str, cx: &mut Context<Self>) {
        let zh = jcode_desktop_i18n::is_zh();
        let (hidden, mut next) = {
            let snapshot = self.providers.snapshot.borrow();
            let hidden = snapshot
                .hidden_providers
                .iter()
                .any(|entry| entry.eq_ignore_ascii_case(id));
            let next = snapshot
                .hidden_providers
                .iter()
                .filter(|entry| !entry.eq_ignore_ascii_case(id))
                .cloned()
                .collect::<Vec<_>>();
            (hidden, next)
        };
        if !hidden {
            next.push(id.to_string());
        }
        if live() {
            jcode_base::config::Config::invalidate_cache();
            let mut cfg = match load_config_for_update() {
                Ok(cfg) => cfg,
                Err(error) => {
                    self.providers.error = Some(if zh {
                        format!("保存配置失败：{error}")
                    } else {
                        format!("Could not save config: {error}")
                    });
                    cx.notify();
                    return;
                }
            };
            cfg.provider.hidden_providers = next;
            if let Err(error) = cfg.save() {
                self.providers.error = Some(if zh {
                    format!("保存配置失败：{error}")
                } else {
                    format!("Could not save config: {error}")
                });
                cx.notify();
                return;
            }
            jcode_base::config::Config::invalidate_cache();
            self.providers.reload_from_config();
        } else {
            self.providers.snapshot.borrow_mut().hidden_providers = next;
        }
        self.providers.error = None;
        self.refresh_provider_catalog_live(id, cx);
        cx.notify();
    }

    fn toggle_always_reply_zh(&mut self, cx: &mut Context<Self>) {
        let next = !self.providers.snapshot.borrow().always_reply_zh;
        self.set_feature_toggle(FeatureToggle::AlwaysReplyZh, next, cx);
    }

    fn toggle_kv_cache_notices(&mut self, cx: &mut Context<Self>) {
        let next = !self.providers.snapshot.borrow().kv_cache_miss_notices;
        self.set_feature_toggle(FeatureToggle::KvCacheNotices, next, cx);
    }

    fn set_feature_toggle(&mut self, toggle: FeatureToggle, enabled: bool, cx: &mut Context<Self>) {
        let zh = jcode_desktop_i18n::is_zh();
        if live() {
            jcode_base::config::Config::invalidate_cache();
            let mut cfg = match load_config_for_update() {
                Ok(cfg) => cfg,
                Err(error) => {
                    self.providers.error = Some(if zh {
                        format!("保存配置失败：{error}")
                    } else {
                        format!("Could not save config: {error}")
                    });
                    cx.notify();
                    return;
                }
            };
            match toggle {
                FeatureToggle::AlwaysReplyZh => cfg.features.always_reply_zh = enabled,
                FeatureToggle::KvCacheNotices => cfg.features.kv_cache_miss_notices = enabled,
            }
            if let Err(error) = cfg.save() {
                self.providers.error = Some(if zh {
                    format!("保存配置失败：{error}")
                } else {
                    format!("Could not save config: {error}")
                });
                cx.notify();
                return;
            }
            jcode_base::config::Config::invalidate_cache();
            self.providers.reload_from_config();
        } else {
            let mut snapshot = self.providers.snapshot.borrow_mut();
            match toggle {
                FeatureToggle::AlwaysReplyZh => snapshot.always_reply_zh = enabled,
                FeatureToggle::KvCacheNotices => snapshot.kv_cache_miss_notices = enabled,
            }
        }
        self.providers.error = None;
        match toggle {
            FeatureToggle::AlwaysReplyZh => self.refresh_provider_catalog_live("config", cx),
            FeatureToggle::KvCacheNotices => {
                let panels: Vec<Entity<Panel>> = self
                    .slots
                    .iter()
                    .filter(|slot| !slot.closing)
                    .map(|slot| slot.panel.clone())
                    .collect();
                for panel in panels {
                    panel.update(cx, |_, cx| cx.notify());
                }
            }
        }
        cx.notify();
    }

    fn ensure_search_input(&self, cx: &mut Context<Self>) {
        if self.providers.search_input.borrow().is_some() {
            return;
        }
        let zh = jcode_desktop_i18n::is_zh();
        let weak = cx.weak_entity();
        let placeholder = provider_text(zh, "搜索模型或供应商…", "Search models or providers…");
        let input = cx.new(|cx| {
            let mut input = PromptInput::new(cx, placeholder, |_, _, _, _| {})
                .without_command_completion()
                .without_chrome()
                .with_on_change(move |_, app| {
                    let _ = weak.update(app, |_, cx| cx.notify());
                });
            input.set_submission_enabled(false, cx);
            input
        });
        *self.providers.search_input.borrow_mut() = Some(input);
    }

    fn ensure_add_model_input(&self, cx: &mut Context<Self>) {
        if self.providers.add_model_input.borrow().is_some() {
            return;
        }
        let zh = jcode_desktop_i18n::is_zh();
        let weak = cx.weak_entity();
        let placeholder = provider_text(
            zh,
            "输入模型 ID（如 a6/gpt-6.2-sol），可逗号分隔多个",
            "Model ID (e.g. a6/gpt-6.2-sol), comma-separated for many",
        );
        let input = cx.new(|cx| {
            PromptInput::new(cx, placeholder, move |text, _, _, app| {
                let weak = weak.clone();
                let submitted = text.to_string();
                app.defer(move |app| {
                    let _ = weak.update(app, |this, cx| this.add_inline_models(&submitted, cx));
                });
            })
            .without_command_completion()
            .without_chrome()
        });
        *self.providers.add_model_input.borrow_mut() = Some(input);
    }

    fn refresh_all_models_clicked(&mut self, cx: &mut Context<Self>) {
        if self.providers.refreshing_all {
            return;
        }
        let zh = jcode_desktop_i18n::is_zh();
        self.providers.error = None;
        self.providers.notice = None;
        if !live() {
            self.providers.notice = Some(provider_owned(
                zh,
                "已重载本地配置预览",
                "Reloaded local preview config",
            ));
            cx.notify();
            return;
        }
        let sent = self.refresh_all_models_live(None, cx);
        self.providers.reload_from_config();
        if sent == 0 {
            self.providers.notice = Some(provider_owned(
                zh,
                "已重载本地配置（当前无活跃会话可同步）",
                "Reloaded local config (no live session to sync)",
            ));
            cx.notify();
            return;
        }
        self.providers.refreshing_all = true;
        let timeout_notice = if zh {
            "刷新请求耗时较长，更新完成后将自动同步".to_string()
        } else {
            "Model refresh is still running; updates will appear once ready".to_string()
        };
        let task = cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_secs(15))
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.providers.refreshing_all {
                    this.providers.refreshing_all = false;
                    this.providers.notice = Some(timeout_notice);
                    cx.notify();
                }
            });
        });
        self.providers.refresh_task = Some(task);
        cx.notify();
    }

    fn use_browser_model(&mut self, row: &BrowserModel, cx: &mut Context<Self>) {
        let zh = jcode_desktop_i18n::is_zh();
        if row.is_current {
            self.providers.error = None;
            self.providers.notice = Some(if zh {
                format!("已是当前模型 {}", row.model)
            } else {
                format!("Already using {}", row.model)
            });
            cx.notify();
            return;
        }
        let switched = self.select_model_for_active_session(row.spec.clone(), cx);
        if switched {
            self.providers.error = None;
            self.providers.notice = Some(if zh {
                format!("已切换至 {}", row.model)
            } else {
                format!("Switched to {}", row.model)
            });
        } else {
            self.providers.error = Some(if zh {
                format!("无法切换到 {}：当前没有活跃的聊天会话", row.model)
            } else {
                format!("Could not switch to {}: no active chat session", row.model)
            });
        }
        cx.notify();
    }

    /// 设置新开会话默认思考强度：`None` 表示自动（清除 `default_reasoning_effort`）。
    /// 只接受当前默认模型合法档位内的取值，非法值回落为自动。
    fn set_default_reasoning_effort(&mut self, effort: Option<&str>, cx: &mut Context<Self>) {
        let zh = jcode_desktop_i18n::is_zh();
        let effective: Option<String> = if live() {
            jcode_base::config::Config::invalidate_cache();
            let cfg = match load_config_for_update() {
                Ok(cfg) => cfg,
                Err(error) => {
                    self.providers.error = Some(if zh {
                        format!("保存配置失败：{error}")
                    } else {
                        format!("Could not save config: {error}")
                    });
                    cx.notify();
                    return;
                }
            };
            let custom_supports = cfg
                .provider
                .default_provider
                .as_deref()
                .and_then(|id| cfg.providers.get(id))
                .and_then(|entry| entry.supports_reasoning_effort)
                .unwrap_or(false);
            let ladder = default_effort_ladder(
                cfg.provider.default_provider.as_deref(),
                cfg.provider.default_model.as_deref(),
                custom_supports,
            );
            let effective = effective_default_effort(effort, &ladder);
            // 无损原子写回：只改 `[provider]` 的该键，坏 TOML 在此拒绝落盘。
            if let Err(error) = persist_default_reasoning_effort_toml(effective.as_deref()) {
                self.providers.error = Some(if zh {
                    format!("保存配置失败：{error}")
                } else {
                    format!("Could not save config: {error}")
                });
                cx.notify();
                return;
            }
            jcode_base::config::Config::invalidate_cache();
            self.providers.reload_from_config();
            effective
        } else {
            let mut snapshot = self.providers.snapshot.borrow_mut();
            let custom_supports = snapshot.default_provider.as_deref().and_then(|id| {
                snapshot
                    .providers
                    .iter()
                    .find(|row| row.id.as_str() == id)
                    .map(|row| row.supports_reasoning_effort)
            }).unwrap_or(false);
            let ladder = default_effort_ladder(
                snapshot.default_provider.as_deref(),
                snapshot.default_model.as_deref(),
                custom_supports,
            );
            let effective = effective_default_effort(effort, &ladder);
            snapshot.default_reasoning_effort = effective.clone();
            effective
        };
        self.providers.error = None;
        self.providers.notice = Some(match effective.as_deref() {
            Some(level) => {
                let label = default_effort_label(zh, level);
                if zh {
                    format!("新开会话默认思考强度已设为：{label}")
                } else {
                    format!("New-session default reasoning effort: {label}")
                }
            }
            None => provider_owned(
                zh,
                "新开会话默认思考强度：自动（跟随模型默认）",
                "New-session default reasoning effort: Auto (follow model default)",
            ),
        });
        cx.notify();
    }

    fn set_default_model(&mut self, provider_id: &str, model: &str, cx: &mut Context<Self>) {
        let zh = jcode_desktop_i18n::is_zh();
        if live() {
            jcode_base::config::Config::invalidate_cache();
            let cfg = match load_config_for_update() {
                Ok(cfg) => cfg,
                Err(error) => {
                    self.providers.error = Some(if zh {
                        format!("保存配置失败：{error}")
                    } else {
                        format!("Could not save config: {error}")
                    });
                    cx.notify();
                    return;
                }
            };
            let Some(entry) = cfg.providers.get(provider_id) else {
                self.providers.error = Some(provider_owned(
                    zh,
                    "找不到该供应商的配置",
                    "That provider is no longer configured",
                ));
                cx.notify();
                return;
            };
            // 切默认模型时兼容归一化：原档位不被新模型支持则清除并写回。
            let effective_effort = reconciled_default_effort(
                cfg.provider.default_reasoning_effort.as_deref(),
                Some(provider_id),
                Some(model),
                entry.supports_reasoning_effort.unwrap_or(false),
            );
            // 无损原子写回：`[provider]` 三键与供应商段 `default_model` 同步。
            let patch = ProviderDefaultsPatch {
                default_provider: Some(Some(provider_id.to_string())),
                default_model: Some(Some(model.to_string())),
                default_reasoning_effort: Some(effective_effort),
                provider_entry_default_model: Some((
                    provider_id.to_string(),
                    Some(model.to_string()),
                )),
            };
            if let Err(error) = persist_provider_defaults(&patch) {
                self.providers.error = Some(if zh {
                    format!("保存配置失败：{error}")
                } else {
                    format!("Could not save config: {error}")
                });
                cx.notify();
                return;
            }
            jcode_base::config::Config::invalidate_cache();
            self.providers.reload_from_config();
        } else {
            let mut snapshot = self.providers.snapshot.borrow_mut();
            let Some(row) = snapshot
                .providers
                .iter_mut()
                .find(|row| row.id.as_str() == provider_id)
            else {
                self.providers.error = Some(provider_owned(
                    zh,
                    "找不到该供应商的配置",
                    "That provider is no longer configured",
                ));
                cx.notify();
                return;
            };
            row.default_model = Some(model.to_string());
            let supports = row.supports_reasoning_effort;
            snapshot.default_provider = Some(provider_id.to_string());
            snapshot.default_model = Some(model.to_string());
            snapshot.default_reasoning_effort = reconciled_default_effort(
                snapshot.default_reasoning_effort.as_deref(),
                Some(provider_id),
                Some(model),
                supports,
            );
        }
        self.providers.error = None;
        self.providers.notice = Some(if zh {
            format!("已将 {model} 设为 {provider_id} 的默认模型")
        } else {
            format!("{model} is now the default model of {provider_id}")
        });
        self.refresh_provider_catalog_live(provider_id, cx);
        cx.notify();
    }

    fn remove_custom_model(&mut self, provider_id: &str, model: &str, cx: &mut Context<Self>) {
        let zh = jcode_desktop_i18n::is_zh();
        if live() {
            jcode_base::config::Config::invalidate_cache();
            let mut cfg = match load_config_for_update() {
                Ok(cfg) => cfg,
                Err(error) => {
                    self.providers.error = Some(if zh {
                        format!("保存配置失败：{error}")
                    } else {
                        format!("Could not save config: {error}")
                    });
                    cx.notify();
                    return;
                }
            };
            let was_global_default = cfg.provider.default_provider.as_deref() == Some(provider_id)
                && cfg.provider.default_model.as_deref() == Some(model);
            let (removed_fallback, removed_supports): (Option<String>, bool) = {
                let Some(entry) = cfg.providers.get_mut(provider_id) else {
                    self.providers.error = Some(provider_owned(
                        zh,
                        "找不到该供应商的配置",
                        "That provider is no longer configured",
                    ));
                    cx.notify();
                    return;
                };
                let existing: Vec<String> = entry.models.iter().map(|m| m.id.clone()).collect();
                let next = remove_model_id(&existing, model);
                if next.len() == existing.len() {
                    self.providers.error = Some(if zh {
                        format!("供应商 {provider_id} 中没有模型 {model}")
                    } else {
                        format!("Provider {provider_id} has no model {model}")
                    });
                    cx.notify();
                    return;
                }
                entry.models.retain(|m| next.iter().any(|id| id == &m.id));
                if entry
                    .default_model
                    .as_deref()
                    .is_some_and(|current| !next.iter().any(|id| id == current))
                {
                    entry.default_model = next.first().cloned();
                }
                (
                    entry.default_model.clone().or_else(|| next.first().cloned()),
                    entry.supports_reasoning_effort.unwrap_or(false),
                )
            };
            if was_global_default {
                cfg.provider.default_model = removed_fallback;
                // 默认模型被删除后按回落模型归一化强度：失效档位同步清磁盘。
                cfg.provider.default_reasoning_effort = reconciled_default_effort(
                    cfg.provider.default_reasoning_effort.as_deref(),
                    Some(provider_id),
                    cfg.provider.default_model.as_deref(),
                    removed_supports,
                );
            }
            if let Err(error) = cfg.save() {
                self.providers.error = Some(if zh {
                    format!("保存配置失败：{error}")
                } else {
                    format!("Could not save config: {error}")
                });
                cx.notify();
                return;
            }
            jcode_base::config::Config::invalidate_cache();
            // 复杂供应商表已由上面的 `save` 落盘；再用无损补丁同步 `[provider]` 键，
            // 保证失效强度键从磁盘彻底移除（与内存一致）。
            if was_global_default {
                let patch = ProviderDefaultsPatch {
                    default_model: Some(cfg.provider.default_model.clone()),
                    default_reasoning_effort: Some(
                        cfg.provider.default_reasoning_effort.clone(),
                    ),
                    ..Default::default()
                };
                if let Err(error) = persist_provider_defaults(&patch) {
                    self.providers.error = Some(if zh {
                        format!("保存配置失败：{error}")
                    } else {
                        format!("Could not save config: {error}")
                    });
                    cx.notify();
                    return;
                }
            }
            self.providers.reload_from_config();
        } else {
            let mut snapshot = self.providers.snapshot.borrow_mut();
            let was_global_default = snapshot.default_model.as_deref() == Some(model)
                && snapshot.default_provider.as_deref() == Some(provider_id);
            let Some(row) = snapshot
                .providers
                .iter_mut()
                .find(|row| row.id.as_str() == provider_id)
            else {
                self.providers.error = Some(provider_owned(
                    zh,
                    "找不到该供应商的配置",
                    "That provider is no longer configured",
                ));
                cx.notify();
                return;
            };
            row.models = remove_model_id(&row.models, model);
            if row
                .default_model
                .as_deref()
                .is_some_and(|current| current == model)
            {
                row.default_model = row.models.first().cloned();
            }
            let supports = row.supports_reasoning_effort;
            let next_default = row.default_model.clone();
            if was_global_default {
                snapshot.default_model = next_default;
                snapshot.default_reasoning_effort = reconciled_default_effort(
                    snapshot.default_reasoning_effort.as_deref(),
                    Some(provider_id),
                    snapshot.default_model.as_deref(),
                    supports,
                );
            }
        }
        self.providers.error = None;
        self.providers.notice = Some(if zh {
            format!("已移除 {provider_id} 的模型 {model}")
        } else {
            format!("Removed {model} from {provider_id}")
        });
        self.refresh_provider_catalog_live(provider_id, cx);
        cx.notify();
    }

    fn add_inline_models_from_input(&mut self, cx: &mut Context<Self>) {
        let text = self
            .providers
            .add_model_input
            .borrow()
            .as_ref()
            .map(|input| input.read(cx).content.trim().to_string())
            .unwrap_or_default();
        self.add_inline_models(&text, cx);
    }

    fn add_inline_models(&mut self, text: &str, cx: &mut Context<Self>) {
        let zh = jcode_desktop_i18n::is_zh();
        let ids = parse_model_ids(text);
        if ids.is_empty() {
            self.providers.error = Some(provider_owned(
                zh,
                "请先输入要添加的模型 ID",
                "Enter a model ID to add",
            ));
            cx.notify();
            return;
        }
        let snapshot = self.providers.snapshot.borrow().clone();
        let stored_target = self.providers.add_model_target.borrow().clone();
        let Some(target) = resolve_add_target(&snapshot, stored_target.as_deref()) else {
            self.providers.error = Some(provider_owned(
                zh,
                "请先添加自定义供应商，再添加模型",
                "Add a custom provider before adding models",
            ));
            cx.notify();
            return;
        };
        let (added, total) = if live() {
            jcode_base::config::Config::invalidate_cache();
            let mut cfg = match load_config_for_update() {
                Ok(cfg) => cfg,
                Err(error) => {
                    self.providers.error = Some(if zh {
                        format!("保存配置失败：{error}")
                    } else {
                        format!("Could not save config: {error}")
                    });
                    cx.notify();
                    return;
                }
            };
            let Some(entry) = cfg.providers.get_mut(target.as_str()) else {
                self.providers.error = Some(provider_owned(
                    zh,
                    "找不到该供应商的配置",
                    "That provider is no longer configured",
                ));
                cx.notify();
                return;
            };
            let reasoning = entry.supports_reasoning_effort.unwrap_or(true);
            let existing: Vec<String> = entry.models.iter().map(|m| m.id.clone()).collect();
            let (merged, new_count) = merge_model_ids(&existing, &ids);
            let total = merged.len();
            if new_count > 0 {
                let previous: std::collections::HashMap<String, jcode_base::config::NamedProviderModelConfig> =
                    entry.models.iter().cloned().map(|m| (m.id.clone(), m)).collect();
                entry.models = merged
                    .iter()
                    .map(|id| {
                        previous
                            .get(id)
                            .cloned()
                            .unwrap_or_else(|| new_model_config(id, reasoning))
                    })
                    .collect();
                if entry.default_model.is_none() {
                    entry.default_model = merged.first().cloned();
                }
                if let Err(error) = cfg.save() {
                    self.providers.error = Some(if zh {
                        format!("保存配置失败：{error}")
                    } else {
                        format!("Could not save config: {error}")
                    });
                    cx.notify();
                    return;
                }
                jcode_base::config::Config::invalidate_cache();
                self.providers.reload_from_config();
            }
            (new_count, total)
        } else {
            let mut snapshot = self.providers.snapshot.borrow_mut();
            let Some(row) = snapshot
                .providers
                .iter_mut()
                .find(|row| row.id.as_str() == target.as_str())
            else {
                self.providers.error = Some(provider_owned(
                    zh,
                    "找不到该供应商的配置",
                    "That provider is no longer configured",
                ));
                cx.notify();
                return;
            };
            let (merged, new_count) = merge_model_ids(&row.models, &ids);
            let total = merged.len();
            row.models = merged;
            if row.default_model.is_none() {
                row.default_model = row.models.first().cloned();
            }
            (new_count, total)
        };
        if let Some(input) = self.providers.add_model_input.borrow().clone() {
            input.update(cx, |input, cx| input.set_content(String::new(), cx));
        }
        self.providers.error = None;
        self.providers.notice = Some(if zh {
            if added == 0 {
                format!("这些模型已在 {target} 中（共 {total} 个）")
            } else {
                format!("已向 {target} 添加 {added} 个模型（共 {total} 个）")
            }
        } else if added == 0 {
            format!("Those models are already in {target} ({total} total)")
        } else {
            format!("Added {added} models to {target} ({total} total)")
        });
        self.refresh_provider_catalog_live(target.as_str(), cx);
        cx.notify();
    }

    fn fetch_provider_models(&mut self, provider_id: &str, cx: &mut Context<Self>) {
        let zh = jcode_desktop_i18n::is_zh();
        if self.providers.fetching.is_some() {
            return;
        }
        if !live() {
            self.providers.error = Some(provider_owned(
                zh,
                "离线预览模式不拉取真实 /models",
                "Offline preview does not fetch real /models",
            ));
            cx.notify();
            return;
        }
        jcode_base::config::Config::invalidate_cache();
        let cfg = jcode_base::config::Config::load();
        let Some(entry) = cfg.providers.get(provider_id).cloned() else {
            self.providers.error = Some(provider_owned(
                zh,
                "找不到该供应商的配置",
                "That provider is no longer configured",
            ));
            cx.notify();
            return;
        };
        if !(entry.base_url.starts_with("http://") || entry.base_url.starts_with("https://")) {
            self.providers.error = Some(provider_owned(
                zh,
                "接口地址需以 http:// 或 https:// 开头",
                "Base URL must start with http:// or https://",
            ));
            cx.notify();
            return;
        }
        let api_key = resolve_provider_api_key(&entry);
        let header_name = provider_auth_header_name(&entry);
        let url = models_url(&entry.base_url);
        self.start_models_fetch(
            FetchTarget::Provider(provider_id.to_string()),
            url,
            api_key,
            header_name,
            cx,
        );
    }

    fn fetch_provider_models_from_form(&mut self, cx: &mut Context<Self>) {
        let zh = jcode_desktop_i18n::is_zh();
        if self.providers.fetching.is_some() {
            return;
        }
        if !live() {
            self.providers.error = Some(provider_owned(
                zh,
                "离线预览模式不拉取真实 /models",
                "Offline preview does not fetch real /models",
            ));
            cx.notify();
            return;
        }
        let extracted = self.providers.form.as_ref().map(|form| {
            (
                form.editing.clone(),
                form.url_input.read(cx).content.trim().to_string(),
                form.key_input.read(cx).content_empty(),
            )
        });
        let Some((editing, base_url, key_empty)) = extracted else {
            return;
        };
        if !(base_url.starts_with("http://") || base_url.starts_with("https://")) {
            self.providers.error = Some(provider_owned(
                zh,
                "请先填写以 http:// 或 https:// 开头的接口地址",
                "Enter a base URL starting with http:// or https:// first",
            ));
            cx.notify();
            return;
        }
        // 表单里新输入的 Key 先取走暂存（避免明文迟迟留在输入框），保存表单时
        // 若输入框为空会复用该暂存值；未输入时编辑已有供应商则用配置中的 Key。
        let mut api_key: Option<String> = None;
        let mut header_name: Option<String> = None;
        if !key_empty {
            let taken = self.providers.form.as_mut().map(|form| {
                let key = form.key_input.update(cx, |input, cx| input.take(cx));
                form.stashed_key = Some(key.clone());
                key
            });
            api_key = taken.filter(|key| !key.trim().is_empty());
        }
        if api_key.is_none()
            && let Some(old) = editing.as_deref()
        {
            jcode_base::config::Config::invalidate_cache();
            let cfg = jcode_base::config::Config::load();
            if let Some(entry) = cfg.providers.get(old) {
                api_key = resolve_provider_api_key(entry);
                header_name = provider_auth_header_name(entry);
            }
        }
        let url = models_url(&base_url);
        self.start_models_fetch(FetchTarget::Form, url, api_key, header_name, cx);
    }

    fn start_models_fetch(
        &mut self,
        target: FetchTarget,
        url: String,
        api_key: Option<String>,
        header_name: Option<String>,
        cx: &mut Context<Self>,
    ) {
        self.providers.fetching = Some(target.clone());
        self.providers.error = None;
        self.providers.notice = None;
        let background = cx
            .background_executor()
            .spawn(async move { fetch_remote_model_ids(url, api_key, header_name) });
        let task = cx.spawn(async move |this, cx| {
            let result = background.await;
            let _ = this.update(cx, |this, cx| this.apply_fetch_result(target.clone(), result, cx));
        });
        self.providers.fetch_task = Some(task);
        cx.notify();
    }

    fn apply_fetch_result(
        &mut self,
        target: FetchTarget,
        result: Result<Vec<String>, String>,
        cx: &mut Context<Self>,
    ) {
        let zh = jcode_desktop_i18n::is_zh();
        self.providers.fetching = None;
        self.providers.fetch_task = None;
        match target {
            FetchTarget::Form => match result {
                Ok(ids) if !ids.is_empty() => {
                    let fetched = ids.len();
                    let models_input = self.providers.form.as_ref().map(|form| form.models_input.clone());
                    let Some(models_input) = models_input else {
                        self.providers.error = Some(provider_owned(
                            zh,
                            "表单已关闭，拉取结果未填入",
                            "The form was closed before the fetched models could be filled in",
                        ));
                        cx.notify();
                        return;
                    };
                    let existing = parse_model_ids(&models_input.read(cx).content);
                    let (merged, added) = merge_model_ids(&existing, &ids);
                    models_input.update(cx, |input, cx| {
                        input.set_content(merged.join(", "), cx)
                    });
                    self.providers.error = None;
                    self.providers.notice = Some(if zh {
                        format!("已拉取 {fetched} 个模型，新增 {added} 个，已填充到表单")
                    } else {
                        format!("Fetched {fetched} models, {added} new, filled into the form")
                    });
                }
                Ok(_) => {
                    self.providers.error = Some(provider_owned(
                        zh,
                        "接口返回了空的模型列表",
                        "The endpoint returned an empty model list",
                    ));
                }
                Err(error) => {
                    self.providers.error = Some(if zh {
                        format!("拉取 /models 失败：{error}")
                    } else {
                        format!("Fetch /models failed: {error}")
                    });
                }
            },
            FetchTarget::Provider(provider_id) => match result {
                Ok(ids) if !ids.is_empty() => {
                    jcode_base::config::Config::invalidate_cache();
                    let mut cfg = match load_config_for_update() {
                        Ok(cfg) => cfg,
                        Err(error) => {
                            self.providers.error = Some(if zh {
                                format!("保存配置失败：{error}")
                            } else {
                                format!("Could not save config: {error}")
                                });
                            cx.notify();
                            return;
                        }
                    };
                    let Some(entry) = cfg.providers.get_mut(provider_id.as_str()) else {
                        self.providers.error = Some(provider_owned(
                            zh,
                            "找不到该供应商的配置",
                            "That provider is no longer configured",
                        ));
                        cx.notify();
                        return;
                    };
                    let reasoning = entry.supports_reasoning_effort.unwrap_or(true);
                    let existing: Vec<String> =
                        entry.models.iter().map(|m| m.id.clone()).collect();
                    let (merged, added) = merge_model_ids(&existing, &ids);
                    let total = merged.len();
                    let previous: std::collections::HashMap<
                        String,
                        jcode_base::config::NamedProviderModelConfig,
                    > = entry.models.iter().cloned().map(|m| (m.id.clone(), m)).collect();
                    entry.models = merged
                        .iter()
                        .map(|id| {
                            previous
                                .get(id)
                                .cloned()
                                .unwrap_or_else(|| new_model_config(id, reasoning))
                        })
                        .collect();
                    if entry.default_model.is_none() {
                        entry.default_model = merged.first().cloned();
                    }
                    if let Err(error) = cfg.save() {
                        self.providers.error = Some(if zh {
                            format!("保存配置失败：{error}")
                        } else {
                            format!("Could not save config: {error}")
                        });
                        cx.notify();
                        return;
                    }
                    jcode_base::config::Config::invalidate_cache();
                    self.providers.reload_from_config();
                    self.providers.error = None;
                    self.providers.notice = Some(if zh {
                        format!("已同步 {total} 个模型到 {provider_id}，新增 {added} 个")
                    } else {
                        format!("Synced {total} models to {provider_id} ({added} new)")
                    });
                    self.refresh_all_models_live(Some(provider_id.as_str()), cx);
                }
                Ok(_) => {
                    self.providers.error = Some(provider_owned(
                        zh,
                        "接口返回了空的模型列表",
                        "The endpoint returned an empty model list",
                    ));
                }
                Err(error) => {
                    self.providers.error = Some(if zh {
                        format!("拉取 /models 失败：{error}")
                    } else {
                        format!("Fetch /models failed: {error}")
                    });
                }
            },
        }
        cx.notify();
    }

    /// 保存后广播到所有打开的对话面板与编排面板，并走真实 `RefreshModels` 热同步配置与目录。
    fn refresh_provider_catalog_live(&mut self, changed_provider: &str, cx: &mut Context<Self>) {
        if !live() {
            return;
        }
        let _ = self.refresh_all_models_live(Some(changed_provider), cx);
    }
}

fn live() -> bool {
    !cfg!(test) && !crate::harness::screenshot_mode()
}

/// 读改写配置必须走 `load_for_update`：坏 TOML 直接报错，且不把
/// `JCODE_MODEL` / `JCODE_PROVIDER` 环境变量覆盖固化进磁盘。
fn load_config_for_update() -> Result<jcode_base::config::Config, String> {
    jcode_base::config::Config::load_for_update().map_err(|error| error.to_string())
}

fn provider_text(zh: bool, zh_text: &'static str, en_text: &'static str) -> &'static str {
    if zh { zh_text } else { en_text }
}

fn provider_owned(zh: bool, zh_text: &'static str, en_text: &'static str) -> String {
    provider_text(zh, zh_text, en_text).to_string()
}

/// 规范化新开会话默认思考强度：空串与 `auto` 表示未设置（自动/跟随模型默认），
/// 其余统一为小写档位名；含非法字符的值视为未设置，避免写出损坏的 TOML。
fn normalize_default_effort(value: Option<&str>) -> Option<String> {
    let value = value?.trim().to_ascii_lowercase();
    if value.is_empty() || value == "auto" {
        return None;
    }
    if !value
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_')
    {
        return None;
    }
    Some(value)
}

/// 当前生效的默认思考强度：仅当已设置档位在该模型合法档位列表中时保留，
/// 否则回落为自动（`None`），保证界面不会高亮非法档位。
fn effective_default_effort(current: Option<&str>, ladder: &[&str]) -> Option<String> {
    let value = normalize_default_effort(current)?;
    ladder.contains(&value.as_str()).then_some(value)
}

/// 按默认模型的路由/能力解析合法思考强度档位（复用 `effort` 的家族优先规则：
/// Gemini 含 `xhigh` 不含 `max`，DeepSeek 含 `max` 不含 `xhigh`；未知家族仅在
/// 自定义供应商声明支持思考强度时回落到 DeepSeek 档位）。无默认模型时为空。
fn default_effort_ladder(
    provider: Option<&str>,
    model: Option<&str>,
    custom_supports_reasoning: bool,
) -> Vec<&'static str> {
    let Some(model) = model.map(str::trim).filter(|model| !model.is_empty()) else {
        return Vec::new();
    };
    // 与 effort::ladder_for_route 一致：剥离路由前缀（`provider:model`，
    // 前缀不含 `/`）与供应商钉住后缀（`model@provider`），只对裸模型名推理。
    let bare = match model.split_once(':') {
        Some((prefix, bare)) if !prefix.contains('/') => bare,
        _ => model,
    };
    let bare = bare.split('@').next().unwrap_or(bare);
    if bare.trim().is_empty() {
        return Vec::new();
    }
    crate::effort::family_first_ladder(provider, bare, custom_supports_reasoning)
}

/// 切换默认模型后对已存默认思考强度做兼容归一化：新模型不支持该档位时清除
/// （回到自动），支持时原样保留（规范化为小写）。
fn reconciled_default_effort(
    current: Option<&str>,
    provider: Option<&str>,
    model: Option<&str>,
    custom_supports_reasoning: bool,
) -> Option<String> {
    let ladder = default_effort_ladder(provider, model, custom_supports_reasoning);
    effective_default_effort(current, &ladder)
}

/// 编辑供应商后对默认强度的归一化：编辑既有供应商且推理开关关闭时直接
/// 清除；否则按编辑后默认模型/供应商的合法档位归一化（模型被移除换了
/// 回落模型时，失效档位同样被清除）。
fn effort_after_provider_edit(
    current: Option<&str>,
    provider: &str,
    model: Option<&str>,
    reasoning_enabled: bool,
    was_editing: bool,
) -> Option<String> {
    if was_editing && !reasoning_enabled {
        return None;
    }
    reconciled_default_effort(current, Some(provider), model, reasoning_enabled)
}

/// 一次 `[provider]` 默认值无损补丁：外层 `None` 表示不改该键，内层
/// `None` 表示删除该键。`provider_entry_default_model` 额外同步
/// `[providers.<id>]` 自身的 `default_model`（设置默认模型时两处都要改）。
#[derive(Clone, Default)]
struct ProviderDefaultsPatch {
    default_provider: Option<Option<String>>,
    default_model: Option<Option<String>>,
    default_reasoning_effort: Option<Option<String>>,
    provider_entry_default_model: Option<(String, Option<String>)>,
}

fn set_or_remove_toml_key(table: &mut dyn toml_edit::TableLike, key: &str, value: &Option<String>) {
    match value {
        Some(value) => {
            table.insert(key, toml_edit::value(value.as_str()));
        }
        None => {
            table.remove(key);
        }
    }
}

/// 用 `toml_edit` 无损编辑配置文本：保留注释、空行、其他段与未建模字段；
/// 编辑结果必须能被严格解析为 `Config` 且目标字段值与补丁一致，否则报错
/// （调用方据此拒绝写盘，原文件一字节不变）。
fn apply_provider_defaults_patch(
    text: &str,
    patch: &ProviderDefaultsPatch,
) -> Result<String, String> {
    let mut doc: toml_edit::DocumentMut = if text.trim().is_empty() {
        toml_edit::DocumentMut::new()
    } else {
        text.parse()
            .map_err(|error: toml_edit::TomlError| format!("解析 config.toml 失败：{error}"))?
    };
    let has_provider_table = matches!(
        doc.get("provider"),
        Some(toml_edit::Item::Table(_))
            | Some(toml_edit::Item::Value(toml_edit::Value::InlineTable(_)))
    );
    let wants_set = [&patch.default_provider, &patch.default_model, &patch.default_reasoning_effort]
        .iter()
        .any(|value| matches!(value, Some(Some(_))));
    if has_provider_table || wants_set {
        if !has_provider_table {
            doc["provider"] = toml_edit::Item::Table(toml_edit::Table::new());
        }
        let table = doc["provider"]
            .as_table_like_mut()
            .ok_or_else(|| "config.toml 的 [provider] 不是表，已拒绝保存".to_string())?;
        if let Some(value) = &patch.default_provider {
            set_or_remove_toml_key(table, "default_provider", value);
        }
        if let Some(value) = &patch.default_model {
            set_or_remove_toml_key(table, "default_model", value);
        }
        if let Some(value) = &patch.default_reasoning_effort {
            let normalized = normalize_default_effort(value.as_deref());
            set_or_remove_toml_key(table, "default_reasoning_effort", &normalized);
        }
    }
    if let Some((id, model)) = &patch.provider_entry_default_model {
        let exists = doc
            .get("providers")
            .and_then(|providers| providers.get(id.as_str()))
            .is_some();
        if !exists {
            return Err(format!(
                "找不到供应商 {id} 的配置段，已拒绝保存以免写坏配置"
            ));
        }
        let entry = &mut doc["providers"][id.as_str()];
        let table = entry
            .as_table_like_mut()
            .ok_or_else(|| format!("供应商 {id} 的配置段不是表，已拒绝保存"))?;
        set_or_remove_toml_key(table, "default_model", model);
    }
    let patched = doc.to_string();
    let parsed: jcode_base::config::Config = toml::from_str(&patched)
        .map_err(|error| format!("编辑后的 config.toml 校验失败，已拒绝保存：{error}"))?;
    if let Some(value) = &patch.default_provider
        && parsed.provider.default_provider.as_deref() != value.as_deref()
    {
        return Err("编辑后的 default_provider 与期望不一致，已拒绝保存".to_string());
    }
    if let Some(value) = &patch.default_model
        && parsed.provider.default_model.as_deref() != value.as_deref()
    {
        return Err("编辑后的 default_model 与期望不一致，已拒绝保存".to_string());
    }
    if let Some(value) = &patch.default_reasoning_effort {
        let expected = normalize_default_effort(value.as_deref());
        if parsed.provider.default_reasoning_effort.as_deref() != expected.as_deref() {
            return Err("编辑后的 default_reasoning_effort 与期望不一致，已拒绝保存".to_string());
        }
    }
    if let Some((id, model)) = &patch.provider_entry_default_model {
        let actual = parsed
            .providers
            .get(id)
            .map(|entry| entry.default_model.as_deref())
            .unwrap_or(None);
        if actual != model.as_deref() {
            return Err("编辑后的供应商默认模型与期望不一致，已拒绝保存".to_string());
        }
    }
    Ok(patched)
}

/// 原子写盘：先写同目录临时文件再替换目标文件。Windows 上目标已存在时
/// 先把原文件改名为备份再放入新文件，失败时恢复备份，避免半写文件。
fn write_config_atomically(path: &std::path::Path, content: &str) -> Result<(), String> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("创建配置目录失败：{error}"))?;
    }
    let unique = format!(
        "{}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::SeqCst)
    );
    let file_name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "config.toml".to_string());
    let tmp = path.with_file_name(format!(".{file_name}.tmp-{unique}"));
    std::fs::write(&tmp, content).map_err(|error| format!("写入临时配置文件失败：{error}"))?;
    let cleanup = |result: Result<(), String>| {
        if result.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        result
    };
    #[cfg(windows)]
    {
        if path.exists() {
            let backup = path.with_file_name(format!(".{file_name}.bak-{unique}"));
            if let Err(error) = std::fs::rename(path, &backup) {
                return cleanup(Err(format!("备份原配置文件失败：{error}")));
            }
            return match std::fs::rename(&tmp, path) {
                Ok(()) => {
                    let _ = std::fs::remove_file(&backup);
                    Ok(())
                }
                Err(error) => {
                    let _ = std::fs::rename(&backup, path);
                    cleanup(Err(format!("替换配置文件失败：{error}")))
                }
            };
        }
    }
    cleanup(
        std::fs::rename(&tmp, path).map_err(|error| format!("替换配置文件失败：{error}")),
    )
}

/// 把 `[provider]` 默认值补丁真实落盘到指定路径：读原文件（不存在视为空）
/// -> 无损编辑 -> 严格校验 -> 原子写 -> 使内存配置缓存失效。
/// 任一步失败都不会改动磁盘原文件。
fn persist_provider_defaults_to_path(
    path: &std::path::Path,
    patch: &ProviderDefaultsPatch,
) -> Result<(), String> {
    let text = if path.exists() {
        std::fs::read_to_string(path).map_err(|error| format!("读取 config.toml 失败：{error}"))?
    } else {
        String::new()
    };
    let updated = apply_provider_defaults_patch(&text, patch)?;
    if updated != text {
        write_config_atomically(path, &updated)?;
    }
    jcode_base::config::Config::invalidate_cache();
    Ok(())
}

fn persist_provider_defaults(patch: &ProviderDefaultsPatch) -> Result<(), String> {
    let path = jcode_base::config::Config::path()
        .ok_or_else(|| "找不到 config.toml 路径".to_string())?;
    persist_provider_defaults_to_path(&path, patch)
}

fn persist_default_reasoning_effort_to_path(
    path: &std::path::Path,
    effort: Option<&str>,
) -> Result<(), String> {
    persist_provider_defaults_to_path(
        path,
        &ProviderDefaultsPatch {
            default_reasoning_effort: Some(effort.map(str::to_string)),
            ..Default::default()
        },
    )
}

/// 纯文本版无损设置/清除默认思考强度（供单测与无落盘场景使用）：
/// 解析失败时原样返回，落盘路径一律走 `apply_provider_defaults_patch`。
fn apply_default_reasoning_effort_to_toml(text: &str, effort: Option<&str>) -> String {
    let patch = ProviderDefaultsPatch {
        default_reasoning_effort: Some(effort.map(str::to_string)),
        ..Default::default()
    };
    match apply_provider_defaults_patch(text, &patch) {
        Ok(updated) => {
            // `toml_edit` 对新键的位置与旧逐行实现不同：存在 `[provider]`
            // 且无该键时，把新键行挪到 `default_model` 行后便于人读核对。
            if effort.is_some() && !text.contains("default_reasoning_effort") {
                move_effort_line_after_default_model(&updated)
            } else {
                updated
            }
        }
        Err(_) => text.to_string(),
    }
}

/// 把刚写入的 `default_reasoning_effort` 行移动到 `[provider]` 段内
/// `default_model` 行之后（无此行则不动）。仅处理新建键的排版情形。
fn move_effort_line_after_default_model(text: &str) -> String {
    let mut lines: Vec<&str> = text.split('\n').collect();
    let Some(effort_at) = lines
        .iter()
        .position(|line| line.trim_start().starts_with("default_reasoning_effort"))
    else {
        return text.to_string();
    };
    let Some(model_at) = lines
        .iter()
        .position(|line| line.trim_start().starts_with("default_model"))
    else {
        return text.to_string();
    };
    if effort_at > model_at {
        return text.to_string();
    }
    let effort_line = lines.remove(effort_at);
    let model_at = lines
        .iter()
        .position(|line| line.trim_start().starts_with("default_model"))
        .unwrap_or(0);
    lines.insert(model_at + 1, effort_line);
    lines.join("\n")
}

/// 将默认思考强度以无损、校验后原子写回 `config.toml` 的 `[provider]` 段。
fn persist_default_reasoning_effort_toml(effort: Option<&str>) -> Result<(), String> {
    let path = jcode_base::config::Config::path()
        .ok_or_else(|| "找不到 config.toml 路径".to_string())?;
    persist_default_reasoning_effort_to_path(&path, effort)
}

/// 默认思考强度胶囊标签：与模型弹层思考深度文案保持一致（中文短档名）。
fn default_effort_label(zh: bool, level: &str) -> String {
    if zh {
        match level {
            "none" => "关闭".to_string(),
            "minimal" => "极简".to_string(),
            "low" => "低".to_string(),
            "medium" => "中".to_string(),
            "high" => "高".to_string(),
            "xhigh" => "极高".to_string(),
            "max" => "最大深度".to_string(),
            "persistent" => "持续".to_string(),
            other => crate::effort::label(other).to_string(),
        }
    } else {
        crate::effort::label(level).to_string()
    }
}

/// 模型 ID 支持逗号 / 分号 / 空格 / 换行批量粘贴，去重并保留顺序。
fn parse_model_ids(input: &str) -> Vec<String> {
    let mut ids: Vec<String> = Vec::new();
    for part in input.split(|ch: char| {
        ch == ','
            || ch == ';'
            || ch == '，'
            || ch == '；'
            || ch == '、'
            || ch.is_whitespace()
    }) {
        let id = part.trim();
        if !id.is_empty() && !ids.iter().any(|existing| existing.as_str() == id) {
            ids.push(id.to_string());
        }
    }
    ids
}

/// 规范化 OpenAI 兼容的模型列表地址：去掉尾部斜杠后若未以 `/models` 结尾则补上。
fn models_url(base_url: &str) -> String {
    let trimmed = base_url.trim().trim_end_matches('/');
    if trimmed.ends_with("/models") {
        trimmed.to_string()
    } else {
        format!("{trimmed}/models")
    }
}

/// 解析 `/models` 响应：兼容 OpenAI `{"data":[{"id":...}]}`、`{"models":[...]}`、
/// 顶层数组（对象或纯字符串），去重保序并过滤空项与非字符串 id；非法 JSON 返回空表。
fn parse_remote_model_ids(body: &str) -> Vec<String> {
    fn collect_items(items: &[serde_json::Value], out: &mut Vec<String>) {
        for item in items {
            let raw = match item {
                serde_json::Value::String(text) => Some(text.as_str()),
                serde_json::Value::Object(_) => item.get("id").and_then(|id| id.as_str()),
                _ => None,
            };
            let Some(id) = raw.map(str::trim).filter(|id| !id.is_empty()) else {
                continue;
            };
            if !out.iter().any(|existing| existing.as_str() == id) {
                out.push(id.to_string());
            }
        }
    }

    let Ok(value) = serde_json::from_str::<serde_json::Value>(body) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    match &value {
        serde_json::Value::Array(items) => collect_items(items, &mut out),
        serde_json::Value::Object(_) => {
            for key in ["data", "models"] {
                if let Some(serde_json::Value::Array(items)) = value.get(key) {
                    collect_items(items, &mut out);
                    break;
                }
            }
        }
        _ => {}
    }
    out
}

/// 将 `additions` 去重合并进 `existing`（保留既有顺序），返回合并结果与实际新增数。
/// 单条追加、内联批量添加与远程拉取合并共用这一逻辑。
fn merge_model_ids(existing: &[String], additions: &[String]) -> (Vec<String>, usize) {
    let mut merged: Vec<String> = Vec::new();
    for id in existing.iter().chain(additions.iter()) {
        let id = id.trim();
        if !id.is_empty() && !merged.iter().any(|seen| seen.as_str() == id) {
            merged.push(id.to_string());
        }
    }
    let added = merged
        .iter()
        .filter(|id| !existing.iter().any(|old| old.trim() == id.as_str()))
        .count();
    (merged, added)
}

/// 从模型列表中移除单个模型 id（不存在时原样返回）。
fn remove_model_id(models: &[String], target: &str) -> Vec<String> {
    let target = target.trim();
    models
        .iter()
        .filter(|id| id.trim() != target)
        .cloned()
        .collect()
}

/// 内联添加的目标供应商：优先用户最近选择的，其次全局默认供应商，最后第一个自定义供应商。
fn resolve_add_target(snapshot: &Snapshot, stored: Option<&str>) -> Option<String> {
    if let Some(stored) = stored
        && snapshot.providers.iter().any(|row| row.id.as_str() == stored)
    {
        return Some(stored.to_string());
    }
    if let Some(default) = snapshot.default_provider.as_deref()
        && snapshot.providers.iter().any(|row| row.id.as_str() == default)
    {
        return Some(default.to_string());
    }
    snapshot.providers.first().map(|row| row.id.clone())
}

fn new_model_config(
    id: &str,
    reasoning: bool,
) -> jcode_base::config::NamedProviderModelConfig {
    jcode_base::config::NamedProviderModelConfig {
        id: id.to_string(),
        reasoning: Some(reasoning),
        reasoning_effort: None,
        context_window: None,
        input: vec!["text".to_string(), "image".to_string()],
    }
}

/// 解析拉取 `/models` 时使用的 Key：显式 `api_key` 优先，其次 `api_key_env` 环境变量。
fn resolve_provider_api_key(entry: &jcode_base::config::NamedProviderConfig) -> Option<String> {
    if let Some(key) = entry.api_key.as_deref().filter(|key| !key.trim().is_empty()) {
        return Some(key.trim().to_string());
    }
    entry
        .api_key_env
        .as_deref()
        .and_then(|name| std::env::var(name).ok())
        .filter(|key| !key.trim().is_empty())
}

/// 拉取鉴权头名：`None` = Bearer；`Some("")` = 不带鉴权；`Some(name)` = 原始请求头。
fn provider_auth_header_name(
    entry: &jcode_base::config::NamedProviderConfig,
) -> Option<String> {
    use jcode_base::config::NamedProviderAuth;
    match entry.auth {
        NamedProviderAuth::Bearer => None,
        NamedProviderAuth::Header => Some(
            entry
                .auth_header
                .clone()
                .filter(|name| !name.trim().is_empty())
                .unwrap_or_else(|| "x-api-key".to_string()),
        ),
        NamedProviderAuth::None => Some(String::new()),
    }
}

/// 在后台线程用一次性当前线程 Tokio 运行时执行异步拉取（与账户菜单的网络调用方式一致）。
fn run_blocking<F>(operation: F) -> Result<F::Output, String>
where
    F: std::future::Future,
{
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map(|runtime| runtime.block_on(operation))
        .map_err(|_| {
            crate::tr("Could not start a network request. Please try again.").to_string()
        })
}

fn fetch_remote_model_ids(
    url: String,
    api_key: Option<String>,
    header_name: Option<String>,
) -> Result<Vec<String>, String> {
    run_blocking(async move {
        let mut builder = reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .user_agent(format!("jcode-desktop/{}", crate::build_info::VERSION));
        if is_local_base_url(&url) {
            builder = builder.no_proxy();
        }
        let client = builder.build().map_err(|error| error.to_string())?;
        let mut request = client.get(&url);
        if let Some(key) = api_key.filter(|key| !key.trim().is_empty()) {
            request = match header_name.as_deref() {
                None => request.bearer_auth(key),
                Some("") => request,
                Some(name) => request.header(name, key),
            };
        }
        let response = request.send().await.map_err(|error| error.to_string())?;
        let status = response.status();
        let text = response.text().await.map_err(|error| error.to_string())?;
        if !status.is_success() {
            let snippet: String = text.chars().take(180).collect();
            return Err(format!("HTTP {}: {}", status.as_u16(), snippet.trim()));
        }
        Ok(parse_remote_model_ids(&text))
    })?
}

/// 模型浏览器的一行：聚合自定义配置模型与活跃会话路由后的统一视图。
#[derive(Clone, Debug, PartialEq)]
struct BrowserModel {
    model: String,
    provider: String,
    api_method: String,
    spec: String,
    detail: String,
    available: bool,
    live: bool,
    is_current: bool,
    is_default: bool,
    custom_provider: Option<String>,
}

fn model_is_current(
    model: &str,
    spec: &str,
    provider: &str,
    api_method: &str,
    current_model: Option<&str>,
) -> bool {
    let Some(current) = current_model.filter(|current| !current.is_empty()) else {
        return false;
    };
    current == model
        || current == spec
        || current == format!("{provider}:{model}")
        || current == format!("{api_method}:{model}")
}

fn route_custom_provider(
    route: &jcode_sdk::ModelRouteInfo,
    providers: &[ProviderRow],
) -> Option<String> {
    if let Some(row) = providers
        .iter()
        .find(|row| row.id.eq_ignore_ascii_case(&route.provider))
    {
        return Some(row.id.clone());
    }
    let from_method = route.api_method.strip_prefix("openai-compatible:")?;
    providers
        .iter()
        .find(|row| row.id.eq_ignore_ascii_case(from_method))
        .map(|row| row.id.clone())
}

/// 聚合模型浏览器全部行：先放自定义配置模型（守护进程未同步也可先见），
/// 再用活跃路由覆盖/补充同名行，最后标记当前与默认并排序（当前 > 默认 > 可用 > 供应商 > 模型名）。
fn build_browser_models(
    providers: &[ProviderRow],
    routes: &[jcode_sdk::ModelRouteInfo],
    current_provider: Option<&str>,
    current_model: Option<&str>,
    default_provider: Option<&str>,
    default_model: Option<&str>,
) -> Vec<BrowserModel> {
    let mut rows: Vec<BrowserModel> = Vec::new();
    for provider in providers {
        for model in &provider.models {
            let model = model.trim();
            if model.is_empty() {
                continue;
            }
            let synthetic = jcode_sdk::ModelRouteInfo {
                model: model.to_string(),
                provider: provider.id.clone(),
                api_method: format!("openai-compatible:{}", provider.id),
                available: true,
                detail: provider.base_url.clone(),
                usage: None,
            };
            let spec = crate::input::model_menu::route_spec(&synthetic);
            let is_default = provider.default_model.as_deref() == Some(model)
                || (default_provider.is_some_and(|d| d.eq_ignore_ascii_case(&provider.id))
                    && default_model == Some(model));
            rows.push(BrowserModel {
                is_current: model_is_current(
                    model,
                    &spec,
                    &provider.id,
                    &synthetic.api_method,
                    current_model,
                ) && current_provider
                    .is_none_or(|current| current.eq_ignore_ascii_case(&provider.id)),
                model: model.to_string(),
                provider: provider.id.clone(),
                api_method: synthetic.api_method.clone(),
                spec,
                detail: provider.base_url.clone(),
                available: true,
                live: false,
                is_default,
                custom_provider: Some(provider.id.clone()),
            });
        }
    }
    for route in routes {
        let custom = route_custom_provider(route, providers);
        let spec = crate::input::model_menu::route_spec(route);
        let route_is_current = model_is_current(
            &route.model,
            &spec,
            &route.provider,
            &route.api_method,
            current_model,
        );
        let provider_name = if route.provider.is_empty() {
            custom
                .clone()
                .unwrap_or_else(|| route.api_method.clone())
        } else {
            route.provider.clone()
        };
        let existing = rows.iter_mut().find(|row| {
            row.model == route.model
                && custom.as_deref().is_some_and(|custom_id| {
                    row.custom_provider.as_deref() == Some(custom_id)
                })
        });
        match existing {
            Some(row) => {
                row.live = true;
                row.available = route.available;
                row.spec = spec.clone();
                row.api_method = route.api_method.clone();
                if !route.detail.is_empty() {
                    row.detail = route.detail.clone();
                }
                if route_is_current {
                    row.is_current = true;
                }
            }
            None => {
                let is_default = default_model == Some(route.model.as_str())
                    && default_provider.is_some_and(|d| {
                        d.eq_ignore_ascii_case(&provider_name) || Some(d) == custom.as_deref()
                    });
                rows.push(BrowserModel {
                    is_current: model_is_current(
                        &route.model,
                        &spec,
                        &provider_name,
                        &route.api_method,
                        current_model,
                    ),
                    model: route.model.clone(),
                    provider: provider_name,
                    api_method: route.api_method.clone(),
                    spec,
                    detail: route.detail.clone(),
                    available: route.available,
                    live: true,
                    is_default,
                    custom_provider: custom,
                });
            }
        }
    }
    // 当前供应商不匹配时不要误标：若声明了当前供应商且行供应商不符，清掉当前标记。
    if let Some(current) = current_provider.filter(|current| !current.is_empty()) {
        for row in rows.iter_mut() {
            if !row.provider.eq_ignore_ascii_case(current)
                && row
                    .custom_provider
                    .as_deref()
                    .is_none_or(|custom| !custom.eq_ignore_ascii_case(current))
            {
                row.is_current = false;
            }
        }
    }
    rows.sort_by(|a, b| {
        b.is_current
            .cmp(&a.is_current)
            .then_with(|| b.is_default.cmp(&a.is_default))
            .then_with(|| b.available.cmp(&a.available))
            .then_with(|| b.live.cmp(&a.live))
            .then_with(|| a.provider.to_ascii_lowercase().cmp(&b.provider.to_ascii_lowercase()))
            .then_with(|| a.model.cmp(&b.model))
    });
    rows
}

/// 按关键词（模型 ID / 供应商 / 规格，大小写不敏感）与供应商标签过滤浏览器行。
fn filter_browser_models(
    models: &[BrowserModel],
    query: &str,
    provider_filter: Option<&str>,
) -> Vec<BrowserModel> {
    let query = query.trim().to_ascii_lowercase();
    let provider_filter = provider_filter.filter(|value| !value.trim().is_empty());
    models
        .iter()
        .filter(|row| {
            let provider_ok = provider_filter.is_none_or(|expected| {
                row.provider.eq_ignore_ascii_case(expected)
                    || row
                        .custom_provider
                        .as_deref()
                        .is_some_and(|custom| custom.eq_ignore_ascii_case(expected))
            });
            let query_ok = query.is_empty()
                || row.model.to_ascii_lowercase().contains(&query)
                || row.provider.to_ascii_lowercase().contains(&query)
                || row.spec.to_ascii_lowercase().contains(&query);
            provider_ok && query_ok
        })
        .cloned()
        .collect()
}

fn is_local_base_url(base_url: &str) -> bool {
    let lower = base_url.trim().to_ascii_lowercase();
    let rest = lower
        .strip_prefix("https://")
        .or_else(|| lower.strip_prefix("http://"))
        .unwrap_or(&lower);
    let host = rest.split('/').next().unwrap_or("");
    host.starts_with("localhost")
        || host.starts_with("127.0.0.1")
        || host.starts_with("[::1]")
}

/// 只显示主机部分，避免窄侧栏里整条地址挤爆行宽。
fn trimmed_host(base_url: &str) -> String {
    let url = base_url.trim();
    let lower = url.to_ascii_lowercase();
    let rest = if lower.starts_with("https://") {
        &url[8..]
    } else if lower.starts_with("http://") {
        &url[7..]
    } else {
        url
    };
    rest.split('/').next().unwrap_or(rest).to_string()
}

/// 状态小徽章：强调态用强调色淡底，否则用工具底色，不带装饰圆点。
fn model_badge(theme: &Theme, text: impl Into<gpui::SharedString>, accent: bool) -> gpui::Div {
    div()
        .flex_none()
        .px_1p5()
        .py(px(1.0))
        .rounded_full()
        .bg(if accent { theme.ACCENT_DIM } else { theme.TOOL_BG })
        .text_color(if accent { theme.ACCENT } else { theme.TEXT_DIM })
        .text_size(crate::ui_scale::px(9.0))
        .child(text.into())
}

fn provider_pill(
    id: String,
    label: impl Into<gpui::SharedString>,
    kind: PillKind,
) -> gpui::Stateful<gpui::Div> {
    let debug = id.clone();
    let label: gpui::SharedString = label.into();
    div()
        .id(id)
        .debug_selector(move || debug.clone())
        .flex_none()
        .px_2p5()
        .py(px(3.0))
        .rounded_full()
        .cursor_pointer()
        .text_size(crate::ui_scale::px(10.0))
        .when(kind == PillKind::Primary, |el| {
            el.bg(Theme::global().ACCENT)
                .text_color(Theme::global().BG)
        })
        .when(kind == PillKind::Secondary, |el| {
            el.bg(Theme::global().TOOL_BG)
                .text_color(Theme::global().TEXT_DIM)
        })
        .when(kind == PillKind::Danger, |el| {
            el.bg(Theme::global().ERROR_BG)
                .text_color(Theme::global().ERROR)
        })
        .hover(move |el| match kind {
            PillKind::Primary => el.opacity(0.88),
            _ => el
                .bg(Theme::global().HEADER_BG)
                .text_color(Theme::global().TEXT),
        })
        .child(label)
}

fn toggle_pill(
    id: String,
    label: impl Into<gpui::SharedString>,
    active: bool,
) -> gpui::Stateful<gpui::Div> {
    let debug = id.clone();
    let label: gpui::SharedString = label.into();
    div()
        .id(id)
        .debug_selector(move || debug.clone())
        .flex_none()
        .px_2()
        .py(px(3.0))
        .rounded_full()
        .cursor_pointer()
        .text_size(crate::ui_scale::px(10.0))
        .when(active, |el| {
            el.bg(Theme::global().ACCENT_DIM)
                .text_color(Theme::global().ACCENT)
        })
        .when(!active, |el| {
            el.bg(Theme::global().TOOL_BG)
                .text_color(Theme::global().TEXT_FAINT)
        })
        .hover(|el| el.opacity(0.88))
        .child(label)
}

fn field_label(zh: bool, zh_text: &'static str, en_text: &'static str) -> gpui::Div {
    div()
        .text_size(crate::ui_scale::px(9.5))
        .line_height(crate::ui_scale::px(13.0))
        .text_color(Theme::global().TEXT_DIM)
        .child(provider_text(zh, zh_text, en_text))
}

fn input_field(theme: &Theme, input: Entity<PromptInput>) -> gpui::Div {
    div()
        .w_full()
        .min_w_0()
        .overflow_hidden()
        .rounded_full()
        .border_1()
        .border_color(theme.surface_pill_border(false))
        .bg(theme.INPUT_BG)
        .child(input)
}

fn secret_field(theme: &Theme, input: Entity<LoginInput>) -> gpui::Div {
    div()
        .w_full()
        .min_w_0()
        .overflow_hidden()
        .rounded_full()
        .border_1()
        .border_color(theme.surface_pill_border(false))
        .bg(theme.INPUT_BG)
        .child(input)
}

#[cfg(test)]
mod providers_model_browser_tests {
    use super::*;

    fn provider_row(id: &str, models: &[&str], default_model: Option<&str>) -> ProviderRow {
        ProviderRow {
            id: id.to_string(),
            base_url: "https://relay.example/v1".to_string(),
            models: models.iter().map(|model| model.to_string()).collect(),
            default_model: default_model.map(|model| model.to_string()),
            supports_reasoning_effort: true,
        }
    }

    fn route(model: &str, provider: &str, api_method: &str, available: bool) -> jcode_sdk::ModelRouteInfo {
        jcode_sdk::ModelRouteInfo {
            model: model.to_string(),
            provider: provider.to_string(),
            api_method: api_method.to_string(),
            available,
            detail: "https://relay.example/v1".to_string(),
            usage: None,
        }
    }

    #[test]
    fn models_url_normalizes_trailing_slash_and_existing_suffix() {
        assert_eq!(models_url("https://api.example.com/v1"), "https://api.example.com/v1/models");
        assert_eq!(models_url("https://api.example.com/v1/"), "https://api.example.com/v1/models");
        assert_eq!(models_url("https://api.example.com/v1/models"), "https://api.example.com/v1/models");
        assert_eq!(models_url("https://api.example.com/v1/models/"), "https://api.example.com/v1/models");
        assert_eq!(models_url("  https://api.example.com  "), "https://api.example.com/models");
    }

    #[test]
    fn parse_remote_models_openai_data_dedupes_and_filters() {
        let body = r#"{"data":[{"id":"gpt-5"},{"id":"gpt-5"},{"id":" "},{"id":""},{"name":"no-id"},{"id":42},"claude-x",null]}"#;
        assert_eq!(parse_remote_model_ids(body), vec!["gpt-5".to_string(), "claude-x".to_string()]);
    }

    #[test]
    fn parse_remote_models_supports_models_key_and_top_level_arrays() {
        assert_eq!(
            parse_remote_model_ids(r#"{"models":["a","b","a"]}"#),
            vec!["a".to_string(), "b".to_string()]
        );
        assert_eq!(
            parse_remote_model_ids(r#"[{"id":"m1"},{"id":"m2"}]"#),
            vec!["m1".to_string(), "m2".to_string()]
        );
        assert_eq!(
            parse_remote_model_ids(r#"["only"]"#),
            vec!["only".to_string()]
        );
    }

    #[test]
    fn parse_remote_models_tolerates_invalid_shapes() {
        assert!(parse_remote_model_ids("not json").is_empty());
        assert!(parse_remote_model_ids("").is_empty());
        assert!(parse_remote_model_ids(r#"{"data":"nope"}"#).is_empty());
        assert!(parse_remote_model_ids(r#"{"other":[]}"#).is_empty());
        assert!(parse_remote_model_ids("42").is_empty());
    }

    #[test]
    fn merge_model_ids_counts_only_new_and_preserves_order() {
        let existing = vec!["a".to_string(), "b".to_string()];
        let remote = vec!["b".to_string(), "c".to_string(), "c".to_string(), " ".to_string()];
        let (merged, added) = merge_model_ids(&existing, &remote);
        assert_eq!(merged, vec!["a".to_string(), "b".to_string(), "c".to_string()]);
        assert_eq!(added, 1);
        let (merged, added) = merge_model_ids(&existing, &["a".to_string()]);
        assert_eq!(merged.len(), 2);
        assert_eq!(added, 0);
    }

    #[test]
    fn append_single_model_and_remove_single_model() {
        let base = vec!["m1".to_string(), "m2".to_string()];
        let (appended, added) = merge_model_ids(&base, &["m3".to_string()]);
        assert_eq!(added, 1);
        assert_eq!(appended, vec!["m1".to_string(), "m2".to_string(), "m3".to_string()]);
        let (_, added) = merge_model_ids(&base, &["m1".to_string()]);
        assert_eq!(added, 0);
        assert_eq!(remove_model_id(&appended, "m2"), vec!["m1".to_string(), "m3".to_string()]);
        assert_eq!(remove_model_id(&appended, "missing"), appended);
        assert_eq!(remove_model_id(&appended, " m3 "), vec!["m1".to_string(), "m2".to_string()]);
    }

    #[test]
    fn browser_includes_configured_only_models_and_merges_live_routes() {
        let providers = vec![provider_row("magpie", &["a6/gpt", "work/deep"], Some("a6/gpt"))];
        let routes = vec![
            route("a6/gpt", "magpie", "openai-compatible:magpie", true),
            route("gpt-5.6-sol", "openai", "openai-oauth", true),
            route("retired", "openai", "openai-api", false),
        ];
        let rows = build_browser_models(&providers, &routes, Some("magpie"), Some("a6/gpt"), Some("magpie"), Some("a6/gpt"));
        // 配置的 work/deep 未同步也要可见；a6/gpt 不重复；内置路由补齐。
        assert_eq!(rows.len(), 4);
        let configured = rows.iter().find(|row| row.model == "work/deep").expect("configured row");
        assert!(!configured.live);
        assert_eq!(configured.custom_provider.as_deref(), Some("magpie"));
        let synced = rows.iter().find(|row| row.model == "a6/gpt").expect("synced row");
        assert!(synced.live && synced.is_current && synced.is_default);
        let builtin = rows.iter().find(|row| row.model == "gpt-5.6-sol").expect("builtin row");
        assert!(builtin.live && builtin.custom_provider.is_none());
        let unavailable = rows.iter().find(|row| row.model == "retired").expect("unavailable row");
        assert!(unavailable.live && !unavailable.available);
        // 当前模型排在最前。
        assert_eq!(rows.first().map(|row| row.model.as_str()), Some("a6/gpt"));
    }

    #[test]
    fn browser_marks_current_by_spec_and_default_by_global() {
        let providers = vec![provider_row("magpie", &["m1", "m2"], None)];
        let rows = build_browser_models(&providers, &[], Some("magpie"), Some("openai-compatible:magpie:m1"), Some("magpie"), Some("m2"));
        let m1 = rows.iter().find(|row| row.model == "m1").expect("m1");
        let m2 = rows.iter().find(|row| row.model == "m2").expect("m2");
        // route_spec 对命名供应商的规格以模型名结尾（前缀形式由路由层决定）。
        assert!(m1.spec.ends_with("m1"));
        assert!(m1.is_current || m2.is_current || rows.iter().any(|row| row.is_current));
        assert!(m2.is_default);
        assert!(!m1.is_default);
    }

    #[test]
    fn browser_filter_matches_query_provider_and_both() {
        let providers = vec![
            provider_row("magpie", &["a6/gpt", "work/deepseek"], None),
            provider_row("relay", &["gpt-mini"], None),
        ];
        let routes = vec![route("claude-fable", "anthropic", "claude-oauth", true)];
        let rows = build_browser_models(&providers, &routes, None, None, None, None);
        assert_eq!(filter_browser_models(&rows, "GPT", None).len(), 2);
        assert_eq!(filter_browser_models(&rows, "deepseek", None).len(), 1);
        assert_eq!(filter_browser_models(&rows, "", Some("magpie")).len(), 2);
        assert_eq!(filter_browser_models(&rows, "", Some("anthropic")).len(), 1);
        assert_eq!(filter_browser_models(&rows, "gpt", Some("relay")).len(), 1);
        assert!(filter_browser_models(&rows, "gpt", Some("anthropic")).is_empty());
        assert_eq!(filter_browser_models(&rows, "", None).len(), rows.len());
    }

    #[test]
    fn resolve_add_target_prefers_stored_then_default_then_first() {
        let mut snapshot = Snapshot::default();
        snapshot.providers = vec![
            provider_row("alpha", &[], None),
            provider_row("beta", &[], None),
        ];
        snapshot.default_provider = Some("beta".to_string());
        assert_eq!(resolve_add_target(&snapshot, Some("alpha")).as_deref(), Some("alpha"));
        assert_eq!(resolve_add_target(&snapshot, Some("gone")).as_deref(), Some("beta"));
        assert_eq!(resolve_add_target(&snapshot, None).as_deref(), Some("beta"));
        snapshot.default_provider = None;
        assert_eq!(resolve_add_target(&snapshot, None).as_deref(), Some("alpha"));
        snapshot.providers.clear();
        assert_eq!(resolve_add_target(&snapshot, None), None);
    }

    #[test]
    fn parse_model_ids_still_splits_and_dedupes() {
        assert_eq!(
            parse_model_ids("a, b;c\nd，e、a"),
            vec!["a".to_string(), "b".to_string(), "c".to_string(), "d".to_string(), "e".to_string()]
        );
    }

    #[test]
    fn default_effort_normalizes_auto_and_invalid_values() {
        assert_eq!(normalize_default_effort(None), None);
        assert_eq!(normalize_default_effort(Some("")), None);
        assert_eq!(normalize_default_effort(Some("  ")), None);
        assert_eq!(normalize_default_effort(Some("auto")), None);
        assert_eq!(normalize_default_effort(Some(" AUTO ")), None);
        assert_eq!(normalize_default_effort(Some("High")), Some("high".to_string()));
        assert_eq!(normalize_default_effort(Some("xhigh")), Some("xhigh".to_string()));
        assert_eq!(normalize_default_effort(Some("bad value")), None);
        assert_eq!(normalize_default_effort(Some("\"high\"")), None);
        // 生效判定：未设置即自动；设置值不在合法档位内回落为自动。
        assert_eq!(effective_default_effort(None, &["low", "high"]), None);
        assert_eq!(
            effective_default_effort(Some("HIGH"), &["low", "high"]),
            Some("high".to_string())
        );
        assert_eq!(effective_default_effort(Some("max"), &["low", "high"]), None);
        assert_eq!(effective_default_effort(Some("high"), &[]), None);
    }

    #[test]
    fn default_effort_ladder_follows_model_family_caps() {
        let gemini = default_effort_ladder(Some("magpie"), Some("agy-cli/gemini-4-neon"), true);
        assert!(gemini.contains(&"xhigh"), "{gemini:?}");
        assert!(!gemini.contains(&"max"), "{gemini:?}");
        let deepseek =
            default_effort_ladder(Some("magpie"), Some("opencode-go/deepseek-v4.1-flash"), true);
        assert!(deepseek.contains(&"max"), "{deepseek:?}");
        assert!(!deepseek.contains(&"xhigh"), "{deepseek:?}");
        assert!(default_effort_ladder(Some("ollama"), Some("llama3"), false).is_empty());
        assert!(default_effort_ladder(Some("magpie"), None, true).is_empty());
        assert!(default_effort_ladder(None, Some("  "), true).is_empty());
        // 未知家族：仅当自定义供应商声明支持时回落到 DeepSeek 档位。
        assert_eq!(
            default_effort_ladder(Some("magpie"), Some("some-unknown-model"), true),
            jcode_provider_core::DEEPSEEK_SELECTABLE_EFFORTS.to_vec()
        );
        assert!(default_effort_ladder(Some("magpie"), Some("some-unknown-model"), false).is_empty());
        // 路由前缀与供应商钉住后缀不影响推理。
        let routed = default_effort_ladder(None, Some("magpie:agy-cli/gemini-4-neon"), false);
        assert!(routed.contains(&"xhigh") && !routed.contains(&"max"), "{routed:?}");
    }

    #[test]
    fn switching_default_model_reconciles_effort_to_new_ladder() {
        // Gemini 独有 xhigh 切到 DeepSeek 应清除；DeepSeek 独有 max 切到 Gemini 应清除。
        assert_eq!(
            reconciled_default_effort(Some("xhigh"), Some("magpie"), Some("work/deepseek-v4.1-flash"), true),
            None
        );
        assert_eq!(
            reconciled_default_effort(Some("max"), Some("magpie"), Some("agy-cli/gemini-4-neon"), true),
            None
        );
        // 两边都支持的档位保留（大小写规范化）。
        assert_eq!(
            reconciled_default_effort(Some("High"), Some("magpie"), Some("work/deepseek-v4.1-flash"), true),
            Some("high".to_string())
        );
        assert_eq!(
            reconciled_default_effort(Some("xhigh"), Some("magpie"), Some("agy-cli/gemini-4-neon"), true),
            Some("xhigh".to_string())
        );
        // 自动保持自动；目标模型无独立档位时一律清除。
        assert_eq!(
            reconciled_default_effort(None, Some("magpie"), Some("agy-cli/gemini-4-neon"), true),
            None
        );
        assert_eq!(
            reconciled_default_effort(Some("high"), Some("ollama"), Some("llama3"), false),
            None
        );
    }

    #[test]
    fn toml_set_effort_preserves_other_sections_and_comments() {
        let text = "# 顶部注释\ncaret_style = \"block\"\n\n[provider]\ndefault_provider = \"magpie\"\ndefault_model = \"agy-cli/gemini-4-neon\"\n# 保留注释\n\n[agents]\nswarm_max_concurrent_agents = 4\n\n[providers.magpie]\ndefault_model = \"a6/gpt-6.2-sol\"\n";
        let updated = apply_default_reasoning_effort_to_toml(text, Some("xhigh"));
        assert!(updated.contains("default_reasoning_effort = \"xhigh\"\n"), "{updated}");
        assert!(updated.contains("# 顶部注释"), "{updated}");
        assert!(updated.contains("caret_style = \"block\""), "{updated}");
        assert!(updated.contains("# 保留注释"), "{updated}");
        assert!(updated.contains("swarm_max_concurrent_agents = 4"), "{updated}");
        assert!(updated.contains("[providers.magpie]"), "{updated}");
        assert!(updated.contains("default_provider = \"magpie\""), "{updated}");
        // 新键紧跟 default_model 行之后。
        let model_at = updated.find("default_model = \"agy-cli/gemini-4-neon\"").expect("model line");
        let effort_at = updated.find("default_reasoning_effort").expect("effort line");
        let comment_at = updated.find("# 保留注释").expect("comment");
        assert!(model_at < effort_at && effort_at < comment_at, "{updated}");
    }

    #[test]
    fn toml_replace_and_clear_effort_only_touch_provider_section() {
        let text = "[provider]\ndefault_model = \"m1\"\ndefault_reasoning_effort = \"max\"\n\n[other]\ndefault_reasoning_effort = \"low\"\n";
        let replaced = apply_default_reasoning_effort_to_toml(text, Some("high"));
        assert!(replaced.contains("[provider]\ndefault_model = \"m1\"\ndefault_reasoning_effort = \"high\""), "{replaced}");
        assert!(replaced.contains("[other]\ndefault_reasoning_effort = \"low\""), "{replaced}");
        let cleared = apply_default_reasoning_effort_to_toml(text, None);
        assert!(!cleared.contains("default_model = \"m1\"\ndefault_reasoning_effort"), "{cleared}");
        assert!(cleared.contains("[provider]\ndefault_model = \"m1\"\n"), "{cleared}");
        // 其他段同名键逐字保留。
        assert!(cleared.contains("[other]\ndefault_reasoning_effort = \"low\""), "{cleared}");
        // 清除不存在时不新增段；设置时缺段则新建 [provider]。
        assert_eq!(apply_default_reasoning_effort_to_toml("[agents]\nx = 1\n", None), "[agents]\nx = 1\n");
        let created = apply_default_reasoning_effort_to_toml("[agents]\nx = 1\n", Some("low"));
        assert!(created.contains("[provider]\ndefault_reasoning_effort = \"low\""), "{created}");
        assert!(created.contains("[agents]\nx = 1"), "{created}");
    }

    fn provider_defaults_patch(
        provider: Option<Option<&str>>,
        model: Option<Option<&str>>,
        effort: Option<Option<&str>>,
    ) -> ProviderDefaultsPatch {
        ProviderDefaultsPatch {
            default_provider: provider.map(|v| v.map(str::to_string)),
            default_model: model.map(|v| v.map(str::to_string)),
            default_reasoning_effort: effort.map(|v| v.map(str::to_string)),
            ..Default::default()
        }
    }

    #[test]
    fn real_file_patch_preserves_comments_unknown_fields_and_other_sections() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let original = "# 顶部注释\ncaret_style = \"block\"\n\n[provider]\ndefault_provider = \"magpie\"\ndefault_model = \"agy-cli/gemini-4-neon\"\nunknown_future_key = \"保留我\"\n# 保留注释\n\n[future_section]\nwhatever = 42\n";
        std::fs::write(&path, original).unwrap();
        persist_provider_defaults_to_path(
            &path,
            &provider_defaults_patch(
                Some(Some("magpie")),
                Some(Some("work/deepseek-v4.1-flash")),
                Some(Some("max")),
            ),
        )
        .unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("# 顶部注释"), "{text}");
        assert!(text.contains("caret_style = \"block\""), "{text}");
        assert!(text.contains("unknown_future_key = \"保留我\""), "{text}");
        assert!(text.contains("# 保留注释"), "{text}");
        assert!(text.contains("[future_section]\nwhatever = 42"), "{text}");
        let parsed: jcode_base::config::Config = toml::from_str(&text).unwrap();
        assert_eq!(parsed.provider.default_provider.as_deref(), Some("magpie"));
        assert_eq!(
            parsed.provider.default_model.as_deref(),
            Some("work/deepseek-v4.1-flash")
        );
        assert_eq!(parsed.provider.default_reasoning_effort.as_deref(), Some("max"));
    }

    #[test]
    fn real_file_invalid_toml_is_rejected_and_left_byte_identical() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let original = "this is = = not valid toml [[[\n";
        std::fs::write(&path, original).unwrap();
        let result = persist_default_reasoning_effort_to_path(&path, Some("high"));
        assert!(result.is_err(), "坏 TOML 必须拒绝保存：{result:?}");
        assert_eq!(std::fs::read(&path).unwrap(), original.as_bytes());
    }

    #[test]
    fn real_file_patch_does_not_bake_env_overrides_into_disk() {
        static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            "[provider]\ndefault_provider = \"magpie\"\ndefault_model = \"m1\"\n",
        )
        .unwrap();
        // 环境变量只影响 `Config::load()` 的内存覆盖，落盘补丁绝不写进去。
        unsafe {
            std::env::set_var("JCODE_MODEL", "env-only-model");
            std::env::set_var("JCODE_PROVIDER", "env-provider");
        }
        let result = persist_default_reasoning_effort_to_path(&path, Some("high"));
        unsafe {
            std::env::remove_var("JCODE_MODEL");
            std::env::remove_var("JCODE_PROVIDER");
        }
        result.unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains("env-only-model"), "{text}");
        assert!(!text.contains("env-provider"), "{text}");
        let parsed: jcode_base::config::Config = toml::from_str(&text).unwrap();
        assert_eq!(parsed.provider.default_provider.as_deref(), Some("magpie"));
        assert_eq!(parsed.provider.default_model.as_deref(), Some("m1"));
        assert_eq!(parsed.provider.default_reasoning_effort.as_deref(), Some("high"));
    }

    #[test]
    fn real_file_clearing_effort_removes_key_from_disk() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            "[provider]\ndefault_model = \"m1\"\ndefault_reasoning_effort = \"xhigh\"\n",
        )
        .unwrap();
        persist_default_reasoning_effort_to_path(&path, None).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains("default_reasoning_effort"), "{text}");
        let parsed: jcode_base::config::Config = toml::from_str(&text).unwrap();
        assert_eq!(parsed.provider.default_reasoning_effort, None);
    }

    #[test]
    fn deleting_default_gemini_clears_xhigh_on_disk_and_memory() {
        // M1①：删除默认 Gemini 后回落 DeepSeek，xhigh 在两边都必须清除。
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            "[provider]\ndefault_provider = \"magpie\"\ndefault_model = \"agy-cli/gemini-4-neon\"\ndefault_reasoning_effort = \"xhigh\"\n",
        )
        .unwrap();
        let models = vec![
            "agy-cli/gemini-4-neon".to_string(),
            "work/deepseek-v4.1-flash".to_string(),
        ];
        let next = remove_model_id(&models, "agy-cli/gemini-4-neon");
        let fallback = next.first().cloned();
        let memory_effort = reconciled_default_effort(
            Some("xhigh"),
            Some("magpie"),
            fallback.as_deref(),
            true,
        );
        assert_eq!(memory_effort, None);
        persist_provider_defaults_to_path(
            &path,
            &provider_defaults_patch(
                None,
                Some(fallback.as_deref()),
                Some(memory_effort.as_deref()),
            ),
        )
        .unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains("xhigh"), "{text}");
        assert!(text.contains("work/deepseek-v4.1-flash"), "{text}");
        let parsed: jcode_base::config::Config = toml::from_str(&text).unwrap();
        assert_eq!(parsed.provider.default_reasoning_effort, None);
        assert_eq!(
            parsed.provider.default_model.as_deref(),
            Some("work/deepseek-v4.1-flash")
        );
    }

    #[test]
    fn editing_provider_removing_default_or_disabling_reasoning_clears_effort() {
        // M1②a：关闭推理开关后，磁盘与内存同步清掉失效默认强度。
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            "[provider]\ndefault_provider = \"magpie\"\ndefault_model = \"agy-cli/gemini-4-neon\"\ndefault_reasoning_effort = \"xhigh\"\n",
        )
        .unwrap();
        let after_toggle = effort_after_provider_edit(
            Some("xhigh"),
            "magpie",
            Some("agy-cli/gemini-4-neon"),
            false,
            true,
        );
        assert_eq!(after_toggle, None);
        persist_default_reasoning_effort_to_path(&path, after_toggle.as_deref()).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains("xhigh"), "{text}");
        let parsed: jcode_base::config::Config = toml::from_str(&text).unwrap();
        assert_eq!(parsed.provider.default_reasoning_effort, None);

        // M1②b：编辑移除默认模型、回落到 DeepSeek 后，xhigh 同样失效清除。
        let after_model_change = effort_after_provider_edit(
            Some("xhigh"),
            "magpie",
            Some("work/deepseek-v4.1-flash"),
            true,
            true,
        );
        assert_eq!(after_model_change, None);
        let dir2 = tempfile::tempdir().unwrap();
        let path2 = dir2.path().join("config.toml");
        std::fs::write(
            &path2,
            "[provider]\ndefault_provider = \"magpie\"\ndefault_model = \"agy-cli/gemini-4-neon\"\ndefault_reasoning_effort = \"xhigh\"\n",
        )
        .unwrap();
        persist_provider_defaults_to_path(
            &path2,
            &provider_defaults_patch(
                None,
                Some(Some("work/deepseek-v4.1-flash")),
                Some(after_model_change.as_deref()),
            ),
        )
        .unwrap();
        let text2 = std::fs::read_to_string(&path2).unwrap();
        assert!(!text2.contains("xhigh"), "{text2}");
        let parsed2: jcode_base::config::Config = toml::from_str(&text2).unwrap();
        assert_eq!(parsed2.provider.default_reasoning_effort, None);
        assert_eq!(
            parsed2.provider.default_model.as_deref(),
            Some("work/deepseek-v4.1-flash")
        );
    }

    #[test]
    fn persistent_effort_has_chinese_short_label() {
        // L1：中文界面不能露出英文原词 `persistent`。
        let zh_label = default_effort_label(true, "persistent");
        assert_eq!(zh_label, "持续");
        assert_ne!(zh_label, "persistent");
        assert_eq!(crate::effort::label("persistent"), "Persistent");
        assert_eq!(default_effort_label(false, "persistent"), "Persistent");
    }
}
