//! Orchestration: visual orchestration center plus the live session monitor.
//! Shows global swarm orchestration settings and every live session without
//! exposing conversation content.
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use gpui::{
    App, Context, EntityId, FontWeight, ScrollHandle, Task, WeakEntity, Window, div, prelude::*,
    px,
};

use super::{Item, Panel, SessionOpener};
use crate::harness::{Command, LiveSession, UnfinishedTodo};
use crate::theme::Theme;

pub(crate) const SESSION_ID: &str = "orchestration://sessions";
#[path = "panel_swarm_graph.rs"]
mod graph;
pub(crate) const GRAPH_PREFIX: &str = "graphvis://";
const POLL: Duration = Duration::from_secs(1);
const ALL_PROVIDERS: &str = "__all__";
const MODEL_PICKER_MAX_HEIGHT: f32 = 280.;

/// Snapshot of the active conversation that the orchestration center controls.
#[derive(Clone, Debug, Default)]
pub(crate) struct OrchestrationContext {
    pub has_live_chat: bool,
    pub main_session_id: Option<String>,
    pub model: Option<String>,
    pub provider: Option<String>,
    pub reasoning_effort: Option<String>,
    pub supports_swarm_effort: bool,
    pub is_acp_managed: bool,
    pub available_models: Vec<String>,
    pub model_routes: Vec<OrchestrationModelOption>,
}

/// One selectable main-model route for the in-place orchestration picker.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct OrchestrationModelOption {
    pub spec: String,
    pub model: String,
    pub provider: String,
    pub supports_swarm: bool,
    pub is_acp: bool,
}

/// Workspace callbacks used by the orchestration center. Every callback keeps
/// only a weak workspace handle so the panel never extends its lifetime.
#[derive(Clone)]
pub(crate) struct OrchestrationHost {
    pub snapshot: Arc<dyn Fn(gpui::EntityId, &App) -> OrchestrationContext>,
    pub select_main_model: Arc<dyn Fn(String, &mut App)>,
    pub toggle_swarm: Arc<dyn Fn(&mut App) -> bool>,
    /// Cancel every active swarm/session turn via the bridge without killing the host.
    pub stop_all_swarm_workers: Arc<dyn Fn(Vec<String>, &mut App) -> usize>,
    pub open_graphvis: Arc<dyn Fn(&mut Window, &mut App)>,
    pub open_swarm_prompt: Arc<dyn Fn(&mut Window, &mut App)>,
    /// Reload every live session's model catalog through the workspace.
    pub refresh_models: Arc<dyn Fn(&mut App)>,
}

/// One user-configured workflow role ([agents.orchestration.roles.<name>]).
/// Model and effort stay optional so a role can inherit swarm defaults.
const DISCLOSURE_DOWN_ICON: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24"><path d="M7 9.5h10L12 15.5z" fill="black"/></svg>"#;
const DISCLOSURE_UP_ICON: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24"><path d="M7 14.5h10L12 8.5z" fill="black"/></svg>"#;

fn disclosure_triangle(expanded: bool, color: gpui::Rgba) -> impl IntoElement {
    gpui::svg()
        .data(if expanded {
            DISCLOSURE_UP_ICON
        } else {
            DISCLOSURE_DOWN_ICON
        })
        .size(crate::ui_scale::px(9.5))
        .flex_none()
        .ml(px(2.0))
        .text_color(color)
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct WorkflowRoleState {
    name: String,
    model: Option<String>,
    effort: Option<String>,
    access: String,
    description: Option<String>,
}

/// Global orchestration settings persisted to config.toml.
#[derive(Clone, Debug, PartialEq, Eq)]
struct SwarmConfigState {
    swarm_enabled: bool,
    strict_coordinator: bool,
    isolate_parallel_worktrees: bool,
    auto_review: bool,
    auto_judge: bool,
    audit_ops_commands: bool,
    max_worker_budget_tokens: Option<u64>,
    swarm_model: Option<String>,
    swarm_effort: String,
    swarm_root_effort: String,
    max_concurrent: usize,
    review_model: Option<String>,
    review_effort: Option<String>,
    judge_model: Option<String>,
    judge_effort: Option<String>,
    workflow_roles: Vec<WorkflowRoleState>,
}

const WORKFLOW_ROLE_ACCESS_OPTIONS: &[&str] = &["read_only", "verify", "ops", "edit"];
const WORKER_BUDGET_OPTIONS: &[Option<u64>] = &[
    Some(1_000_000),
    Some(2_000_000),
    Some(5_000_000),
    None,
];

fn normalize_workflow_role_access(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "ops" | "operator" | "controlled_ops" | "controlled-ops" => "ops".to_string(),
        "read_only" | "readonly" | "read-only" => "read_only".to_string(),
        "verify" | "verify_only" | "verify-only" => "verify".to_string(),
        "edit" | "write" => "edit".to_string(),
        other => other.to_string(),
    }
}

fn load_orchestration_governance_from_toml(source: &str, state: &mut SwarmConfigState) {
    let Ok(doc) = source.parse::<toml_edit::DocumentMut>() else {
        return;
    };
    let Some(orch) = doc
        .get("agents")
        .and_then(|item| item.as_table_like())
        .and_then(|agents| agents.get("orchestration"))
        .and_then(|item| item.as_table_like())
    else {
        return;
    };
    if let Some(value) = orch.get("strict_coordinator").and_then(|i| i.as_bool()) {
        state.strict_coordinator = value;
    }
    if let Some(value) = orch
        .get("isolate_parallel_worktrees")
        .and_then(|i| i.as_bool())
    {
        state.isolate_parallel_worktrees = value;
    }
    if let Some(value) = orch.get("auto_review").and_then(|i| i.as_bool()) {
        state.auto_review = value;
    }
    if let Some(value) = orch.get("auto_judge").and_then(|i| i.as_bool()) {
        state.auto_judge = value;
    }
    if let Some(value) = orch.get("audit_ops_commands").and_then(|i| i.as_bool()) {
        state.audit_ops_commands = value;
    }
    if let Some(value) = orch
        .get("max_worker_budget_tokens")
        .and_then(|i| i.as_integer())
    {
        state.max_worker_budget_tokens = (value > 0).then_some(value as u64);
    }

    if let Some(roles_table) = orch.get("roles").and_then(|i| i.as_table_like()) {
        for role in &mut state.workflow_roles {
            if let Some(raw_access) = roles_table
                .get(&role.name)
                .and_then(|i| i.as_table_like())
                .and_then(|t| t.get("access"))
                .and_then(|i| i.as_str())
            {
                role.access = normalize_workflow_role_access(raw_access);
            }
        }
    }
}

fn patch_orchestration_governance_toml(
    source: &str,
    state: &SwarmConfigState,
) -> anyhow::Result<String> {
    let mut doc = source
        .parse::<toml_edit::DocumentMut>()
        .map_err(|error| anyhow::anyhow!("解析 config.toml 失败：{error}"))?;
    if !doc.contains_key("agents") {
        doc["agents"] = toml_edit::Item::Table(toml_edit::Table::new());
    }
    let agents = doc["agents"]
        .as_table_mut()
        .ok_or_else(|| anyhow::anyhow!("config.toml 的 [agents] 不是表"))?;
    if !agents.contains_key("orchestration") {
        agents["orchestration"] = toml_edit::Item::Table(toml_edit::Table::new());
    }
    let orch = agents["orchestration"]
        .as_table_mut()
        .ok_or_else(|| anyhow::anyhow!("config.toml 的 [agents.orchestration] 不是表"))?;

    orch["strict_coordinator"] = toml_edit::value(state.strict_coordinator);
    orch["isolate_parallel_worktrees"] = toml_edit::value(state.isolate_parallel_worktrees);
    orch["auto_review"] = toml_edit::value(state.auto_review);
    orch["auto_judge"] = toml_edit::value(state.auto_judge);
    orch["audit_ops_commands"] = toml_edit::value(state.audit_ops_commands);
    match state.max_worker_budget_tokens {
        None | Some(0) => {
            // Persist 0 as an explicit "unlimited" sentinel so oiio_defaults
            // does not re-seed the default 2M cap on the next restart.
            orch["max_worker_budget_tokens"] = toml_edit::value(0i64);
        }
        Some(tokens) => {
            orch["max_worker_budget_tokens"] = toml_edit::value(tokens.min(i64::MAX as u64) as i64);
        }
    }

    if !state.workflow_roles.is_empty() {
        if !orch.contains_key("roles") {
            orch["roles"] = toml_edit::Item::Table(toml_edit::Table::new());
        }
        if let Some(roles_table) = orch["roles"].as_table_mut() {
            for role in &state.workflow_roles {
                if !roles_table.contains_key(&role.name) {
                    roles_table[&role.name] = toml_edit::Item::Table(toml_edit::Table::new());
                }
                if let Some(entry) = roles_table[&role.name].as_table_mut() {
                    entry["access"] = toml_edit::value(normalize_workflow_role_access(&role.access));
                }
            }
        }
    }

    let rendered = doc.to_string();
    rendered
        .parse::<toml_edit::DocumentMut>()
        .map_err(|error| anyhow::anyhow!("校验更新后的 config.toml 失败：{error}"))?;
    Ok(rendered)
}

fn write_config_toml_atomically(path: &std::path::Path, content: &str) -> anyhow::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("config.toml");
    let tmp_path = path.with_file_name(format!(".{file_name}.{}.tmp", std::process::id()));
    std::fs::write(&tmp_path, content)?;
    std::fs::rename(&tmp_path, path)?;
    Ok(())
}

impl SwarmConfigState {
    fn fixture() -> Self {
        Self {
            swarm_enabled: true,
            strict_coordinator: true,
            isolate_parallel_worktrees: true,
            auto_review: true,
            auto_judge: false,
            audit_ops_commands: true,
            max_worker_budget_tokens: Some(2_000_000),
            swarm_model: None,
            swarm_effort: "low".into(),
            swarm_root_effort: "high".into(),
            max_concurrent: 4,
            review_model: None,
            review_effort: None,
            judge_model: None,
            judge_effort: None,
            workflow_roles: Vec::new(),
        }
    }

    /// Tests and offline screenshots never read the real ~/.jcode.
    fn load() -> Self {
        if cfg!(test) || crate::harness::screenshot_mode() {
            return Self::fixture();
        }
        let cfg = jcode_base::config::Config::load();
        let mut state = Self {
            swarm_enabled: cfg.features.swarm,
            strict_coordinator: cfg.agents.orchestration.strict_coordinator,
            isolate_parallel_worktrees: cfg.agents.orchestration.isolate_parallel_worktrees,
            auto_review: cfg.agents.orchestration.auto_review,
            auto_judge: cfg.agents.orchestration.auto_judge,
            audit_ops_commands: cfg.agents.orchestration.audit_ops_commands,
            max_worker_budget_tokens: cfg
                .agents
                .orchestration
                .max_worker_budget_tokens
                .filter(|&value| value > 0),
            swarm_model: cfg.agents.swarm_model.clone(),
            swarm_effort: cfg.agents.swarm_effort.clone().unwrap_or_else(|| "low".into()),
            swarm_root_effort: cfg.agents.root_effort_for_swarm().to_string(),
            max_concurrent: cfg.agents.swarm_max_concurrent_agents,
            review_model: cfg.autoreview.model.clone(),
            review_effort: cfg.autoreview.normalized_effort().map(str::to_string),
            judge_model: cfg.autojudge.model.clone(),
            judge_effort: cfg.autojudge.normalized_effort().map(str::to_string),
            workflow_roles: cfg
                .agents
                .orchestration
                .roles
                .iter()
                .map(|(name, role)| WorkflowRoleState {
                    name: name.clone(),
                    model: role.model.clone(),
                    effort: role.effort.clone(),
                    access: normalize_workflow_role_access(role.access.as_str()),
                    description: role.description.clone(),
                })
                .collect(),
        };
        let config_path = crate::config::path();
        if let Ok(source) = std::fs::read_to_string(&config_path) {
            load_orchestration_governance_from_toml(&source, &mut state);
        }
        state
    }

    /// Persist the settings. Tests and screenshots are pure in-memory.
    fn save(&self) -> anyhow::Result<()> {
        if cfg!(test) || crate::harness::screenshot_mode() {
            return Ok(());
        }
        let config_path = crate::config::path();
        let mut cfg = jcode_base::config::Config::load_for_update()?;
        cfg.features.swarm = self.swarm_enabled;
        cfg.agents.orchestration.strict_coordinator = self.strict_coordinator;
        cfg.agents.orchestration.auto_review = self.auto_review;
        cfg.agents.orchestration.auto_judge = self.auto_judge;
        cfg.agents.orchestration.isolate_parallel_worktrees = self.isolate_parallel_worktrees;
        cfg.agents.orchestration.audit_ops_commands = self.audit_ops_commands;
        cfg.agents.orchestration.max_worker_budget_tokens =
            Some(self.max_worker_budget_tokens.unwrap_or(0));
        cfg.agents.swarm_model = self.swarm_model.clone();
        cfg.agents.swarm_root_effort = Some(self.swarm_root_effort.clone());
        cfg.agents.swarm_effort = Some(self.swarm_effort.clone());
        cfg.agents.swarm_max_concurrent_agents = self.max_concurrent;
        cfg.autoreview.model = self.review_model.clone();
        cfg.autoreview.effort = self.review_effort.clone();
        cfg.autojudge.model = self.judge_model.clone();
        cfg.autojudge.effort = self.judge_effort.clone();
        cfg.agents.orchestration.roles = self
            .workflow_roles
            .iter()
            .map(|role| {
                (
                    role.name.clone(),
                    jcode_base::config::OrchestrationRoleConfig {
                        model: role.model.clone(),
                        effort: role.effort.clone(),
                        access: jcode_base::config::OrchestrationRoleAccess::parse(&role.access)
                            .unwrap_or_default(),
                        description: role.description.clone(),
                    },
                )
            })
            .collect();
        cfg.save()?;

        // Losslessly preserve comments, unknown keys, explicit false flags, and the
        // max_worker_budget_tokens = 0 unlimited sentinel across config.toml updates.
        let source = std::fs::read_to_string(&config_path).unwrap_or_default();
        let patched = patch_orchestration_governance_toml(&source, self)?;
        write_config_toml_atomically(&config_path, &patched)?;
        Ok(())
    }

    fn model(&self, role: AgentRole) -> Option<&String> {
        match role {
            AgentRole::Swarm => self.swarm_model.as_ref(),
            AgentRole::Review => self.review_model.as_ref(),
            AgentRole::Judge => self.judge_model.as_ref(),
        }
    }

    fn set_model(&mut self, role: AgentRole, model: Option<String>) {
        let model = model.filter(|value| !value.trim().is_empty());
        match role {
            AgentRole::Swarm => self.swarm_model = model,
            AgentRole::Review => self.review_model = model,
            AgentRole::Judge => self.judge_model = model,
        }
    }

    fn workflow_role(&self, name: &str) -> Option<&WorkflowRoleState> {
        self.workflow_roles.iter().find(|role| role.name == name)
    }

    fn set_workflow_role_model(&mut self, name: &str, model: Option<String>) {
        let model = model.filter(|value| !value.trim().is_empty());
        if let Some(role) = self
            .workflow_roles
            .iter_mut()
            .find(|role| role.name == name)
        {
            role.model = model;
        }
    }

    fn set_workflow_role_effort(&mut self, name: &str, effort: Option<&'static str>) {
        if let Some(role) = self
            .workflow_roles
            .iter_mut()
            .find(|role| role.name == name)
        {
            role.effort = effort.map(str::to_string);
        }
    }

    fn set_workflow_role_access(&mut self, name: &str, access: &str) {
        if let Some(role) = self
            .workflow_roles
            .iter_mut()
            .find(|role| role.name == name)
        {
            role.access = normalize_workflow_role_access(access);
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AgentRole {
    Swarm,
    Review,
    Judge,
}

impl AgentRole {
    fn index(self) -> usize {
        match self {
            AgentRole::Swarm => 0,
            AgentRole::Review => 1,
            AgentRole::Judge => 2,
        }
    }

    fn key(self) -> &'static str {
        match self {
            AgentRole::Swarm => "swarm",
            AgentRole::Review => "review",
            AgentRole::Judge => "judge",
        }
    }

    fn pick_selector(self) -> &'static str {
        match self {
            AgentRole::Swarm => "orchestration-pick-swarm-model",
            AgentRole::Review => "orchestration-pick-review-model",
            AgentRole::Judge => "orchestration-pick-judge-model",
        }
    }

    fn label(self) -> &'static str {
        match self {
            AgentRole::Swarm => crate::tr("Execution subagent model"),
            AgentRole::Review => crate::tr("Review model"),
            AgentRole::Judge => crate::tr("Acceptance model"),
        }
    }
}

#[derive(Clone, Debug)]
struct Notice {
    text: String,
    ok: bool,
}

#[derive(Clone)]
struct Runtime {
    host: Option<OrchestrationHost>,
    config: SwarmConfigState,
    picking_role: Option<AgentRole>,
    picking_workflow_role: Option<String>,
    expanded_workflow_role: Option<String>,
    advanced_models_open: bool,
    show_idle_sessions: bool,
    picking_main_model: bool,
    picker_provider: Option<String>,
    picker_show_all_providers: bool,
    picker_scroll: ScrollHandle,
    notice: Option<Notice>,
    main_notice: Option<Notice>,
    /// A workspace-wide model reload is in flight; the header pill shows it.
    models_refreshing: bool,
    models_refresh_notice: Option<Notice>,
    role_usage_hours: u64,
    role_usage: Vec<jcode_base::role_usage::RoleUsageSummary>,
    swarm_worker_ids: HashSet<String>,
}

impl Default for Runtime {
    fn default() -> Self {
        let initial_hours = 24u64;
        Self {
            host: None,
            config: SwarmConfigState::load(),
            picking_role: None,
            picking_workflow_role: None,
            expanded_workflow_role: None,
            advanced_models_open: false,
            show_idle_sessions: false,
            picking_main_model: false,
            picker_provider: None,
            picker_show_all_providers: false,
            picker_scroll: ScrollHandle::new(),
            notice: None,
            main_notice: None,
            models_refreshing: false,
            models_refresh_notice: None,
            role_usage_hours: initial_hours,
            role_usage: load_role_usage(initial_hours),
            swarm_worker_ids: HashSet::new(),
        }
    }
}

fn load_role_usage(hours: u64) -> Vec<jcode_base::role_usage::RoleUsageSummary> {
    if cfg!(test) || crate::harness::screenshot_mode() {
        return Vec::new();
    }
    jcode_base::role_usage::summarize_recent_hours(hours).unwrap_or_default()
}

fn format_compact_tokens(tokens: u64) -> String {
    if tokens >= 1_000_000 {
        format!("{:.1}M", tokens as f64 / 1_000_000.0)
    } else if tokens >= 1_000 {
        format!("{:.1}k", tokens as f64 / 1_000.0)
    } else {
        tokens.to_string()
    }
}

fn format_cost_nanos(nanos: u64) -> String {
    let dollars = nanos as f64 / 1_000_000_000.0;
    if dollars == 0.0 {
        "$0.00".to_string()
    } else if dollars < 0.01 {
        format!("${dollars:.4}")
    } else {
        format!("${dollars:.2}")
    }
}

fn role_display_name(role: &str) -> &'static str {
    match role.trim().to_ascii_lowercase().as_str() {
        "coordinator" | "conductor" => crate::tr("Coordinator"),
        "builder" => crate::tr("Builder"),
        "reviewer" => crate::tr("Reviewer"),
        "scout" => crate::tr("Scout"),
        "oracle" => crate::tr("Oracle"),
        "judge" => crate::tr("Judge"),
        "operator" | "ops" => {
            if jcode_desktop_i18n::is_zh() {
                "受控运维"
            } else {
                "Operator"
            }
        }
        "single" => crate::tr("Single agent"),
        _ => "",
    }
}

// Panel owns `Option<orchestration::State>` in panel.rs, and the sibling graph
// module builds that state by literal. Keep the extra view runtime keyed by
// the panel's stable entity id instead of widening State's owned fields.
thread_local! {
    static RUNTIMES: RefCell<HashMap<EntityId, Runtime>> = RefCell::new(HashMap::new());
}

fn store_runtime(id: EntityId, runtime: Runtime) {
    RUNTIMES.with(|runtimes| {
        runtimes.borrow_mut().insert(id, runtime);
    });
}

fn load_runtime(id: EntityId) -> Runtime {
    RUNTIMES.with(|runtimes| {
        runtimes
            .borrow()
            .get(&id)
            .cloned()
            .unwrap_or_default()
    })
}

fn update_runtime<R>(id: EntityId, update: impl FnOnce(&mut Runtime) -> R) -> R {
    RUNTIMES.with(|runtimes| {
        let mut runtimes = runtimes.borrow_mut();
        let runtime = runtimes.entry(id).or_insert_with(Runtime::default);
        update(runtime)
    })
}

pub(super) struct State {
    pub(super) sessions: Vec<LiveSession>,
    graph: Option<graph::Graph>,
    loaded: bool,
    scroll: ScrollHandle,
    opener: Option<SessionOpener>,
    _poll: Option<Task<()>>,
}

impl State {
    /// Offline screenshot fixture. Never reads the real ~/.jcode.
    pub(super) fn fixture() -> Self {
        Self {
            sessions: fixture_sessions(),
            graph: None,
            loaded: true,
            scroll: ScrollHandle::new(),
            opener: None,
            _poll: None,
        }
    }
}

impl Panel {
    pub fn new_orchestration(
        opener: SessionOpener,
        host: Option<OrchestrationHost>,
        bridge: crate::harness::Bridge,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut panel = Self::new(
            SESSION_ID.into(),
            Some(crate::tr("Orchestration").into()),
            None,
            bridge,
            cx,
        );
        panel.items.clear();
        let fixture = crate::harness::screenshot_mode();
        // Tests and offline screenshots never read the real ~/.jcode.
        let poll = (!cfg!(test) && !fixture).then(|| {
            cx.spawn(async move |this, cx| {
                let mut tick = 0u32;
                loop {
                    let (sessions, worker_ids) = cx
                        .background_executor()
                        .spawn(async {
                            (
                                crate::harness::live_sessions(),
                                crate::harness::active_swarm_worker_session_ids(),
                            )
                        })
                        .await;
                    if this
                        .update(cx, |panel, cx| {
                            panel.set_live_sessions_and_workers(sessions, worker_ids, cx)
                        })
                        .is_err()
                    {
                        break;
                    }
                    if tick % 5 == 0 {
                        let entity_id = this.entity_id();
                        let hours = load_runtime(entity_id).role_usage_hours;
                        let usage = cx
                            .background_executor()
                            .spawn(async move { load_role_usage(hours) })
                            .await;
                        if this
                            .update(cx, |_panel, cx| {
                                let changed = update_runtime(cx.entity_id(), |runtime| {
                                    if runtime.role_usage_hours == hours
                                        && runtime.role_usage != usage
                                    {
                                        runtime.role_usage = usage;
                                        true
                                    } else {
                                        false
                                    }
                                });
                                if changed {
                                    cx.notify();
                                }
                            })
                            .is_err()
                        {
                            break;
                        }
                    }
                    tick = tick.wrapping_add(1);
                    cx.background_executor().timer(POLL).await;
                }
            })
        });
        panel.orchestration = Some(State {
            sessions: if fixture {
                fixture_sessions()
            } else {
                Vec::new()
            },
            graph: None,
            loaded: fixture,
            scroll: ScrollHandle::new(),
            opener: Some(opener),
            _poll: poll,
        });
        store_runtime(
            cx.entity_id(),
            Runtime {
                host,
                config: SwarmConfigState::load(),
                picking_role: None,
                picking_workflow_role: None,
                expanded_workflow_role: None,
                advanced_models_open: false,
                show_idle_sessions: false,
                picking_main_model: false,
                picker_provider: None,
                picker_show_all_providers: false,
                picker_scroll: ScrollHandle::new(),
                notice: None,
                main_notice: None,
                models_refreshing: false,
                models_refresh_notice: None,
                role_usage_hours: 24,
                role_usage: load_role_usage(24),
                swarm_worker_ids: HashSet::new(),
            },
        );
        panel
    }

    pub(crate) fn orchestration_context(&self, cx: &App) -> OrchestrationContext {
        let is_acp_managed = self.is_acp_managed_agent();
        let supports_swarm_effort = self.supports_swarm_orchestration();
        let hidden = hidden_orchestration_providers();
        let mut seen_specs = std::collections::HashSet::new();
        let mut model_routes: Vec<OrchestrationModelOption> = self
            .input
            .read(cx)
            .available_model_routes()
            .into_iter()
            .filter(|route| {
                !provider_hidden(&route.provider, &hidden)
                    && !provider_hidden(&route.api_method, &hidden)
            })
            .filter_map(|route| {
                let spec = crate::input::model_menu::route_spec(&route);
                if !seen_specs.insert(spec.clone()) {
                    return None;
                }
                let bare = jcode_provider_core::explicit_model_provider_prefix(&route.model)
                    .map_or(route.model.as_str(), |(_, _, bare)| bare)
                    .to_string();
                let is_acp = route.api_method.eq_ignore_ascii_case("acp");
                let supports_swarm = !is_acp
                    && crate::effort::ladder_for_route(
                        Some(&route.provider),
                        Some(&route.api_method),
                        Some(&route.model),
                    )
                    .contains(&"swarm");
                Some(OrchestrationModelOption {
                    spec,
                    model: bare,
                    provider: route.provider,
                    supports_swarm,
                    is_acp,
                })
            })
            .collect();
        if model_routes.is_empty() && !self.available_models.is_empty() {
            let is_acp = is_acp_managed;
            let mut seen = std::collections::HashSet::new();
            for model in &self.available_models {
                if provider_hidden(self.provider.as_deref().unwrap_or_default(), &hidden) {
                    continue;
                }
                let bare = jcode_provider_core::explicit_model_provider_prefix(model)
                    .map_or(model.as_str(), |(_, _, bare)| bare)
                    .to_string();
                if !seen.insert(model.clone()) {
                    continue;
                }
                let supports_swarm = !is_acp
                    && crate::effort::ladder(self.provider.as_deref(), Some(model.as_str()))
                        .contains(&"swarm");
                model_routes.push(OrchestrationModelOption {
                    spec: model.clone(),
                    model: bare,
                    provider: self.provider.clone().unwrap_or_default(),
                    supports_swarm,
                    is_acp,
                });
            }
        }
        model_routes.sort_by(|a, b| {
            b.supports_swarm
                .cmp(&a.supports_swarm)
                .then_with(|| a.provider.cmp(&b.provider))
                .then_with(|| a.model.cmp(&b.model))
        });
        OrchestrationContext {
            has_live_chat: true,
            main_session_id: Some(self.session_id.clone()),
            model: self.model.clone(),
            provider: self.provider.clone(),
            reasoning_effort: self.reasoning_effort.clone(),
            supports_swarm_effort,
            is_acp_managed,
            available_models: self.available_models.clone(),
            model_routes,
        }
    }

    pub(crate) fn select_main_model_from_orchestration(
        &mut self,
        model: String,
        cx: &mut Context<Self>,
    ) {
        if self.is_side_document() || self.preview_state.is_some() {
            return;
        }
        self.close_model_picker(cx);
        self.bridge.send(Command::SetModel {
            session_id: self.session_id.clone(),
            model: model.clone(),
        });
        self.items
            .push(Item::Assistant(if jcode_desktop_i18n::is_zh() {
                format!("正在切换到模型 `{model}`…")
            } else {
                format!("Switching model to `{model}`…")
            }));
        cx.notify();
    }

    pub(crate) fn toggle_swarm_from_orchestration(&mut self, cx: &mut Context<Self>) -> bool {
        self.toggle_swarm_mode(cx)
    }

    /// Reload config.toml when an already-open orchestration panel is focused.
    /// Open pickers stay open (only their provider tab resets to All) so a
    /// model refresh lands in the picker the user is already looking at.
    pub(crate) fn refresh_orchestration(&mut self, cx: &mut Context<Self>) {
        if !cfg!(test) && !crate::harness::screenshot_mode() {
            jcode_base::config::Config::invalidate_cache();
        }
        let config = SwarmConfigState::load();
        if self.can_store_runtime() {
            update_runtime(cx.entity_id(), |runtime| {
                runtime.config = config;
                runtime.picker_provider = None;
                runtime.picker_show_all_providers = false;
                runtime
                    .picker_scroll
                    .set_offset(gpui::point(px(0.), px(0.)));
                runtime.notice = None;
                runtime.main_notice = None;
            });
        }
        cx.notify();
    }

    /// Settle a workspace model refresh on this panel: the header pill clears
    /// its loading state and shows how many models the reload produced.
    pub(crate) fn orchestration_models_refresh_settled(
        &mut self,
        ok: bool,
        model_count: usize,
        message: Option<String>,
        cx: &mut Context<Self>,
    ) {
        if self.can_store_runtime() {
            let text = super::model_popover::models_refresh_feedback_text(
                ok,
                model_count,
                message.as_deref(),
            );
            update_runtime(cx.entity_id(), |runtime| {
                runtime.models_refreshing = false;
                runtime.models_refresh_notice = Some(Notice { text, ok });
            });
        }
        cx.notify();
    }

    pub(crate) fn set_live_sessions(&mut self, sessions: Vec<LiveSession>, cx: &mut Context<Self>) {
        self.set_live_sessions_and_workers(sessions, HashSet::new(), cx);
    }

    pub(crate) fn set_live_sessions_and_workers(
        &mut self,
        sessions: Vec<LiveSession>,
        swarm_worker_ids: HashSet<String>,
        cx: &mut Context<Self>,
    ) {
        let Some(state) = self.orchestration.as_mut() else {
            return;
        };
        let workers_changed = update_runtime(cx.entity_id(), |runtime| {
            if runtime.swarm_worker_ids != swarm_worker_ids {
                runtime.swarm_worker_ids = swarm_worker_ids;
                true
            } else {
                false
            }
        });
        if !state.loaded || state.sessions != sessions || workers_changed {
            state.sessions = sessions;
            state.loaded = true;
            cx.notify();
        }
    }

    fn can_store_runtime(&self) -> bool {
        self.orchestration
            .as_ref()
            .is_some_and(|state| state.opener.is_some())
    }

    fn current_runtime(&self, cx: &Context<Self>) -> Runtime {
        if self.can_store_runtime() {
            load_runtime(cx.entity_id())
        } else {
            Runtime::default()
        }
    }

    fn apply_config_change(
        &mut self,
        cx: &mut Context<Self>,
        change: impl FnOnce(&mut SwarmConfigState),
    ) {
        if self.can_store_runtime() {
            update_runtime(cx.entity_id(), |runtime| {
                change(&mut runtime.config);
                runtime.notice = Some(save_notice(&runtime.config));
            });
        }
        cx.notify();
    }

    fn toggle_swarm_enabled(&mut self, cx: &mut Context<Self>) {
        self.apply_config_change(cx, |config| {
            config.swarm_enabled = !config.swarm_enabled;
        });
    }

    fn toggle_strict_coordinator(&mut self, cx: &mut Context<Self>) {
        self.apply_config_change(cx, |config| {
            config.strict_coordinator = !config.strict_coordinator;
        });
    }

    fn toggle_isolate_parallel_worktrees(&mut self, cx: &mut Context<Self>) {
        self.apply_config_change(cx, |config| {
            config.isolate_parallel_worktrees = !config.isolate_parallel_worktrees;
        });
    }

    fn toggle_auto_review(&mut self, cx: &mut Context<Self>) {
        self.apply_config_change(cx, |config| {
            config.auto_review = !config.auto_review;
        });
    }

    fn toggle_auto_judge(&mut self, cx: &mut Context<Self>) {
        self.apply_config_change(cx, |config| {
            config.auto_judge = !config.auto_judge;
        });
    }

    fn toggle_audit_ops_commands(&mut self, cx: &mut Context<Self>) {
        self.apply_config_change(cx, |config| {
            config.audit_ops_commands = !config.audit_ops_commands;
        });
    }

    fn set_max_worker_budget_tokens(&mut self, tokens: Option<u64>, cx: &mut Context<Self>) {
        self.apply_config_change(cx, move |config| {
            config.max_worker_budget_tokens = tokens;
        });
    }

    fn set_workflow_role_access(&mut self, role_name: String, access: &'static str, cx: &mut Context<Self>) {
        self.apply_config_change(cx, move |config| {
            config.set_workflow_role_access(&role_name, access);
        });
    }

    fn set_role_usage_hours(&mut self, hours: u64, cx: &mut Context<Self>) {
        if self.can_store_runtime() {
            update_runtime(cx.entity_id(), |runtime| {
                runtime.role_usage_hours = hours;
                runtime.role_usage = load_role_usage(hours);
            });
        }
        cx.notify();
    }

    fn set_swarm_effort(&mut self, effort: &'static str, cx: &mut Context<Self>) {
        self.apply_config_change(cx, move |config| {
            config.swarm_effort = effort.to_string();
        });
    }

    fn set_swarm_root_effort(&mut self, effort: &'static str, cx: &mut Context<Self>) {
        self.apply_config_change(cx, move |config| {
            config.swarm_root_effort = effort.to_string();
        });
    }

    fn set_review_effort(&mut self, effort: Option<&'static str>, cx: &mut Context<Self>) {
        self.apply_config_change(cx, move |config| {
            config.review_effort = effort.map(str::to_string);
        });
    }

    fn set_judge_effort(&mut self, effort: Option<&'static str>, cx: &mut Context<Self>) {
        self.apply_config_change(cx, move |config| {
            config.judge_effort = effort.map(str::to_string);
        });
    }

    fn set_max_concurrent(&mut self, max_concurrent: usize, cx: &mut Context<Self>) {
        self.apply_config_change(cx, move |config| {
            config.max_concurrent = max_concurrent;
        });
    }

    fn toggle_role_picker(&mut self, role: AgentRole, cx: &mut Context<Self>) {
        if self.can_store_runtime() {
            update_runtime(cx.entity_id(), |runtime| {
                runtime.picking_role = (runtime.picking_role != Some(role)).then_some(role);
                runtime.picking_workflow_role = None;
                runtime.picking_main_model = false;
                runtime.picker_provider = None;
                runtime.picker_show_all_providers = false;
                runtime
                    .picker_scroll
                    .set_offset(gpui::point(px(0.), px(0.)));
            });
        }
        cx.notify();
    }

    fn toggle_main_model_picker(&mut self, cx: &mut Context<Self>) {
        if self.can_store_runtime() {
            update_runtime(cx.entity_id(), |runtime| {
                runtime.picking_main_model = !runtime.picking_main_model;
                runtime.picking_role = None;
                runtime.picking_workflow_role = None;
                runtime.picker_provider = None;
                runtime.picker_show_all_providers = false;
                runtime
                    .picker_scroll
                    .set_offset(gpui::point(px(0.), px(0.)));
            });
        }
        cx.notify();
    }

    fn set_picker_provider(&mut self, provider: Option<String>, cx: &mut Context<Self>) {
        if self.can_store_runtime() {
            update_runtime(cx.entity_id(), |runtime| {
                runtime.picker_provider = provider;
                runtime
                    .picker_scroll
                    .set_offset(gpui::point(px(0.), px(0.)));
            });
        }
        cx.notify();
    }

    fn toggle_picker_all_providers(&mut self, cx: &mut Context<Self>) {
        if self.can_store_runtime() {
            update_runtime(cx.entity_id(), |runtime| {
                runtime.picker_show_all_providers = !runtime.picker_show_all_providers;
                runtime
                    .picker_scroll
                    .set_offset(gpui::point(px(0.), px(0.)));
            });
        }
        cx.notify();
    }

    fn close_orchestration_pickers(&mut self, cx: &mut Context<Self>) {
        if self.can_store_runtime() {
            update_runtime(cx.entity_id(), |runtime| {
                runtime.picking_role = None;
                runtime.picking_workflow_role = None;
                runtime.picking_main_model = false;
                runtime.picker_provider = None;
                runtime.picker_show_all_providers = false;
                runtime
                    .picker_scroll
                    .set_offset(gpui::point(px(0.), px(0.)));
            });
        }
        cx.notify();
    }

    fn close_orchestration_pickers_if_open(&mut self, cx: &mut Context<Self>) -> bool {
        let open = if self.orchestration.is_some() {
            let runtime = self.current_runtime(cx);
            runtime.picking_role.is_some()
                || runtime.picking_workflow_role.is_some()
                || runtime.picking_main_model
        } else {
            false
        };
        if !open {
            return false;
        }
        self.close_orchestration_pickers(cx);
        true
    }

    fn select_role_model(
        &mut self,
        role: AgentRole,
        model: Option<String>,
        cx: &mut Context<Self>,
    ) {
        if self.can_store_runtime() {
            update_runtime(cx.entity_id(), |runtime| {
                runtime.config.set_model(role, model);
                runtime.picking_role = None;
                runtime.picker_provider = None;
                runtime.picker_show_all_providers = false;
                runtime
                    .picker_scroll
                    .set_offset(gpui::point(px(0.), px(0.)));
                runtime.notice = Some(save_notice(&runtime.config));
            });
        }
        cx.notify();
    }

    fn toggle_workflow_role_picker(&mut self, role_name: String, cx: &mut Context<Self>) {
        if self.can_store_runtime() {
            update_runtime(cx.entity_id(), |runtime| {
                runtime.picking_workflow_role = (runtime.picking_workflow_role.as_deref()
                    != Some(role_name.as_str()))
                    .then_some(role_name);
                runtime.picking_role = None;
                runtime.picking_main_model = false;
                runtime.picker_provider = None;
                runtime.picker_show_all_providers = false;
                runtime
                    .picker_scroll
                    .set_offset(gpui::point(px(0.), px(0.)));
            });
        }
        cx.notify();
    }

    fn toggle_workflow_role_expanded(&mut self, role_name: String, cx: &mut Context<Self>) {
        if self.can_store_runtime() {
            update_runtime(cx.entity_id(), |runtime| {
                let same = runtime.expanded_workflow_role.as_deref() == Some(role_name.as_str());
                runtime.expanded_workflow_role = (!same).then_some(role_name);
                runtime.picking_workflow_role = None;
                runtime.picker_provider = None;
                runtime.picker_show_all_providers = false;
            });
        }
        cx.notify();
    }

    fn toggle_idle_sessions(&mut self, cx: &mut Context<Self>) {
        if self.can_store_runtime() {
            update_runtime(cx.entity_id(), |runtime| {
                runtime.show_idle_sessions = !runtime.show_idle_sessions;
            });
        }
        cx.notify();
    }

    fn toggle_advanced_models(&mut self, cx: &mut Context<Self>) {
        if self.can_store_runtime() {
            update_runtime(cx.entity_id(), |runtime| {
                runtime.advanced_models_open = !runtime.advanced_models_open;
                runtime.picking_role = None;
                runtime.picker_provider = None;
                runtime.picker_show_all_providers = false;
            });
        }
        cx.notify();
    }

    fn select_workflow_role_model(
        &mut self,
        role_name: String,
        model: Option<String>,
        cx: &mut Context<Self>,
    ) {
        if self.can_store_runtime() {
            update_runtime(cx.entity_id(), |runtime| {
                runtime.config.set_workflow_role_model(&role_name, model);
                runtime.picking_workflow_role = None;
                runtime.picker_provider = None;
                runtime.picker_show_all_providers = false;
                runtime
                    .picker_scroll
                    .set_offset(gpui::point(px(0.), px(0.)));
                runtime.notice = Some(save_notice(&runtime.config));
            });
        }
        cx.notify();
    }

    fn set_workflow_role_effort(
        &mut self,
        role_name: String,
        effort: Option<&'static str>,
        cx: &mut Context<Self>,
    ) {
        self.apply_config_change(cx, move |config| {
            config.set_workflow_role_effort(&role_name, effort);
        });
    }

    pub(super) fn render_orchestration(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let state = self.orchestration.as_ref().expect("orchestration state");
        if let Some(graph) = &state.graph {
            return graph.render(state, &self.focus_handle, window, cx);
        }
        let theme = Theme::global();
        let runtime = self.current_runtime(cx);
        let host = runtime.host.clone();
        let context = current_context(host.as_ref(), cx.entity_id(), cx);
        let running = state
            .sessions
            .iter()
            .filter(|s| s.running && !s.session_id.trim().is_empty())
            .count();
        let stop_target_ids = emergency_stop_worker_ids(
            &state.sessions,
            &runtime.swarm_worker_ids,
            context.main_session_id.as_deref(),
        );
        let stop_count = stop_target_ids.len();
        let config = &runtime.config;
        let picking_role = runtime.picking_role;
        let picking_workflow_role = runtime.picking_workflow_role.clone();
        let expanded_workflow_role = runtime.expanded_workflow_role.clone();
        let advanced_models_open = runtime.advanced_models_open;
        let show_idle_sessions = runtime.show_idle_sessions;
        let picking_main_model = runtime.picking_main_model;
        let picker_provider = runtime.picker_provider.clone();
        let picker_show_all_providers = runtime.picker_show_all_providers;
        let models_refreshing = runtime.models_refreshing;
        let models_refresh_notice = runtime.models_refresh_notice.clone();
        let notice = runtime.notice.clone();
        let main_notice = runtime.main_notice.clone();
        let self_id = cx.entity_id();
        let weak_panel = cx.weak_entity();

        let summary = if jcode_desktop_i18n::is_zh() {
            if running == 0 {
                "空闲".to_string()
            } else {
                format!("{running} 个运行中")
            }
        } else if running == 0 {
            "Idle".to_string()
        } else {
            format!("{running} running")
        };

        let graph_action = host.as_ref().map(|host| host.open_graphvis.clone());
        let prompt_action = host.as_ref().map(|host| host.open_swarm_prompt.clone());
        let stop_action = host.as_ref().map(|host| host.stop_all_swarm_workers.clone());
        let emergency_stop = {
            let active = stop_count > 0 && stop_action.is_some();
            let label = if stop_count > 0 {
                if jcode_desktop_i18n::is_zh() {
                    format!("一键急停集群 ({stop_count})")
                } else {
                    format!("Stop cluster ({stop_count})")
                }
            } else if jcode_desktop_i18n::is_zh() {
                "当前无运行中节点".to_string()
            } else {
                "No running nodes".to_string()
            };
            let mut pill = div()
                .id("orchestration-emergency-stop")
                .debug_selector(|| "orchestration-emergency-stop".into())
                .flex_none()
                .px(px(10.))
                .py(px(4.))
                .rounded_full()
                .bg(if active { theme.ERROR_BG } else { theme.PANEL_BG })
                .text_color(if active { theme.ERROR } else { theme.TEXT_FAINT })
                .text_size(crate::ui_scale::px(11.))
                .font_weight(if active {
                    FontWeight::SEMIBOLD
                } else {
                    FontWeight::NORMAL
                })
                .child(label);
            if active {
                let stop_action = stop_action.expect("checked above");
                let weak_panel = weak_panel.clone();
                let stop_target_ids = stop_target_ids.clone();
                pill = pill
                    .cursor_pointer()
                    .hover(|el| el.opacity(0.85))
                    .on_click(move |_event, _window, cx| {
                        let count = stop_action(stop_target_ids.clone(), cx);
                        let notice = Notice {
                            ok: count > 0,
                            text: if jcode_desktop_i18n::is_zh() {
                                if count > 0 {
                                    format!("已向 {count} 个运行中集群节点发送急停取消指令")
                                } else {
                                    "当前没有可急停的运行中集群节点".to_string()
                                }
                            } else if count > 0 {
                                format!("Sent cancel signal to {count} running cluster node(s)")
                            } else {
                                "No running cluster nodes to stop".to_string()
                            },
                        };
                        update_runtime(self_id, |runtime| {
                            runtime.main_notice = Some(notice);
                        });
                        let _ = weak_panel.update(cx, |_, cx| cx.notify());
                        cx.stop_propagation();
                    });
            }
            pill
        };
        let header = div()
            .debug_selector(|| "orchestration-header".into())
            .flex()
            .items_center()
            .justify_between()
            .gap_2()
            .flex_wrap()
            .pb_1()
            .child(
                div()
                    .flex()
                    .items_baseline()
                    .gap_2()
                    .flex_wrap()
                    .child(
                        div()
                            .text_size(crate::ui_scale::px(18.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.TEXT)
                            .child(if jcode_desktop_i18n::is_zh() {
                                "编排中心"
                            } else {
                                "Orchestration"
                            }),
                    )
                    .child(
                        div()
                            .debug_selector(|| "orchestration-summary".into())
                            .text_size(crate::ui_scale::px(11.))
                            .text_color(theme.TEXT_DIM)
                            .child(summary),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .items_end()
                    .gap_1()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .flex_wrap()
                            .child(emergency_stop)
                            .child(header_button(
                                "orchestration-open-graphvis",
                                crate::tr("Swarm graph"),
                                graph_action,
                            ))
                            .child(header_button(
                                "orchestration-open-swarm-prompt",
                                crate::tr("Routing prompt"),
                                prompt_action,
                            ))
                            .child({
                                let mut button = div()
                                    .id("orchestration-refresh-models")
                                    .debug_selector(|| "orchestration-refresh-models".into())
                                    .flex_none()
                                    .px(px(10.))
                                    .py(px(4.))
                                    .rounded_full()
                                    .bg(if models_refreshing {
                                        theme.ACCENT_DIM
                                    } else {
                                        theme.PANEL_BG
                                    })
                                    .text_color(if models_refreshing {
                                        theme.ACCENT
                                    } else {
                                        theme.TEXT_DIM
                                    })
                                    .text_size(crate::ui_scale::px(11.))
                                    .cursor_pointer()
                                    .hover(|el| {
                                        el.bg(Theme::global().ACCENT_DIM)
                                            .text_color(Theme::global().ACCENT)
                                    })
                                    .child(if models_refreshing {
                                        crate::tr("Refreshing…")
                                    } else {
                                        crate::tr("Refresh models")
                                    });
                                if let Some(action) =
                                    host.as_ref().map(|host| host.refresh_models.clone())
                                {
                                    let weak_panel = weak_panel.clone();
                                    button = button.on_click(move |_event, _window, cx| {
                                        let already = update_runtime(self_id, |runtime| {
                                            if runtime.models_refreshing {
                                                true
                                            } else {
                                                runtime.models_refreshing = true;
                                                runtime.models_refresh_notice = None;
                                                false
                                            }
                                        });
                                        if !already {
                                            action(cx);
                                        }
                                        let _ = weak_panel.update(cx, |_, cx| cx.notify());
                                        cx.stop_propagation();
                                    });
                                }
                                button
                            }),
                    )
                    .when(models_refresh_notice.is_some(), |el| {
                        let notice = models_refresh_notice.as_ref().expect("checked above");
                        el.child(
                            div()
                                .debug_selector(|| "orchestration-refresh-notice".into())
                                .text_size(crate::ui_scale::px(10.5))
                                .text_color(if notice.ok { theme.OK } else { theme.ERROR })
                                .child(notice.text.clone()),
                        )
                    }),
            );

        // Card 1: active conversation control.
        let model_label = context
            .model
            .as_deref()
            .map(model_display_name)
            .unwrap_or_else(|| crate::tr("No model selected").to_string());
        let main_pick = div()
            .id("orchestration-pick-main-model")
            .debug_selector(|| "orchestration-pick-main-model".into())
            .flex_none()
            .px(px(10.))
            .py(px(4.))
            .rounded_full()
            .bg(if picking_main_model {
                theme.ACCENT_DIM
            } else {
                theme.ACCENT
            })
            .text_color(if picking_main_model {
                theme.ACCENT
            } else {
                theme.BG
            })
            .text_size(crate::ui_scale::px(11.))
            .font_weight(FontWeight::MEDIUM)
            .cursor_pointer()
            .hover(|el| {
                el.bg(Theme::global().ACCENT_DIM)
                    .text_color(Theme::global().ACCENT)
            })
            .on_click(cx.listener(|this, _event, _window, cx| {
                this.toggle_main_model_picker(cx);
                cx.stop_propagation();
            }))
            .child(crate::tr("Switch main model ▾"));

        let model_row = div()
            .flex()
            .items_center()
            .gap_2()
            .flex_wrap()
            .child(
                div()
                    .flex_none()
                    .text_size(crate::ui_scale::px(11.))
                    .text_color(theme.TEXT_DIM)
                    .child(crate::tr("Main model:")),
            )
            .child(
                div()
                    .flex_none()
                    .max_w(px(220.))
                    .min_w_0()
                    .truncate()
                    .px_2()
                    .py(px(2.5))
                    .rounded_full()
                    .bg(theme.PANEL_BG)
                    .text_size(crate::ui_scale::px(11.))
                    .text_color(theme.TEXT)
                    .child(model_label),
            )
            .child(main_pick);

        let mut mode_row = div()
            .flex()
            .items_center()
            .gap_2()
            .flex_wrap()
            .child(
                div()
                    .flex_none()
                    .text_size(crate::ui_scale::px(11.))
                    .text_color(theme.TEXT_DIM)
                    .child(crate::tr("Orchestration mode:")),
            );
        let mut mode_explanation: Option<String> = None;
        if context.is_acp_managed {
            mode_row = mode_row
                .child(
                    div()
                        .flex_none()
                        .px(px(10.))
                        .py(px(4.))
                        .rounded_full()
                        .bg(theme.PANEL_BG)
                        .text_color(theme.WARN)
                        .text_size(crate::ui_scale::px(11.))
                        .child(crate::tr("Antigravity ACP does not support Jcode Swarm")),
                )
                .child(switch_to_swarm_model_pill(cx));
            mode_explanation = Some(
                crate::tr(
                    "ACP routes delegate tools to the external agent and cannot call Jcode swarm tools. Pick a direct model (OpenAI / Claude / OpenRouter / DeepSeek) as coordinator.",
                )
                .to_string(),
            );
        } else if context.reasoning_effort.as_deref() == Some("swarm") {
            let mut pill = div()
                .id("orchestration-swarm-mode-toggle")
                .debug_selector(|| "orchestration-swarm-mode-toggle".into())
                .flex_none()
                .px(px(10.))
                .py(px(4.))
                .rounded_full()
                .bg(theme.ACCENT_DIM)
                .text_color(theme.ACCENT)
                .text_size(crate::ui_scale::px(11.))
                .font_weight(FontWeight::MEDIUM)
                .cursor_pointer()
                .hover(|el| {
                    el.bg(Theme::global().ACCENT)
                        .text_color(Theme::global().BG)
                })
                .child(crate::tr("Swarm orchestration (on)"));
            if let Some(action) = host.as_ref().map(|host| host.toggle_swarm.clone()) {
                let weak_panel = weak_panel.clone();
                pill = pill.on_click(move |_event, _window, cx| {
                    let switched = action(cx);
                    let notice = swarm_toggle_notice(true, switched, false);
                    update_runtime(self_id, |runtime| {
                        runtime.main_notice = Some(notice);
                    });
                    let _ = weak_panel.update(cx, |_, cx| cx.notify());
                    cx.stop_propagation();
                });
            }
            mode_row = mode_row.child(pill);
        } else if context.supports_swarm_effort {
            let mut enable = div()
                .id("orchestration-enable-swarm")
                .debug_selector(|| "orchestration-enable-swarm".into())
                .flex_none()
                .px(px(10.))
                .py(px(4.))
                .rounded_full()
                .bg(theme.ACCENT)
                .text_color(theme.BG)
                .text_size(crate::ui_scale::px(11.))
                .font_weight(FontWeight::MEDIUM)
                .cursor_pointer()
                .hover(|el| {
                    el.bg(Theme::global().ACCENT_DIM)
                        .text_color(Theme::global().ACCENT)
                })
                .child(crate::tr("Enable swarm orchestration"));
            if let Some(action) = host.as_ref().map(|host| host.toggle_swarm.clone()) {
                let weak_panel = weak_panel.clone();
                enable = enable.on_click(move |_event, _window, cx| {
                    let switched = action(cx);
                    let notice = swarm_toggle_notice(false, switched, false);
                    update_runtime(self_id, |runtime| {
                        runtime.main_notice = Some(notice);
                    });
                    let _ = weak_panel.update(cx, |_, cx| cx.notify());
                    cx.stop_propagation();
                });
            }
            mode_row = mode_row
                .child(
                    div()
                        .flex_none()
                        .px(px(10.))
                        .py(px(4.))
                        .rounded_full()
                        .bg(theme.PANEL_BG)
                        .text_color(theme.TEXT_DIM)
                        .text_size(crate::ui_scale::px(11.))
                        .child(crate::tr("Single-agent mode")),
                )
                .child(enable);
        } else {
            mode_row = mode_row
                .child(
                    div()
                        .flex_none()
                        .px(px(10.))
                        .py(px(4.))
                        .rounded_full()
                        .bg(theme.PANEL_BG)
                        .text_color(theme.WARN)
                        .text_size(crate::ui_scale::px(11.))
                        .child(crate::tr("Current model does not support the Swarm effort")),
                )
                .child(switch_to_swarm_model_pill(cx));
        }

        let mut current_card = div()
            .debug_selector(|| "orchestration-current-card".into())
            .flex()
            .flex_col()
            .gap_2()
            .p_3()
            .rounded(Theme::radius_card())
            .bg(theme.surface_panel_bg())
            .border_1()
            .border_color(theme.surface_panel_border())
            .child(
                div()
                    .text_size(crate::ui_scale::px(12.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme.TEXT)
                    .child(crate::tr("Current conversation · main model & mode")),
            )
            .child(model_row);
        if picking_main_model {
            current_card = current_card.child(render_main_model_options(
                &context,
                host.as_ref(),
                self_id,
                weak_panel.clone(),
                picker_provider.as_deref(),
                picker_show_all_providers,
                &runtime.picker_scroll,
                cx,
            ));
        }
        current_card = current_card.child(mode_row);
        current_card = current_card
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .flex_wrap()
                    .child(
                        div()
                            .flex_none()
                            .text_size(crate::ui_scale::px(11.))
                            .text_color(theme.TEXT_DIM)
                            .child(crate::tr("Coordinator effort (swarm)")),
                    )
                    .child(effort_pill_group(
                        EffortTarget::Root,
                        Some(config.swarm_root_effort.as_str()),
                        context.provider.as_deref(),
                        context.model.as_deref(),
                        cx,
                    )),
            )
            .child(
                div()
                    .text_size(crate::ui_scale::px(10.5))
                    .text_color(theme.TEXT_DIM)
                    .child(crate::tr(
                        "Coordinator thinking depth in swarm mode (single-agent mode uses the bottom composer picker)",
                    )),
            );
        if let Some(explanation) = mode_explanation {
            current_card = current_card.child(
                div()
                    .debug_selector(|| "orchestration-acp-explanation".into())
                    .text_size(crate::ui_scale::px(10.5))
                    .text_color(theme.TEXT_DIM)
                    .child(explanation),
            );
        }
        if !context.is_acp_managed && context.reasoning_effort.as_deref() == Some("swarm") {
            current_card = current_card.child(
                div()
                    .debug_selector(|| "orchestration-swarm-explanation".into())
                    .text_size(crate::ui_scale::px(10.5))
                    .text_color(theme.TEXT_DIM)
                    .child(crate::tr(
                        "On-demand swarm active: when you assign a parallelizable task, the coordinator spawns workers using the settings below (simple chat stays single-agent).",
                    )),
            );
        }
        if let Some(notice) = &main_notice {
            current_card = current_card.child(
                div()
                    .debug_selector(|| "orchestration-main-notice".into())
                    .text_size(crate::ui_scale::px(10.5))
                    .text_color(if notice.ok { theme.OK } else { theme.ERROR })
                    .child(notice.text.clone()),
            );
        }

        // Card 2: one compact summary line per workflow role. Details open in
        // place so role names, models, effort, and permissions stay scannable.
        let mut roles_card = div()
            .debug_selector(|| "orchestration-roles-card".into())
            .flex()
            .flex_col()
            .gap_2()
            .p_3()
            .rounded(Theme::radius_card())
            .bg(theme.surface_panel_bg())
            .border_1()
            .border_color(theme.surface_panel_border())
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .child(
                        div()
                            .text_size(crate::ui_scale::px(12.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.TEXT)
                            .child(crate::tr("Workflow roles")),
                    )
                    .child(
                        div()
                            .text_size(crate::ui_scale::px(10.5))
                            .text_color(theme.TEXT_DIM)
                            .child(crate::tr(
                                "The main model plans and accepts work; each role below handles one part.",
                            )),
                    ),
            );
        if config.workflow_roles.is_empty() {
            roles_card = roles_card.child(
                div()
                    .text_size(crate::ui_scale::px(10.5))
                    .text_color(theme.TEXT_FAINT)
                    .child(crate::tr(
                        "No workflow roles configured yet. Add [agents.orchestration.roles.<name>] in config.toml.",
                    )),
            );
        } else {
            roles_card = roles_card.child(
                div()
                    .text_size(crate::ui_scale::px(10.))
                    .text_color(theme.TEXT_FAINT)
                    .child(crate::tr(
                        "Click a role to view its description, model, thinking effort, and permissions",
                    )),
            );
            for (index, role) in config.workflow_roles.iter().enumerate() {
                let expanded = expanded_workflow_role.as_deref() == Some(role.name.as_str());
                roles_card = roles_card.child(render_workflow_role_setting_row(
                    role,
                    index,
                    &context,
                    expanded,
                    picking_workflow_role.as_deref(),
                    picking_role,
                    picker_provider.as_deref(),
                    picker_show_all_providers,
                    &runtime.picker_scroll,
                    cx,
                ));
            }
        }
        roles_card = roles_card.child(
            div()
                .id("orchestration-advanced-models-toggle")
                .debug_selector(|| "orchestration-advanced-models-toggle".into())
                .mt_1()
                .flex()
                .items_center()
                .gap_2()
                .px_2p5()
                .py_1()
                .rounded_full()
                .bg(theme.surface_pill_bg(advanced_models_open))
                .border_1()
                .border_color(theme.surface_pill_border(advanced_models_open))
                .cursor_pointer()
                .text_size(crate::ui_scale::px(11.))
                .text_color(if advanced_models_open {
                    theme.ACCENT
                } else {
                    theme.TEXT_DIM
                })
                .hover(|el| el.bg(Theme::global().ACCENT_DIM))
                .on_click(cx.listener(|this, _event, _window, cx| {
                    this.toggle_advanced_models(cx);
                }))
                .child(crate::tr("Advanced: fallback models and manual commands"))
                .child(disclosure_triangle(
                    advanced_models_open,
                    if advanced_models_open {
                        theme.ACCENT
                    } else {
                        theme.TEXT_DIM
                    },
                )),
        );
        // Each role selector filters its effort ladder by that role's model;
        // an unbound role follows the main-session model.
        let swarm_effective_model = config
            .swarm_model
            .clone()
            .or_else(|| context.model.clone());
        let review_effective_model = config
            .review_model
            .clone()
            .or_else(|| context.model.clone());
        let judge_effective_model = config
            .judge_model
            .clone()
            .or_else(|| context.model.clone());
        if advanced_models_open {
            roles_card = roles_card
                .child(
                    div()
                        .text_size(crate::ui_scale::px(10.5))
                        .text_color(theme.TEXT_DIM)
                        .child(crate::tr(
                            "Fallback worker model and manual /review & /judge command models",
                        )),
                )
                .child(render_model_setting_row(
                    AgentRole::Swarm,
                    AgentRole::Swarm.label(),
                    config,
                    &context,
                    picking_role,
                    picker_provider.as_deref(),
                    picker_show_all_providers,
                    &runtime.picker_scroll,
                    cx,
                ))
                .child(setting_row(
                    crate::tr("Subagent thinking effort"),
                    effort_pill_group(
                        EffortTarget::Swarm,
                        Some(config.swarm_effort.as_str()),
                        None,
                        swarm_effective_model.as_deref(),
                        cx,
                    ),
                ))
                .child(render_model_setting_row(
                    AgentRole::Review,
                    AgentRole::Review.label(),
                    config,
                    &context,
                    picking_role,
                    picker_provider.as_deref(),
                    picker_show_all_providers,
                    &runtime.picker_scroll,
                    cx,
                ))
                .child(setting_row(
                    crate::tr("Review thinking effort"),
                    effort_pill_group(
                        EffortTarget::Review,
                        config.review_effort.as_deref(),
                        None,
                        review_effective_model.as_deref(),
                        cx,
                    ),
                ))
                .child(render_model_setting_row(
                    AgentRole::Judge,
                    AgentRole::Judge.label(),
                    config,
                    &context,
                    picking_role,
                    picker_provider.as_deref(),
                    picker_show_all_providers,
                    &runtime.picker_scroll,
                    cx,
                ))
                .child(setting_row(
                    crate::tr("Acceptance thinking effort"),
                    effort_pill_group(
                        EffortTarget::Judge,
                        config.judge_effort.as_deref(),
                        None,
                        judge_effective_model.as_deref(),
                        cx,
                    ),
                ));
        }
        if let Some(notice) = &notice {
            roles_card = roles_card.child(
                div()
                    .text_size(crate::ui_scale::px(10.5))
                    .text_color(if notice.ok { theme.OK } else { theme.ERROR })
                    .child(notice.text.clone()),
            );
        }
        let unbound_roles: Vec<&str> = config
            .workflow_roles
            .iter()
            .filter(|role| {
                role.model
                    .as_deref()
                    .is_none_or(|model| model.trim().is_empty())
            })
            .map(|role| role.name.as_str())
            .collect();
        let has_default_swarm_model = config
            .swarm_model
            .as_deref()
            .is_some_and(|model| !model.trim().is_empty());
        if !unbound_roles.is_empty() && !has_default_swarm_model {
            let hint = if jcode_desktop_i18n::is_zh() {
                format!(
                    "提示：{} 尚未指定模型，派发时将继承主管模型（建议为执行/侦察/审查角色指定更便宜的模型）",
                    unbound_roles.join("、")
                )
            } else {
                format!(
                    "Tip: {} have no model set and will inherit the lead model. Pick cheaper models to save cost.",
                    unbound_roles.join(", ")
                )
            };
            roles_card = roles_card.child(
                div()
                    .text_size(crate::ui_scale::px(10.5))
                    .text_color(theme.TEXT_DIM)
                    .child(hint),
            );
        }

        // Card 3: global feature switch and concurrency.
        let enabled = config.swarm_enabled;
        let enabled_toggle = div()
            .id("orchestration-swarm-enabled")
            .debug_selector(|| "orchestration-swarm-enabled".into())
            .flex_none()
            .px(px(10.))
            .py(px(4.))
            .rounded_full()
            .bg(if enabled {
                theme.ACCENT_DIM
            } else {
                theme.PANEL_BG
            })
            .text_color(if enabled { theme.ACCENT } else { theme.TEXT_DIM })
            .text_size(crate::ui_scale::px(11.))
            .cursor_pointer()
            .hover(|el| {
                el.bg(Theme::global().ACCENT_DIM)
                    .text_color(Theme::global().ACCENT)
            })
            .on_click(cx.listener(|this, _event, _window, cx| {
                this.toggle_swarm_enabled(cx);
            }))
            .child(crate::tr(if enabled { "Enabled" } else { "Disabled" }));

        let mut concurrent_group = div().flex().flex_wrap().items_center().gap(px(4.));
        for (index, count) in [2usize, 3, 4, 6, 8].into_iter().enumerate() {
            let selected = config.max_concurrent == count;
            let pill = div()
                .id(("orchestration-max-concurrent", index))
                .debug_selector(move || format!("orchestration-max-concurrent-{count}"))
                .px_2()
                .py(px(2.5))
                .rounded_full()
                .cursor_pointer()
                .text_size(crate::ui_scale::px(11.))
                .bg(if selected {
                    theme.ACCENT_DIM
                } else {
                    theme.PANEL_BG
                })
                .text_color(if selected { theme.ACCENT } else { theme.TEXT_DIM })
                .hover(|el| {
                    el.bg(Theme::global().ACCENT_DIM)
                        .text_color(Theme::global().ACCENT)
                })
                .on_click(cx.listener(move |this, _event, _window, cx| {
                    this.set_max_concurrent(count, cx);
                }))
                .child(count.to_string());
            concurrent_group = concurrent_group.child(pill);
        }

        let strict_on = config.strict_coordinator;
        let strict_toggle = governance_toggle_pill(
            "orchestration-strict-coordinator",
            strict_on,
            cx.listener(|this, _event, _window, cx| {
                this.toggle_strict_coordinator(cx);
            }),
        );
        let isolate_worktrees_toggle = governance_toggle_pill(
            "orchestration-isolate-parallel-worktrees",
            config.isolate_parallel_worktrees,
            cx.listener(|this, _event, _window, cx| {
                this.toggle_isolate_parallel_worktrees(cx);
            }),
        );
        let auto_review_toggle = governance_toggle_pill(
            "orchestration-auto-review",
            config.auto_review,
            cx.listener(|this, _event, _window, cx| {
                this.toggle_auto_review(cx);
            }),
        );
        let auto_judge_toggle = governance_toggle_pill(
            "orchestration-auto-judge",
            config.auto_judge,
            cx.listener(|this, _event, _window, cx| {
                this.toggle_auto_judge(cx);
            }),
        );
        let audit_ops_toggle = governance_toggle_pill(
            "orchestration-audit-ops-commands",
            config.audit_ops_commands,
            cx.listener(|this, _event, _window, cx| {
                this.toggle_audit_ops_commands(cx);
            }),
        );
        let mut budget_group = div().flex().flex_wrap().items_center().gap(px(4.));
        for (index, option) in WORKER_BUDGET_OPTIONS.iter().enumerate() {
            let option = *option;
            let selected = match option {
                None | Some(0) => config.max_worker_budget_tokens.is_none_or(|v| v == 0),
                Some(v) => config.max_worker_budget_tokens == Some(v),
            };
            let label = worker_budget_label(option);
            let debug_suffix = worker_budget_debug_suffix(option);
            let pill = div()
                .id(("orchestration-worker-budget", index))
                .debug_selector(move || format!("orchestration-worker-budget-{debug_suffix}"))
                .px_2()
                .py(px(2.5))
                .rounded_full()
                .cursor_pointer()
                .text_size(crate::ui_scale::px(11.))
                .bg(if selected {
                    theme.ACCENT_DIM
                } else {
                    theme.PANEL_BG
                })
                .text_color(if selected {
                    theme.ACCENT
                } else {
                    theme.TEXT_DIM
                })
                .hover(|el| {
                    el.bg(Theme::global().ACCENT_DIM)
                        .text_color(Theme::global().ACCENT)
                })
                .on_click(cx.listener(move |this, _event, _window, cx| {
                    this.set_max_worker_budget_tokens(option, cx);
                }))
                .child(label);
            budget_group = budget_group.child(pill);
        }

        let config_card = div()
            .debug_selector(|| "orchestration-config-card".into())
            .flex()
            .flex_col()
            .gap_2p5()
            .p_3()
            .rounded(Theme::radius_card())
            .bg(theme.surface_panel_bg())
            .border_1()
            .border_color(theme.surface_panel_border())
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .child(
                        div()
                            .text_size(crate::ui_scale::px(12.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.TEXT)
                            .child(crate::tr("Global orchestration settings")),
                    )
                    .child(
                        div()
                            .text_size(crate::ui_scale::px(10.5))
                            .text_color(theme.TEXT_DIM)
                            .child(if jcode_desktop_i18n::is_zh() {
                                "配置集群安全与治理开关、并发上限及单节点 Token 预算。"
                            } else {
                                "Configure swarm safety governance, concurrency, and worker token budget."
                            }),
                    ),
            )
            .child(setting_row(
                crate::tr("Swarm feature toggle"),
                enabled_toggle,
            ))
            .child(setting_row(
                if jcode_desktop_i18n::is_zh() {
                    "严格主管硬门禁"
                } else {
                    "Strict coordinator guard"
                },
                strict_toggle,
            ))
            .child(setting_row(
                if jcode_desktop_i18n::is_zh() {
                    "并行 Worktree 物理隔离"
                } else {
                    "Isolate parallel worktrees"
                },
                isolate_worktrees_toggle,
            ))
            .child(setting_row(
                if jcode_desktop_i18n::is_zh() {
                    "多文件自动审查策略"
                } else {
                    "Auto review policy"
                },
                auto_review_toggle,
            ))
            .child(setting_row(
                if jcode_desktop_i18n::is_zh() {
                    "高风险自动终验"
                } else {
                    "Auto judge"
                },
                auto_judge_toggle,
            ))
            .child(setting_row(
                if jcode_desktop_i18n::is_zh() {
                    "高危运维命令审计台账"
                } else {
                    "Audit ops commands"
                },
                audit_ops_toggle,
            ))
            .child(setting_row(
                if jcode_desktop_i18n::is_zh() {
                    "单节点 Token 预算上限"
                } else {
                    "Worker token budget"
                },
                budget_group,
            ))
            .child(setting_row(
                crate::tr("Max parallel subagents"),
                concurrent_group,
            ));

        // Card 3b: per-role token & estimated cost breakdown.
        let usage_hours = runtime.role_usage_hours;
        let role_usage = runtime.role_usage.clone();
        let total_tokens: u64 = role_usage.iter().map(|r| r.total_tokens).sum();
        let total_requests: u64 = role_usage.iter().map(|r| r.requests).sum();
        let total_cost_nanos: u64 = role_usage.iter().map(|r| r.cost_nanos).sum();
        let total_input: u64 = role_usage.iter().map(|r| r.input_tokens).sum();
        let total_cache_read: u64 = role_usage.iter().map(|r| r.cache_read_tokens).sum();
        let total_cache_write: u64 = role_usage.iter().map(|r| r.cache_write_tokens).sum();
        let total_prompt = total_input
            .saturating_add(total_cache_read)
            .saturating_add(total_cache_write);
        let cache_pct = (total_prompt > 0).then(|| total_cache_read as f64 * 100.0 / total_prompt as f64);
        let coord_tokens: u64 = role_usage
            .iter()
            .filter(|r| matches!(r.role.as_str(), "coordinator" | "conductor"))
            .map(|r| r.total_tokens)
            .sum();
        let swarm_tokens: u64 = role_usage
            .iter()
            .filter(|r| r.role != "single")
            .map(|r| r.total_tokens)
            .sum();
        let coord_share = (swarm_tokens > 0).then(|| coord_tokens as f64 * 100.0 / swarm_tokens as f64);

        let window_pill = |id: &'static str, hours: u64, label: &'static str| {
            let active = usage_hours == hours;
            div()
                .id(id)
                .debug_selector(move || id.into())
                .px_2()
                .py(px(2.))
                .rounded_full()
                .cursor_pointer()
                .text_size(crate::ui_scale::px(10.5))
                .bg(if active { theme.ACCENT_DIM } else { theme.PANEL_BG })
                .text_color(if active { theme.ACCENT } else { theme.TEXT_DIM })
                .child(crate::tr(label))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.set_role_usage_hours(hours, cx);
                }))
        };

        let usage_card = div()
            .debug_selector(|| "orchestration-role-usage-card".into())
            .flex()
            .flex_col()
            .gap_2()
            .p_3()
            .rounded(Theme::radius_card())
            .bg(theme.surface_panel_bg())
            .border_1()
            .border_color(theme.surface_panel_border())
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .min_w_0()
                            .text_size(crate::ui_scale::px(12.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.TEXT)
                            .child(crate::tr("Role usage & cost")),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_shrink_0()
                            .items_center()
                            .gap_1()
                            .child(window_pill("orchestration-usage-24h", 24, "24h"))
                            .child(window_pill("orchestration-usage-7d", 24 * 7, "7d")),
                    ),
            )
            .when(role_usage.is_empty(), |card| {
                card.child(
                    div()
                        .text_size(crate::ui_scale::px(10.5))
                        .text_color(theme.TEXT_DIM)
                        .child(crate::tr("No role usage recorded in this window yet.")),
                )
            })
            .when(!role_usage.is_empty(), |card| {
                let summary_line = div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_3()
                    .text_size(crate::ui_scale::px(10.5))
                    .text_color(theme.TEXT_DIM)
                    .child(format!(
                        "{}: {}",
                        crate::tr("Requests"),
                        total_requests
                    ))
                    .child(format!(
                        "Tokens: {}",
                        format_compact_tokens(total_tokens)
                    ))
                    .when_some(cache_pct, |row, pct| {
                        row.child(format!("{}: {pct:.0}%", crate::tr("Cache hit")))
                    })
                    .child(format!(
                        "{}: {}",
                        crate::tr("Est. cost"),
                        format_cost_nanos(total_cost_nanos)
                    ))
                    .when_some(coord_share, |row, pct| {
                        let color = if pct <= 30.0 {
                            theme.OK
                        } else if pct <= 50.0 {
                            theme.TEXT_DIM
                        } else {
                            theme.WARN
                        };
                        row.child(
                            div()
                                .text_color(color)
                                .font_weight(FontWeight::MEDIUM)
                                .child(format!("{}: {pct:.0}%", crate::tr("Coordinator share"))),
                        )
                    });
                card.child(summary_line).children(role_usage.into_iter().map(|row| {
                    let frac = if total_tokens > 0 {
                        (row.total_tokens as f32 / total_tokens as f32).clamp(0.02, 1.0)
                    } else {
                        0.0
                    };
                    let mapped = role_display_name(&row.role);
                    let role_label = if mapped.is_empty() {
                        row.role.clone()
                    } else {
                        mapped.to_string()
                    };
                    let hit = row
                        .cache_hit_rate()
                        .map(|r| format!("{:.0}%", r * 100.0))
                        .unwrap_or_else(|| "-".into());
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(3.))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap_2()
                                .text_size(crate::ui_scale::px(11.))
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap_2()
                                        .min_w_0()
                                        .child(
                                            div()
                                                .text_color(theme.TEXT)
                                                .font_weight(FontWeight::MEDIUM)
                                                .child(role_label),
                                        )
                                        .when(!row.top_model.is_empty(), |el| {
                                            el.child(
                                                div()
                                                    .truncate()
                                                    .text_size(crate::ui_scale::px(10.))
                                                    .text_color(theme.TEXT_DIM)
                                                    .child(row.top_model),
                                            )
                                        }),
                                )
                                .child(
                                    div()
                                        .flex_none()
                                        .text_size(crate::ui_scale::px(10.))
                                        .text_color(theme.TEXT_DIM)
                                        .child(format!(
                                            "{} · {} · {} · {}",
                                            row.requests,
                                            format_compact_tokens(row.total_tokens),
                                            hit,
                                            format_cost_nanos(row.cost_nanos)
                                        )),
                                ),
                        )
                        .child(
                            div()
                                .w_full()
                                .h(px(4.))
                                .rounded_full()
                                .bg(theme.progress_track_bg())
                                .overflow_hidden()
                                .child(
                                    div()
                                        .h_full()
                                        .w(gpui::relative(frac))
                                        .rounded_full()
                                        .bg(theme.progress_fill_bg()),
                                ),
                        )
                }))
            });

        // Block 3: sessions that are actually running or still carry
        // unfinished todos. Finished sessions without todos are history noise
        // for this monitor, so they stay behind a collapsed toggle.
        let idle_without_todos: Vec<usize> = state
            .sessions
            .iter()
            .enumerate()
            .filter(|(_, session)| !session.running && session.todos.is_empty())
            .map(|(index, _)| index)
            .collect();
        let visible_indices: Vec<usize> = state
            .sessions
            .iter()
            .enumerate()
            .filter(|(_, session)| {
                session.running || !session.todos.is_empty() || show_idle_sessions
            })
            .map(|(index, _)| index)
            .collect();
        let mut monitor = div()
            .debug_selector(|| "orchestration-session-monitor".into())
            .flex()
            .flex_col()
            .gap_2()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .child(
                        div()
                            .text_size(crate::ui_scale::px(12.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.TEXT)
                            .child(crate::tr("Running sessions")),
                    )
                    .child(
                        div()
                            .text_size(crate::ui_scale::px(10.5))
                            .text_color(theme.TEXT_DIM)
                            .child(crate::tr(
                                "Sessions that are running or still have unfinished todos appear here. Click a card to jump to its conversation.",
                            )),
                    ),
            );
        if state.sessions.is_empty() {
            monitor = monitor.child(
                div()
                    .mt_1()
                    .text_size(crate::ui_scale::px(12.))
                    .text_color(theme.TEXT_DIM)
                    .child(if state.loaded {
                        crate::tr("No live sessions.")
                    } else {
                        crate::tr("Looking for live sessions…")
                    }),
            );
        } else if visible_indices.is_empty() {
            monitor = monitor.child(
                div()
                    .mt_1()
                    .text_size(crate::ui_scale::px(11.))
                    .text_color(theme.TEXT_DIM)
                    .child(crate::tr("No sessions are running right now.")),
            );
        }
        for index in &visible_indices {
            let session = &state.sessions[*index];
            monitor = monitor.child(render_session(*index, session, state.opener.clone()));
        }
        if !idle_without_todos.is_empty() {
            let idle_label = if jcode_desktop_i18n::is_zh() {
                format!("已结束的空闲会话 {} 个", idle_without_todos.len())
            } else {
                format!("{} finished idle sessions", idle_without_todos.len())
            };
            monitor = monitor.child(
                div()
                    .id("orchestration-toggle-idle-sessions")
                    .debug_selector(|| "orchestration-toggle-idle-sessions".into())
                    .flex()
                    .items_center()
                    .gap_2()
                    .flex_wrap()
                    .px_2p5()
                    .py_1()
                    .rounded_full()
                    .bg(theme.surface_pill_bg(show_idle_sessions))
                    .border_1()
                    .border_color(theme.surface_pill_border(show_idle_sessions))
                    .cursor_pointer()
                    .text_size(crate::ui_scale::px(10.5))
                    .text_color(if show_idle_sessions {
                        theme.ACCENT
                    } else {
                        theme.TEXT_DIM
                    })
                    .hover(|el| el.bg(Theme::global().ACCENT_DIM))
                    .on_click(cx.listener(|this, _event, _window, cx| {
                        this.toggle_idle_sessions(cx);
                    }))
                    .child(idle_label)
                    .child(disclosure_triangle(
                        show_idle_sessions,
                        if show_idle_sessions {
                            theme.ACCENT
                        } else {
                            theme.TEXT_DIM
                        },
                    )),
            );
        }

        let list = div()
            .id("orchestration-list")
            .debug_selector(|| "orchestration-list".into())
            .size_full()
            .overflow_y_scroll()
            .restrict_scroll_to_axis()
            .track_scroll(&state.scroll)
            .px_4()
            .pt_4()
            .pb_4()
            .flex()
            .flex_col()
            .gap_3()
            .child(header)
            .child(current_card)
            .child(roles_card)
            .child(config_card)
            .child(usage_card)
            .child(monitor);

        div()
            .size_full()
            .flex()
            .flex_col()
            .overflow_hidden()
            .track_focus(&self.focus_handle)
            .capture_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, _, cx| {
                if event.keystroke.key == "escape"
                    && this.close_orchestration_pickers_if_open(cx)
                {
                    cx.stop_propagation();
                }
            }))
            .child(div().flex_1().min_h_0().relative().child(list).child(
                crate::scrollbar::vertical(&state.scroll, "orchestration-scrollbar"),
            ))
            .into_any_element()
    }
}

fn hidden_orchestration_providers() -> Vec<String> {
    if cfg!(test) || crate::harness::screenshot_mode() {
        return Vec::new();
    }
    jcode_base::config::config().provider.hidden_providers.clone()
}

fn provider_hidden(provider: &str, hidden: &[String]) -> bool {
    let provider = provider.trim();
    if provider.is_empty() {
        return false;
    }
    hidden.iter().any(|entry| {
        let entry = entry.trim();
        !entry.is_empty() && entry.eq_ignore_ascii_case(provider)
    })
}

fn save_notice(config: &SwarmConfigState) -> Notice {
    match config.save() {
        Ok(()) => Notice {
            ok: true,
            text: crate::tr("Saved to config.toml; new subagents use it immediately").into(),
        },
        Err(error) => Notice {
            ok: false,
            text: if jcode_desktop_i18n::is_zh() {
                format!("保存到 config.toml 失败：{error:#}")
            } else {
                format!("Failed to save config.toml: {error:#}")
            },
        },
    }
}

fn swarm_toggle_notice(was_on: bool, switched: bool, is_acp: bool) -> Notice {
    if switched {
        let text = if was_on {
            if jcode_desktop_i18n::is_zh() {
                "已关闭集群编排模式"
            } else {
                "Swarm orchestration turned off"
            }
        } else if jcode_desktop_i18n::is_zh() {
            "已开启集群编排模式（Swarm）"
        } else {
            "Swarm orchestration enabled"
        };
        Notice {
            ok: true,
            text: text.to_string(),
        }
    } else if is_acp {
        Notice {
            ok: false,
            text: if jcode_desktop_i18n::is_zh() {
                "Antigravity ACP 由外部代理托管工具，不支持 Jcode 集群编排；请切换直连模型".to_string()
            } else {
                "Antigravity ACP cannot run Jcode Swarm. Switch to a direct model.".to_string()
            },
        }
    } else {
        Notice {
            ok: false,
            text: if jcode_desktop_i18n::is_zh() {
                "当前模型不支持 Swarm 编排档，请选择支持编排的模型".to_string()
            } else {
                "Current model does not support Swarm effort. Switch to a swarm-capable model."
                    .to_string()
            },
        }
    }
}

fn current_context(
    host: Option<&OrchestrationHost>,
    self_id: gpui::EntityId,
    cx: &App,
) -> OrchestrationContext {
    if let Some(host) = host {
        return (host.snapshot)(self_id, cx);
    }
    if crate::harness::screenshot_mode() {
        OrchestrationContext {
            has_live_chat: true,
            main_session_id: None,
            model: Some("claude-opus-4-8".into()),
            provider: Some("anthropic".into()),
            reasoning_effort: Some("high".into()),
            supports_swarm_effort: true,
            is_acp_managed: false,
            available_models: Vec::new(),
            model_routes: Vec::new(),
        }
    } else {
        OrchestrationContext::default()
    }
}

/// Built-in routing prefixes that pin an auth route rather than naming a model.
/// They stay out of the compact display label so a selected pill reads like a
/// model name instead of a routing spec.
const KNOWN_ROUTE_PREFIXES: &[&str] = &[
    "anthropic",
    "anthropic-api",
    "antigravity",
    "azure",
    "bedrock",
    "claude",
    "claude-api",
    "claude-oauth",
    "code-assist-oauth",
    "copilot",
    "cursor",
    "deepseek",
    "gemini",
    "google",
    "grok-build",
    "openai",
    "openai-api",
    "openai-oauth",
    "openrouter",
];

fn route_prefix_base(prefix: &str) -> &str {
    prefix
        .split_once('@')
        .map_or(prefix, |(base, _account)| base)
        .trim()
}

fn is_known_route_prefix(prefix: &str) -> bool {
    let base = route_prefix_base(prefix);
    KNOWN_ROUTE_PREFIXES
        .iter()
        .any(|known| base.eq_ignore_ascii_case(known))
}

/// Split a routed model spec such as `magpie:work/deepseek-v4.1-flash` or
/// `openai-oauth:gpt-5.6-sol` into its route prefix and bare model id.
/// Dotted or slashed prefixes (Bedrock ids, ARNs) are model names, not routes.
fn split_route_spec(spec: &str) -> Option<(&str, &str)> {
    let (prefix, rest) = spec.trim().split_once(':')?;
    let prefix = prefix.trim();
    let rest = rest.trim();
    if prefix.is_empty()
        || rest.is_empty()
        || prefix.eq_ignore_ascii_case("arn")
        || prefix.contains('.')
        || prefix.contains('/')
        || prefix.chars().any(char::is_whitespace)
    {
        return None;
    }
    Some((prefix, rest))
}

fn strip_route_prefix<'a>(model: &'a str, provider: &str) -> &'a str {
    let trimmed = model.trim();
    let Some((prefix, rest)) = split_route_spec(trimmed) else {
        return trimmed;
    };
    let provider = provider.trim();
    if (!provider.is_empty() && prefix.eq_ignore_ascii_case(provider))
        || is_known_route_prefix(prefix)
    {
        rest
    } else {
        trimmed
    }
}

fn model_display_name(model: &str) -> String {
    let trimmed = model.trim();
    if trimmed.is_empty() {
        return crate::tr("No model selected").to_string();
    }
    let (prefix, body) = match split_route_spec(trimmed) {
        Some((prefix, rest)) => (Some(prefix), rest),
        None => (None, trimmed),
    };
    let display = if body.contains('/') {
        body.to_string()
    } else {
        let pretty = jcode_provider_core::model_names::pretty_model_display_name(body);
        match pretty.strip_prefix("Claude ") {
            Some(rest) if !rest.trim().is_empty() => rest.to_string(),
            _ => pretty,
        }
    };
    match prefix {
        Some(prefix) if is_known_route_prefix(prefix) => {
            // Keep a pinned OAuth account label (`openai-oauth@work`) visible so
            // two accounts serving the same model stay distinguishable.
            match prefix
                .split_once('@')
                .map(|(_, account)| account.trim())
                .filter(|account| !account.is_empty())
            {
                Some(account) => format!("{display} ({account})"),
                None => display,
            }
        }
        Some(prefix) => format!("{display} ({prefix})"),
        None => display,
    }
}

/// One deduplicated pill in a model picker sub-group.
#[derive(Clone, Debug)]
struct PickerOption {
    /// Index into the original `context.model_routes`, kept stable for debug selectors.
    route_index: usize,
    spec: String,
    model: String,
    provider: String,
    label: String,
    /// Dim provider suffix, shown only in the "All" tab when labels collide.
    provider_suffix: Option<String>,
    supports_swarm: bool,
    is_acp: bool,
}

#[derive(Clone, Debug)]
struct PickerGroup {
    label: String,
    options: Vec<PickerOption>,
}

#[derive(Clone, Debug)]
struct ProviderTab {
    key: String,
    label: String,
    active: bool,
}

#[derive(Clone, Debug, Default)]
struct PickerLayout {
    tabs: Vec<ProviderTab>,
    show_tabs: bool,
    groups: Vec<PickerGroup>,
    all_swarm: bool,
    show_markers: bool,
}

fn route_provider_key(opt: &OrchestrationModelOption) -> &str {
    let provider = opt.provider.trim();
    if provider.is_empty() { "default" } else { provider }
}

fn provider_display_label(key: &str) -> String {
    if key == "default" {
        crate::tr("Other").to_string()
    } else {
        key.to_string()
    }
}

fn model_bare_id<'a>(opt: &'a OrchestrationModelOption) -> &'a str {
    let trimmed = opt.model.trim();
    let stripped = strip_route_prefix(trimmed, &opt.provider);
    if stripped != trimmed {
        return stripped;
    }
    // Defensive: some route lists already carry the profile prefix from `spec`.
    if let Some((spec_prefix, _)) = split_route_spec(&opt.spec)
        && let Some((model_prefix, rest)) = split_route_spec(trimmed)
        && model_prefix.eq_ignore_ascii_case(spec_prefix)
    {
        return rest;
    }
    trimmed
}

fn model_family_group(lower: &str) -> String {
    if lower.contains("claude")
        || lower.starts_with("opus")
        || lower.starts_with("sonnet")
        || lower.starts_with("haiku")
    {
        "Claude".to_string()
    } else if lower.contains("gpt")
        || lower.contains("chatgpt")
        || lower.contains("codex")
        || lower.contains("openai")
        || lower.starts_with("o1")
        || lower.starts_with("o3")
        || lower.starts_with("o4")
    {
        "GPT / OpenAI".to_string()
    } else if lower.contains("gemini") {
        "Gemini".to_string()
    } else if lower.contains("deepseek") {
        "DeepSeek".to_string()
    } else if lower.contains("glm") || lower.contains("zhipu") {
        "GLM".to_string()
    } else if lower.contains("qwen") || lower.contains("qwq") {
        "Qwen".to_string()
    } else if lower.contains("kimi")
        || lower.contains("moonshot")
        || lower.contains("minimax")
        || lower.contains("abab")
    {
        "Kimi / MiniMax".to_string()
    } else {
        crate::tr("Other").to_string()
    }
}

fn is_other_group(label: &str) -> bool {
    label == "其他" || label.eq_ignore_ascii_case("other")
}

/// Classify one route into `(sub-group label, short pill label)`.
fn classify_model_option(opt: &OrchestrationModelOption) -> (String, String) {
    let bare = model_bare_id(opt);
    if let Some((first, _)) = bare.split_once('/') {
        let first = first.trim();
        let group = if first.is_empty() {
            crate::tr("Other").to_string()
        } else {
            first.to_ascii_lowercase()
        };
        let short = bare.rsplit('/').next().unwrap_or(bare).trim();
        let label = if short.is_empty() {
            bare.to_string()
        } else {
            short.to_string()
        };
        return (group, label);
    }
    let lower = bare.to_ascii_lowercase();
    (model_family_group(&lower), model_display_name(bare))
}

fn resolve_selected_provider(
    providers: &[String],
    routes: &[OrchestrationModelOption],
    active_provider: Option<&str>,
    picker_provider: Option<&str>,
) -> Option<String> {
    if providers.is_empty() {
        return None;
    }
    if let Some(chosen) = picker_provider
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        if chosen == ALL_PROVIDERS {
            return Some(ALL_PROVIDERS.to_string());
        }
        if let Some(found) = providers
            .iter()
            .find(|provider| provider.eq_ignore_ascii_case(chosen))
        {
            return Some(found.clone());
        }
    }
    if let Some(active) = active_provider
        .map(str::trim)
        .filter(|value| !value.is_empty())
        && let Some(found) = providers
            .iter()
            .find(|provider| provider.eq_ignore_ascii_case(active))
    {
        return Some(found.clone());
    }
    if let Some(swarm) = providers.iter().find(|provider| {
        routes.iter().any(|opt| {
            route_provider_key(opt).eq_ignore_ascii_case(provider) && opt.supports_swarm
        })
    }) {
        return Some(swarm.clone());
    }
    providers.first().cloned()
}

fn build_picker_layout(
    routes: &[OrchestrationModelOption],
    active_provider: Option<&str>,
    picker_provider: Option<&str>,
) -> PickerLayout {
    if routes.is_empty() {
        return PickerLayout::default();
    }

    // ---- Level 1: provider tabs ----
    let mut providers: Vec<String> = Vec::new();
    for opt in routes {
        let key = route_provider_key(opt);
        if !providers
            .iter()
            .any(|existing| existing.eq_ignore_ascii_case(key))
        {
            providers.push(key.to_string());
        }
    }
    let provider_has_swarm = |key: &str| {
        routes.iter().any(|opt| {
            route_provider_key(opt).eq_ignore_ascii_case(key) && opt.supports_swarm
        })
    };
    let active = active_provider
        .map(str::trim)
        .filter(|value| !value.is_empty());
    providers.sort_by(|a, b| {
        let a_active = active.is_some_and(|value| a.eq_ignore_ascii_case(value));
        let b_active = active.is_some_and(|value| b.eq_ignore_ascii_case(value));
        b_active
            .cmp(&a_active)
            .then_with(|| provider_has_swarm(b).cmp(&provider_has_swarm(a)))
            .then_with(|| a.to_lowercase().cmp(&b.to_lowercase()))
            .then_with(|| a.cmp(b))
    });

    let selected = resolve_selected_provider(&providers, routes, active, picker_provider);
    let all_mode = selected.as_deref() == Some(ALL_PROVIDERS);

    let mut tabs: Vec<ProviderTab> = providers
        .iter()
        .map(|provider| {
            let count = routes
                .iter()
                .filter(|opt| route_provider_key(opt).eq_ignore_ascii_case(provider))
                .count();
            ProviderTab {
                key: provider.clone(),
                label: format!("{} ({count})", provider_display_label(provider)),
                active: selected
                    .as_deref()
                    .is_some_and(|value| value.eq_ignore_ascii_case(provider)),
            }
        })
        .collect();
    tabs.push(ProviderTab {
        key: ALL_PROVIDERS.to_string(),
        label: format!("{} ({})", crate::tr("All"), routes.len()),
        active: all_mode,
    });
    let show_tabs = providers.len() > 1;

    // ---- Level 2: visible routes for the selected provider tab ----
    let visible: Vec<(usize, &OrchestrationModelOption)> = routes
        .iter()
        .enumerate()
        .filter(|(_, opt)| {
            all_mode
                || selected
                    .as_deref()
                    .is_some_and(|provider| route_provider_key(opt).eq_ignore_ascii_case(provider))
        })
        .collect();

    // In the "All" tab, a display name shared by multiple providers needs a
    // dim provider suffix so every pill stays distinguishable.
    let mut label_providers: HashMap<String, HashSet<String>> = HashMap::new();
    if all_mode {
        for (_, opt) in &visible {
            let (_, label) = classify_model_option(opt);
            label_providers
                .entry(label.to_lowercase())
                .or_default()
                .insert(route_provider_key(opt).to_lowercase());
        }
    }

    // Swarm-capable routes sort first so they win deduplication.
    let mut candidates: Vec<(String, PickerOption)> = visible
        .iter()
        .map(|(index, opt)| {
            let (group_label, label) = classify_model_option(opt);
            let provider = route_provider_key(opt).to_string();
            let provider_suffix = all_mode
                .then(|| label_providers.get(&label.to_lowercase()))
                .flatten()
                .filter(|providers| providers.len() > 1)
                .map(|_| provider_display_label(&provider));
            let option = PickerOption {
                route_index: *index,
                spec: opt.spec.clone(),
                model: model_bare_id(opt).to_string(),
                provider: provider.clone(),
                label,
                provider_suffix,
                supports_swarm: opt.supports_swarm,
                is_acp: opt.is_acp,
            };
            (group_label, option)
        })
        .collect();
    candidates.sort_by(|(group_a, a), (group_b, b)| {
        b.supports_swarm
            .cmp(&a.supports_swarm)
            .then_with(|| group_a.to_lowercase().cmp(&group_b.to_lowercase()))
            .then_with(|| a.label.to_lowercase().cmp(&b.label.to_lowercase()))
            .then_with(|| a.provider.to_lowercase().cmp(&b.provider.to_lowercase()))
            .then_with(|| a.route_index.cmp(&b.route_index))
    });

    let mut seen: HashSet<(String, String, String)> = HashSet::new();
    let mut grouped: Vec<(String, Vec<PickerOption>)> = Vec::new();
    for (group_label, option) in candidates {
        let dedupe_key = (
            option.provider.to_lowercase(),
            group_label.to_lowercase(),
            option.label.to_lowercase(),
        );
        if !seen.insert(dedupe_key) {
            continue;
        }
        match grouped
            .iter_mut()
            .find(|(label, _)| *label == group_label)
        {
            Some((_, options)) => options.push(option),
            None => grouped.push((group_label, vec![option])),
        }
    }

    // Swarm-capable sub-groups first, then alphabetical; `Other` always last.
    grouped.sort_by(|(label_a, options_a), (label_b, options_b)| {
        let a_other = is_other_group(label_a);
        let b_other = is_other_group(label_b);
        let a_swarm = options_a.iter().any(|option| option.supports_swarm);
        let b_swarm = options_b.iter().any(|option| option.supports_swarm);
        a_other
            .cmp(&b_other)
            .then_with(|| b_swarm.cmp(&a_swarm))
            .then_with(|| label_a.to_lowercase().cmp(&label_b.to_lowercase()))
            .then_with(|| label_a.cmp(label_b))
    });

    let groups: Vec<PickerGroup> = grouped
        .into_iter()
        .map(|(label, options)| PickerGroup { label, options })
        .collect();
    let mut has_swarm = false;
    let mut has_acp = false;
    let mut has_plain = false;
    for option in groups.iter().flat_map(|group| group.options.iter()) {
        if option.supports_swarm {
            has_swarm = true;
        } else if option.is_acp {
            has_acp = true;
        } else {
            has_plain = true;
        }
    }
    let all_swarm = !groups.is_empty() && !has_acp && !has_plain;
    let show_markers = u8::from(has_swarm) + u8::from(has_acp) + u8::from(has_plain) > 1;

    PickerLayout {
        tabs,
        show_tabs,
        groups,
        all_swarm,
        show_markers,
    }
}

/// Routes for the grouped picker. Falls back to the legacy available-model list
/// and the offline screenshot fixture so both pickers always share one model.
fn picker_routes(context: &OrchestrationContext) -> Vec<OrchestrationModelOption> {
    if !context.model_routes.is_empty() {
        return context.model_routes.clone();
    }
    if !context.available_models.is_empty() {
        let provider = context.provider.clone().unwrap_or_default();
        let mut seen = HashSet::new();
        return context
            .available_models
            .iter()
            .filter(|model| seen.insert((*model).clone()))
            .map(|model| {
                let bare = jcode_provider_core::explicit_model_provider_prefix(model)
                    .map_or(model.as_str(), |(_, _, bare)| bare)
                    .to_string();
                let supports_swarm = !context.is_acp_managed
                    && crate::effort::ladder(context.provider.as_deref(), Some(model.as_str()))
                        .contains(&"swarm");
                OrchestrationModelOption {
                    spec: model.clone(),
                    model: bare,
                    provider: provider.clone(),
                    supports_swarm,
                    is_acp: context.is_acp_managed,
                }
            })
            .collect();
    }
    if crate::harness::screenshot_mode() {
        return [
            ("claude-opus-4-8", "Anthropic"),
            ("gpt-5.5", "OpenAI"),
            ("gemini-3-pro-preview", "Gemini"),
        ]
        .into_iter()
        .map(|(model, provider)| OrchestrationModelOption {
            spec: model.to_string(),
            model: model.to_string(),
            provider: provider.to_string(),
            supports_swarm: true,
            is_acp: false,
        })
        .collect();
    }
    Vec::new()
}

fn option_matches_saved(saved: Option<&str>, option: &PickerOption) -> bool {
    let Some(saved) = saved.map(str::trim).filter(|value| !value.is_empty()) else {
        return false;
    };
    saved == option.spec || saved == option.model
}

fn header_button(
    id: &'static str,
    label: &'static str,
    action: Option<Arc<dyn Fn(&mut Window, &mut App)>>,
) -> impl IntoElement {
    let theme = Theme::global();
    let mut button = div()
        .id(id)
        .debug_selector(move || id.into())
        .flex_none()
        .px(px(10.))
        .py(px(4.))
        .rounded_full()
        .bg(theme.PANEL_BG)
        .text_color(theme.TEXT_DIM)
        .text_size(crate::ui_scale::px(11.))
        .cursor_pointer()
        .hover(|el| {
            el.bg(Theme::global().ACCENT_DIM)
                .text_color(Theme::global().ACCENT)
        })
        .child(label);
    if let Some(action) = action {
        button = button.on_click(move |_event, window, cx| {
            action(window, cx);
            cx.stop_propagation();
        });
    }
    button
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EffortTarget {
    /// Coordinator (swarm root) shown in Card 1.
    Root,
    /// Execution subagents shown in Card 2.
    Swarm,
    Review,
    Judge,
}

// Compatible superset ladder. `xhigh` and `max` are both listed here;
// `values_for_model` intersects this with the target model's real
// capability ladder (DeepSeek accepts `max` but not `xhigh`; Gemini routes
// accept `xhigh` but not `max`), so each selector only offers rungs the
// serving model accepts. Unknown models keep the full superset.
const REQUIRED_EFFORT_VALUES: &[Option<&'static str>] = &[
    Some("low"),
    Some("medium"),
    Some("high"),
    Some("xhigh"),
    Some("max"),
];

const OPTIONAL_EFFORT_VALUES: &[Option<&'static str>] = &[
    None,
    Some("low"),
    Some("medium"),
    Some("high"),
    Some("xhigh"),
    Some("max"),
];

impl EffortTarget {
    fn values(self) -> &'static [Option<&'static str>] {
        match self {
            Self::Root | Self::Swarm => REQUIRED_EFFORT_VALUES,
            Self::Review | Self::Judge => OPTIONAL_EFFORT_VALUES,
        }
    }

    /// Options this target may actually offer for `provider`/`model`: the
    /// compatible superset intersected with the kernel capability ladder
    /// (`crate::effort::ladder`, the same source the composer picker uses).
    /// An unconfigured or unrecognized model (or one with no effort
    /// control) keeps the superset so existing configs stay selectable.
    fn values_for_model(
        self,
        provider: Option<&str>,
        model: Option<&str>,
    ) -> Vec<Option<&'static str>> {
        let base = self.values();
        let model = model.map(str::trim).filter(|model| !model.is_empty());
        let Some(model) = model else {
            return base.to_vec();
        };
        let ladder = crate::effort::ladder(provider, Some(model));
        let mut filtered: Vec<Option<&'static str>> = if ladder.is_empty() {
            base.to_vec()
        } else {
            base.iter()
                .copied()
                .filter(|value| value.is_none_or(|value| ladder.contains(&value)))
                .collect()
        };
        // Gemini routes top out at `xhigh`; the inferred openai-compatible
        // ladder includes `max` (and unknown routes may report no ladder at
        // all), which Gemini does not accept.
        if model.to_ascii_lowercase().contains("gemini") {
            filtered.retain(|value| *value != Some("max"));
        }
        if filtered.is_empty() {
            base.to_vec()
        } else {
            filtered
        }
    }

    fn debug_prefix(self) -> &'static str {
        match self {
            Self::Root => "orchestration-root-effort",
            Self::Swarm => "orchestration-effort",
            Self::Review => "orchestration-review-effort",
            Self::Judge => "orchestration-judge-effort",
        }
    }

    fn apply(self, panel: &mut Panel, value: Option<&'static str>, cx: &mut Context<Panel>) {
        match self {
            Self::Root => {
                if let Some(effort) = value {
                    panel.set_swarm_root_effort(effort, cx);
                }
            }
            Self::Swarm => {
                if let Some(effort) = value {
                    panel.set_swarm_effort(effort, cx);
                }
            }
            Self::Review => panel.set_review_effort(value, cx),
            Self::Judge => panel.set_judge_effort(value, cx),
        }
    }
}

fn effort_label<'a>(value: Option<&'a str>) -> &'a str {
    match value {
        None => crate::tr("Auto"),
        Some("low") => crate::tr("Low"),
        Some("medium") => crate::tr("Medium"),
        Some("high") => crate::tr("High"),
        Some("xhigh") => crate::tr("XHigh"),
        Some("max") => crate::tr("Max"),
        Some(other) => other,
    }
}

fn effort_tooltip(value: Option<&'static str>) -> &'static str {
    match value {
        None => crate::tr("Follow subagent or model default"),
        Some("low") => crate::tr("Low (fast / cheap)"),
        Some("medium") => crate::tr("Medium (balanced)"),
        Some("high") => crate::tr("High (deep)"),
        Some("xhigh") => crate::tr("XHigh (strongest reasoning)"),
        Some("max") => crate::tr("Max (maximum reasoning)"),
        Some(other) => crate::tr(other),
    }
}

fn effort_debug_suffix(value: Option<&'static str>) -> &'static str {
    value.unwrap_or("auto")
}

struct EffortTooltip(String);

impl Render for EffortTooltip {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let _render_scope = crate::render_stats::scope("EffortTooltip");
        let theme = Theme::global();
        div()
            .max_w(px(320.))
            .p_2()
            .rounded(Theme::radius_card())
            .bg(theme.surface_float_bg())
            .border_1()
            .border_color(theme.surface_float_border())
            .text_size(crate::ui_scale::px(11.))
            .text_color(theme.TEXT_DIM)
            .child(self.0.clone())
    }
}

/// One shared pill row for every role's thinking-effort selector.
fn effort_pill_group(
    target: EffortTarget,
    selected: Option<&str>,
    provider: Option<&str>,
    model: Option<&str>,
    cx: &mut Context<Panel>,
) -> impl IntoElement {
    let theme = Theme::global();
    let prefix = target.debug_prefix();
    let mut group = div().flex().flex_wrap().items_center().gap(px(4.));
    for (index, value) in target.values_for_model(provider, model).iter().enumerate() {
        let value = *value;
        let is_selected = match (selected, value) {
            (None, None) => true,
            (Some(current), Some(option)) => current == option,
            _ => false,
        };
        let suffix = effort_debug_suffix(value);
        let label = effort_label(value);
        let tooltip = effort_tooltip(value);
        let pill = div()
            .id((prefix, index))
            .debug_selector(move || format!("{prefix}-{suffix}"))
            .flex_none()
            .px_2()
            .py(px(2.5))
            .rounded_full()
            .cursor_pointer()
            .text_size(crate::ui_scale::px(11.))
            .bg(if is_selected {
                theme.ACCENT_DIM
            } else {
                theme.PANEL_BG
            })
            .text_color(if is_selected {
                theme.ACCENT
            } else {
                theme.TEXT_DIM
            })
            .hover(|el| {
                el.bg(Theme::global().ACCENT_DIM)
                    .text_color(Theme::global().ACCENT)
            })
            .tooltip(move |_, cx| cx.new(|_| EffortTooltip(tooltip.to_string())).into())
            .on_click(cx.listener(move |this, _event, _window, cx| {
                target.apply(this, value, cx);
            }))
            .child(label);
        group = group.child(pill);
    }
    group
}

fn setting_row(label: &'static str, control: impl IntoElement) -> impl IntoElement {
    let theme = Theme::global();
    div()
        .flex()
        .items_center()
        .justify_between()
        .gap_2()
        .flex_wrap()
        .child(
            div()
                .flex_none()
                .text_size(crate::ui_scale::px(11.5))
                .text_color(theme.TEXT)
                .child(label),
        )
        .child(control)
}

fn render_model_setting_row(
    role: AgentRole,
    label: &'static str,
    config: &SwarmConfigState,
    context: &OrchestrationContext,
    picking_role: Option<AgentRole>,
    picker_provider: Option<&str>,
    picker_show_all_providers: bool,
    picker_scroll: &ScrollHandle,
    cx: &mut Context<Panel>,
) -> impl IntoElement {
    let theme = Theme::global();
    let current = config.model(role).cloned();
    let value = match current.as_deref() {
        Some(model) => format!("{} ▾", model_display_name(model)),
        None => crate::tr("Follow main model ▾").to_string(),
    };
    let open = picking_role == Some(role);
    let selector = div()
        .id(role.pick_selector())
        .debug_selector(move || role.pick_selector().into())
        .flex_none()
        .px(px(10.))
        .py(px(4.))
        .rounded_full()
        .bg(if open {
            theme.ACCENT_DIM
        } else {
            theme.PANEL_BG
        })
        .text_color(if open { theme.ACCENT } else { theme.TEXT })
        .text_size(crate::ui_scale::px(11.))
        .cursor_pointer()
        .hover(|el| {
            el.bg(Theme::global().ACCENT_DIM)
                .text_color(Theme::global().ACCENT)
        })
        .on_click(cx.listener(move |this, _event, _window, cx| {
            this.toggle_role_picker(role, cx);
        }))
        .child(value);
    let mut row = div()
        .flex()
        .flex_col()
        .gap(px(6.))
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap_2()
                .flex_wrap()
                .child(
                    div()
                        .flex_none()
                        .text_size(crate::ui_scale::px(11.5))
                        .text_color(theme.TEXT)
                        .child(label),
                )
                .child(selector),
        );
    if open {
        row = row.child(render_model_options(
            role,
            &current,
            context,
            picker_provider,
            picker_show_all_providers,
            picker_scroll,
            cx,
        ));
    }
    row
}

const COMPACT_PROVIDER_LIMIT: usize = 4;

/// Friendly label for the built-in role names. Custom names configured by
/// the user are shown verbatim; model, effort, access, and description always
/// come from config.
fn governance_toggle_pill(
    id: &'static str,
    enabled: bool,
    on_click: impl Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    let theme = Theme::global();
    div()
        .id(id)
        .debug_selector(move || id.into())
        .flex_none()
        .px(px(10.))
        .py(px(4.))
        .rounded_full()
        .bg(if enabled {
            theme.ACCENT_DIM
        } else {
            theme.PANEL_BG
        })
        .text_color(if enabled {
            theme.ACCENT
        } else {
            theme.TEXT_DIM
        })
        .text_size(crate::ui_scale::px(11.))
        .cursor_pointer()
        .hover(|el| {
            el.bg(Theme::global().ACCENT_DIM)
                .text_color(Theme::global().ACCENT)
        })
        .on_click(on_click)
        .child(if jcode_desktop_i18n::is_zh() {
            if enabled { "已开启" } else { "已关闭" }
        } else if enabled {
            "Enabled"
        } else {
            "Disabled"
        })
}

fn emergency_stop_worker_ids(
    sessions: &[LiveSession],
    swarm_worker_ids: &HashSet<String>,
    excluded_main_session_id: Option<&str>,
) -> Vec<String> {
    let excluded = excluded_main_session_id
        .map(str::trim)
        .filter(|id| !id.is_empty());
    let mut seen = HashSet::new();
    let mut targets = Vec::new();
    for session in sessions {
        let id = session.session_id.trim();
        if !session.running || id.is_empty() {
            continue;
        }
        if !swarm_worker_ids.contains(id) {
            continue;
        }
        if excluded == Some(id) {
            continue;
        }
        if seen.insert(id.to_string()) {
            targets.push(id.to_string());
        }
    }
    targets
}

fn worker_budget_label(tokens: Option<u64>) -> &'static str {
    match tokens {
        Some(1_000_000) => "1M",
        Some(2_000_000) => "2M",
        Some(5_000_000) => "5M",
        None | Some(0) => {
            if jcode_desktop_i18n::is_zh() {
                "不限"
            } else {
                "Unlimited"
            }
        }
        Some(_) => "Custom",
    }
}

fn worker_budget_debug_suffix(tokens: Option<u64>) -> &'static str {
    match tokens {
        Some(1_000_000) => "1m",
        Some(2_000_000) => "2m",
        Some(5_000_000) => "5m",
        None | Some(0) => "unlimited",
        Some(_) => "custom",
    }
}

fn workflow_role_display_name(name: &str) -> String {
    if jcode_desktop_i18n::is_zh() {
        let label = match name.trim().to_ascii_lowercase().as_str() {
            "scout" | "researcher" => Some("侦察"),
            "builder" | "worker" | "executor" => Some("执行"),
            "reviewer" => Some("审查"),
            "judge" => Some("验收"),
            "oracle" => Some("顾问"),
            "planner" => Some("规划"),
            "operator" | "ops" => Some("受控运维"),
            _ => None,
        };
        if let Some(label) = label {
            return label.to_string();
        }
    }
    name.to_string()
}

fn workflow_role_default_description(name: &str, zh: bool) -> Option<&'static str> {
    match name.trim().to_ascii_lowercase().as_str() {
        "operator" | "ops" => Some(if zh {
            "受控运维：允许只读排查与经确认的运维变更，高危命令强制审计与确认"
        } else {
            "Controlled ops: read-only diagnostics and confirmed operational changes with mandatory audit"
        }),
        _ => None,
    }
}

fn workflow_role_access_label_localized(access: &str, zh: bool) -> String {
    match normalize_workflow_role_access(access).as_str() {
        "edit" => if zh { "读写" } else { "Can edit files" }.to_string(),
        "verify" => if zh { "验证" } else { "Read + run verification" }.to_string(),
        "ops" => if zh { "受控运维" } else { "Controlled ops" }.to_string(),
        "read_only" => if zh { "只读" } else { "Read-only" }.to_string(),
        _ => access.to_string(),
    }
}

fn workflow_role_access_label(access: &str) -> String {
    workflow_role_access_label_localized(access, jcode_desktop_i18n::is_zh())
}

/// Compact model id for summary rows: keep the model name and any route
/// suffix, drop the provider grouping segment (`opencode-go/foo` -> `foo`).
fn compact_model_display_name(model: &str) -> String {
    let full = model_display_name(model);
    if let Some((body, rest)) = full.split_once(" (") {
        let short = body.rsplit('/').next().unwrap_or(body);
        format!("{short} ({rest}")
    } else {
        full.rsplit('/').next().unwrap_or(full.as_str()).to_string()
    }
}

/// Collapsible row for one user-configured workflow role. Collapsed it shows
/// who the role is in one line; expanding reveals the description, model,
/// effort, and permission boundary.
fn render_workflow_role_setting_row(
    role: &WorkflowRoleState,
    index: usize,
    context: &OrchestrationContext,
    expanded: bool,
    picking_workflow_role: Option<&str>,
    _picking_role: Option<AgentRole>,
    picker_provider: Option<&str>,
    picker_show_all_providers: bool,
    picker_scroll: &ScrollHandle,
    cx: &mut Context<Panel>,
) -> impl IntoElement {
    let theme = Theme::global();
    let role_title = workflow_role_display_name(&role.name);
    let access_label = workflow_role_access_label(&role.access);
    let current = role.model.clone();
    let model_summary = match current.as_deref() {
        Some(model) => compact_model_display_name(model),
        None => crate::tr("Follow swarm default").to_string(),
    };
    let effort_summary = effort_label(role.effort.as_deref());
    let open = expanded && picking_workflow_role == Some(role.name.as_str());
    let selected_label = match current.as_deref() {
        Some(model) => format!("{} ▾", compact_model_display_name(model)),
        None => crate::tr("Follow swarm default ▾").to_string(),
    };
    let name_for_click = role.name.clone();
    let toggle_name = role.name.clone();
    let selector = div()
        .id(format!("orchestration-workflow-role-model-{}", role.name))
        .debug_selector({
            let name = role.name.clone();
            move || format!("orchestration-workflow-role-model-{name}")
        })
        .flex_none()
        .px(px(10.))
        .py(px(4.))
        .rounded_full()
        .bg(if open {
            theme.ACCENT_DIM
        } else {
            theme.PANEL_BG
        })
        .text_color(if open { theme.ACCENT } else { theme.TEXT })
        .text_size(crate::ui_scale::px(11.))
        .cursor_pointer()
        .hover(|el| {
            el.bg(Theme::global().ACCENT_DIM)
                .text_color(Theme::global().ACCENT)
        })
        .on_click(cx.listener(move |this, _event, _window, cx| {
            this.toggle_workflow_role_picker(name_for_click.clone(), cx);
        }))
        .child(selected_label);

    let summary = div()
        .id(format!("orchestration-workflow-role-toggle-{}", role.name))
        .debug_selector({
            let name = role.name.clone();
            move || format!("orchestration-workflow-role-toggle-{name}")
        })
        .flex()
        .items_center()
        .gap_2()
        .flex_wrap()
        .px_2p5()
        .py_1()
        .rounded_full()
        .bg(theme.surface_pill_bg(expanded))
        .border_1()
        .border_color(theme.surface_pill_border(expanded))
        .cursor_pointer()
        .hover(|el| el.bg(Theme::global().ACCENT_DIM))
        .on_click(cx.listener(move |this, _event, _window, cx| {
            this.toggle_workflow_role_expanded(toggle_name.clone(), cx);
        }))
        .child(
            div()
                .flex_none()
                .text_size(crate::ui_scale::px(11.5))
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.TEXT)
                .child(role_title),
        )
        .child(
            div()
                .flex_none()
                .px_2()
                .py(px(1.))
                .rounded_full()
                .bg(theme.HEADER_BG)
                .text_size(crate::ui_scale::px(9.5))
                .text_color(theme.TEXT_DIM)
                .child(access_label),
        )
        .child(
            div()
                .flex_none()
                .text_size(crate::ui_scale::px(10.5))
                .text_color(theme.TEXT_DIM)
                .child(model_summary),
        )
        .child(
            div()
                .flex_none()
                .text_size(crate::ui_scale::px(10.5))
                .text_color(theme.TEXT_DIM)
                .child(format!("· {effort_summary}")),
        )
        .child(disclosure_triangle(
            expanded,
            if expanded { theme.ACCENT } else { theme.TEXT_DIM },
        ));

    let mut row = div()
        .debug_selector({
            let name = role.name.clone();
            move || format!("orchestration-workflow-role-{name}")
        })
        .flex()
        .flex_col()
        .gap(px(6.))
        .py(px(1.))
        .child(summary);
    if expanded {
        let description = role
            .description
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
            .or_else(|| {
                workflow_role_default_description(&role.name, jcode_desktop_i18n::is_zh())
                    .map(str::to_string)
            });
        let role_name_for_option = role.name.clone();
        let role_name_for_access = role.name.clone();
        let role_name_for_debug = role.name.clone();
        let normalized_access = normalize_workflow_role_access(&role.access);
        let mut access_pills = div().flex().flex_wrap().items_center().gap(px(4.));
        for access_value in WORKFLOW_ROLE_ACCESS_OPTIONS.iter().copied() {
            let selected = normalized_access == access_value;
            let role_name_click = role_name_for_access.clone();
            let role_name_debug = role_name_for_access.clone();
            let pill_label = workflow_role_access_label(access_value);
            access_pills = access_pills.child(
                div()
                    .id(format!(
                        "orchestration-workflow-role-access-{role_name_debug}-{access_value}"
                    ))
                    .debug_selector(move || {
                        format!(
                            "orchestration-workflow-role-access-{role_name_debug}-{access_value}"
                        )
                    })
                    .flex_none()
                    .px_2()
                    .py(px(2.5))
                    .rounded_full()
                    .cursor_pointer()
                    .text_size(crate::ui_scale::px(10.5))
                    .bg(if selected {
                        theme.ACCENT_DIM
                    } else {
                        theme.PANEL_BG
                    })
                    .text_color(if selected {
                        theme.ACCENT
                    } else {
                        theme.TEXT_DIM
                    })
                    .hover(|el| {
                        el.bg(Theme::global().ACCENT_DIM)
                            .text_color(Theme::global().ACCENT)
                    })
                    .on_click(cx.listener(move |this, _event, _window, cx| {
                        this.set_workflow_role_access(role_name_click.clone(), access_value, cx);
                    }))
                    .child(pill_label),
            );
        }
        let mut details = div()
            .flex()
            .flex_col()
            .gap_2()
            .pl(px(6.0))
            .when_some(description, |el, description| {
                el.child(
                    div()
                        .text_size(crate::ui_scale::px(10.5))
                        .text_color(theme.TEXT_DIM)
                        .child(description),
                )
            })
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .flex_wrap()
                    .child(
                        div()
                            .flex_none()
                            .text_size(crate::ui_scale::px(10.5))
                            .text_color(theme.TEXT_DIM)
                            .child(crate::tr("Model")),
                    )
                    .child(selector),
            );
        if open {
            details = details.child(render_workflow_role_model_options(
                role.name.clone(),
                index,
                &current,
                context,
                picker_provider,
                picker_show_all_providers,
                picker_scroll,
                cx,
            ));
        }
        row = row.child(details.child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .flex_wrap()
                .child(
                    div()
                        .flex_none()
                        .text_size(crate::ui_scale::px(10.5))
                        .text_color(theme.TEXT_DIM)
                        .child(if jcode_desktop_i18n::is_zh() {
                            "权限边界"
                        } else {
                            "Access"
                        }),
                )
                .child(access_pills),
        ).child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .flex_wrap()
                .child(
                    div()
                        .flex_none()
                        .text_size(crate::ui_scale::px(10.5))
                        .text_color(theme.TEXT_DIM)
                        .child(crate::tr("Thinking effort")),
                )
                .child(workflow_role_effort_pills(
                    &role_name_for_option,
                    role.effort.as_deref(),
                    role.model.as_deref(),
                    cx,
                )),
        ).child(
            div()
                .text_size(crate::ui_scale::px(9.5))
                .text_color(theme.TEXT_FAINT)
                .child(format!(
                    "{}: {}",
                    crate::tr("Config name"),
                    role_name_for_debug
                )),
        ));
    }
    row
}

/// Effort options a workflow role card may offer for its configured model:
/// the optional ladder filtered by the model capability ladder (same logic
/// as the main/advanced selectors). Unconfigured roles keep the superset.
fn workflow_role_effort_values(model: Option<&str>) -> Vec<Option<&'static str>> {
    EffortTarget::Review.values_for_model(None, model)
}

fn workflow_role_effort_pills(
    role_name: &str,
    selected: Option<&str>,
    model: Option<&str>,
    cx: &mut Context<Panel>,
) -> impl IntoElement {
    let theme = Theme::global();
    let mut group = div().flex().flex_wrap().items_center().gap(px(4.));
    let values = workflow_role_effort_values(model);
    // A previously saved effort the current model no longer accepts stays
    // visible as a read-only current value; it cannot be re-selected, and
    // picking any offered rung replaces it.
    if let Some(current) = selected
        .filter(|current| !values.iter().any(|value| value.is_some_and(|v| v == *current)))
    {
        let current = current.to_string();
        let label = effort_label(Some(&current)).to_string();
        let role_for_debug = role_name.to_string();
        group = group.child(
            div()
                .id(format!("orchestration-workflow-role-effort-{role_name}-current"))
                .debug_selector(move || {
                    format!("orchestration-workflow-role-effort-{role_for_debug}-{current}")
                })
                .flex_none()
                .px_2()
                .py(px(2.5))
                .rounded_full()
                .text_size(crate::ui_scale::px(11.))
                .bg(theme.ACCENT_DIM)
                .text_color(theme.ACCENT)
                .child(label),
        );
    }
    for (index, value) in values.iter().enumerate() {
        let value = *value;
        let is_selected = match (selected, value) {
            (None, None) => true,
            (Some(current), Some(option)) => current == option,
            _ => false,
        };
        let suffix = effort_debug_suffix(value);
        let label = effort_label(value);
        let role_for_debug = role_name.to_string();
        let role_for_click = role_name.to_string();
        let pill = div()
            .id(format!("orchestration-workflow-role-effort-{role_name}-{index}"))
            .debug_selector(move || {
                format!("orchestration-workflow-role-effort-{role_for_debug}-{suffix}")
            })
            .flex_none()
            .px_2()
            .py(px(2.5))
            .rounded_full()
            .cursor_pointer()
            .text_size(crate::ui_scale::px(11.))
            .bg(if is_selected {
                theme.ACCENT_DIM
            } else {
                theme.PANEL_BG
            })
            .text_color(if is_selected {
                theme.ACCENT
            } else {
                theme.TEXT_DIM
            })
            .hover(|el| {
                el.bg(Theme::global().ACCENT_DIM)
                    .text_color(Theme::global().ACCENT)
            })
            .on_click(cx.listener(move |this, _event, _window, cx| {
                this.set_workflow_role_effort(role_for_click.clone(), value, cx);
            }))
            .child(label);
        group = group.child(pill);
    }
    group
}

fn workflow_role_model_option_pill(
    role_name: String,
    role_index: usize,
    option_index: usize,
    model: Option<String>,
    option: Option<&PickerOption>,
    default_label: String,
    selected: bool,
    show_markers: bool,
    cx: &mut Context<Panel>,
) -> impl IntoElement {
    let theme = Theme::global();
    let mut label = match option {
        Some(option) => {
            let mut label = option.label.clone();
            if show_markers {
                if option.supports_swarm {
                    label.push_str(if jcode_desktop_i18n::is_zh() {
                        " · 可编排"
                    } else {
                        " · Swarm"
                    });
                } else if option.is_acp {
                    label.push_str(" · ACP");
                }
            }
            if let Some(provider) = &option.provider_suffix {
                label.push_str(&format!(" ({provider})"));
            }
            label
        }
        None => default_label,
    };
    if option.is_none() {
        label.push_str("");
    }
    let role_for_debug = role_name.clone();
    let role_for_click = role_name.clone();
    let mut pill = div()
        .id(format!(
            "orchestration-workflow-model-option-{role_name}-{option_index}"
        ))
        .debug_selector(move || {
            format!("orchestration-workflow-model-option-{role_for_debug}-{option_index}")
        })
        .flex_none()
        .px_2()
        .py(px(2.5))
        .rounded_full()
        .cursor_pointer()
        .text_size(crate::ui_scale::px(11.))
        .bg(if selected {
            theme.ACCENT_DIM
        } else {
            theme.HEADER_BG
        })
        .text_color(if selected { theme.ACCENT } else { theme.TEXT_DIM })
        .hover(|el| {
            el.bg(Theme::global().ACCENT_DIM)
                .text_color(Theme::global().ACCENT)
        })
        .on_click(cx.listener(move |this, _event, _window, cx| {
            this.select_workflow_role_model(role_for_click.clone(), model.clone(), cx);
            cx.stop_propagation();
        }))
        .child(label);
    if selected {
        pill = pill.border_1().border_color(theme.ACCENT);
    }
    let _ = role_index;
    pill
}

fn render_workflow_role_model_options(
    role_name: String,
    role_index: usize,
    current: &Option<String>,
    context: &OrchestrationContext,
    picker_provider: Option<&str>,
    picker_show_all_providers: bool,
    picker_scroll: &ScrollHandle,
    cx: &mut Context<Panel>,
) -> impl IntoElement {
    let theme = Theme::global();
    let routes = picker_routes(context);
    let layout = build_picker_layout(&routes, context.provider.as_deref(), picker_provider);
    let debug_name = role_name.clone();
    let mut container = div()
        .debug_selector(move || format!("orchestration-workflow-role-picker-{debug_name}"))
        .flex()
        .flex_col()
        .gap(px(6.))
        .p_2()
        .rounded(Theme::radius_card())
        .bg(theme.surface_float_bg())
        .border_1()
        .border_color(theme.surface_float_border())
        .on_mouse_down_out(cx.listener(|this, _, _, cx| {
            this.close_orchestration_pickers(cx);
        }));
    container = container.child(
        div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(4.))
            .child(workflow_role_model_option_pill(
                role_name.clone(),
                role_index,
                0,
                None,
                None,
                crate::tr("Follow swarm default (inherit)").to_string(),
                current.is_none(),
                false,
                cx,
            )),
    );
    if routes.is_empty() {
        return container.child(
            div()
                .text_size(crate::ui_scale::px(10.5))
                .text_color(theme.TEXT_FAINT)
                .child(crate::tr(
                    "Pick a model from an open conversation first, or use Accounts on the left to configure models.",
                )),
        );
    }
    if layout.show_tabs || layout.all_swarm {
        container = container.child(render_picker_header(
            &layout,
            "workflow",
            picker_show_all_providers,
            cx,
        ));
    }
    let show_markers = layout.show_markers;
    let role_for_scroll = role_name.clone();
    let current_for_scroll = current.clone();
    let scroll = picker_scroll_body(
        gpui::ElementId::from(format!("orchestration-workflow-role-picker-scroll-{role_name}")),
        format!("orchestration-workflow-role-picker-scroll-{role_name}"),
        &layout,
        picker_scroll,
        "orchestration-role-picker-scrollbar",
        cx,
        move |option, cx| {
            let selected = option_matches_saved(current_for_scroll.as_deref(), option);
            let option_index = option.route_index + 1;
            workflow_role_model_option_pill(
                role_for_scroll.clone(),
                role_index,
                option_index,
                Some(option.spec.clone()),
                Some(option),
                String::new(),
                selected,
                show_markers,
                cx,
            )
            .into_any_element()
        },
    );
    container.child(scroll)
}

fn configured_provider_ids() -> Vec<String> {
    if cfg!(test) {
        return Vec::new();
    }
    jcode_base::config::config()
        .providers
        .keys()
        .cloned()
        .collect()
}

fn is_primary_provider_tab(tab: &ProviderTab, configured: &[String]) -> bool {
    const PRIMARY: &[&str] = &[
        "openai",
        "anthropic",
        "claude",
        "antigravity",
        "openrouter",
        "deepseek",
        "gemini",
        "z.ai",
    ];
    let key = tab.key.to_lowercase();
    let label = tab.label.to_lowercase();
    PRIMARY
        .iter()
        .any(|name| key.contains(name) || label.contains(name))
        || configured.iter().any(|id| {
            let id = id.to_lowercase();
            key == id || label.starts_with(&id)
        })
}

fn compact_provider_tabs(layout: &PickerLayout) -> Vec<usize> {
    let mut selected = vec![false; layout.tabs.len()];
    let mut named = 0usize;
    for (index, tab) in layout.tabs.iter().enumerate() {
        if tab.key == ALL_PROVIDERS || tab.active || index == 0 {
            selected[index] = true;
            if tab.key != ALL_PROVIDERS {
                named += 1;
            }
        }
    }
    let configured = configured_provider_ids();
    for (index, tab) in layout.tabs.iter().enumerate() {
        if named >= COMPACT_PROVIDER_LIMIT {
            break;
        }
        if selected[index] || tab.key == ALL_PROVIDERS {
            continue;
        }
        if is_primary_provider_tab(tab, &configured) {
            selected[index] = true;
            named += 1;
        }
    }
    for (index, tab) in layout.tabs.iter().enumerate() {
        if named >= COMPACT_PROVIDER_LIMIT {
            break;
        }
        if selected[index] || tab.key == ALL_PROVIDERS {
            continue;
        }
        selected[index] = true;
        named += 1;
    }
    selected
        .into_iter()
        .enumerate()
        .filter_map(|(index, chosen)| chosen.then_some(index))
        .collect()
}

fn picker_toggle_pill(
    namespace: &'static str,
    label: String,
    cx: &mut Context<Panel>,
) -> impl IntoElement {
    let theme = Theme::global();
    div()
        .id(format!("orchestration-picker-more-providers-{namespace}"))
        .debug_selector(move || format!("orchestration-picker-more-providers-{namespace}"))
        .flex_none()
        .px_2()
        .py(px(2.))
        .rounded_full()
        .cursor_pointer()
        .text_size(crate::ui_scale::px(10.5))
        .font_weight(FontWeight::MEDIUM)
        .bg(theme.HEADER_BG)
        .text_color(theme.TEXT_DIM)
        .hover(|el| {
            el.bg(Theme::global().ACCENT_DIM)
                .text_color(Theme::global().ACCENT)
        })
        .on_click(cx.listener(|this, _event, _window, cx| {
            this.toggle_picker_all_providers(cx);
            cx.stop_propagation();
        }))
        .child(label)
}

fn render_picker_header(
    layout: &PickerLayout,
    namespace: &'static str,
    show_all_providers: bool,
    cx: &mut Context<Panel>,
) -> impl IntoElement {
    let theme = Theme::global();
    let mut bar = div()
        .debug_selector(move || format!("orchestration-picker-header-{namespace}"))
        .flex()
        .items_center()
        .flex_wrap()
        .gap(px(4.));
    if layout.show_tabs {
        let compact = !show_all_providers && layout.tabs.len() > 5;
        let visible: Vec<usize> = if compact {
            compact_provider_tabs(layout)
        } else {
            (0..layout.tabs.len()).collect()
        };
        let hidden_count = layout.tabs.len().saturating_sub(visible.len());
        for index in visible {
            let tab = &layout.tabs[index];
            let active = tab.active;
            let key = tab.key.clone();
            let pill = div()
                .id(format!("orchestration-picker-provider-{namespace}-{index}"))
                .debug_selector(move || {
                    format!("orchestration-picker-provider-{namespace}-{index}")
                })
                .flex_none()
                .px_2()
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
                .hover(|el| {
                    el.bg(Theme::global().ACCENT_DIM)
                        .text_color(Theme::global().ACCENT)
                })
                .on_click(cx.listener(move |this, _event, _window, cx| {
                    this.set_picker_provider(Some(key.clone()), cx);
                    cx.stop_propagation();
                }))
                .child(tab.label.clone());
            bar = bar.child(pill);
        }
        if compact {
            let label = if jcode_desktop_i18n::is_zh() {
                format!("+ 更多 ({hidden_count}) ▾")
            } else {
                format!("+ {hidden_count} more ▾")
            };
            bar = bar.child(picker_toggle_pill(namespace, label, cx));
        } else if show_all_providers && layout.tabs.len() > 5 {
            let label = if jcode_desktop_i18n::is_zh() {
                "收起 ▴".to_string()
            } else {
                "Less ▴".to_string()
            };
            bar = bar.child(picker_toggle_pill(namespace, label, cx));
        }
    }
    if layout.all_swarm {
        bar = bar.child(
            div()
                .debug_selector(move || format!("orchestration-picker-swarm-badge-{namespace}"))
                .flex_none()
                .px_2()
                .py(px(2.))
                .rounded_full()
                .bg(theme.HEADER_BG)
                .text_size(crate::ui_scale::px(10.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.OK)
                .child(crate::tr("✓ Swarm supported")),
        );
    }
    bar
}

fn picker_pill_label(
    theme: &'static Theme,
    option: &PickerOption,
    show_swarm_markers: bool,
) -> impl IntoElement {
    let mut label = option.label.clone();
    if show_swarm_markers {
        if option.supports_swarm {
            label.push_str(if jcode_desktop_i18n::is_zh() {
                " · 可编排"
            } else {
                " · Swarm"
            });
        } else if option.is_acp {
            label.push_str(" · ACP");
        }
    }
    let mut content = div().flex().items_center().gap(px(3.)).child(label);
    if let Some(provider) = &option.provider_suffix {
        content = content.child(
            div()
                .text_size(crate::ui_scale::px(9.5))
                .text_color(theme.TEXT_FAINT)
                .child(format!("({provider})")),
        );
    }
    content
}

fn picker_scroll_body(
    id: gpui::ElementId,
    debug_id: String,
    layout: &PickerLayout,
    picker_scroll: &ScrollHandle,
    scrollbar_selector: &'static str,
    cx: &mut Context<Panel>,
    mut render_option: impl FnMut(&PickerOption, &mut Context<Panel>) -> gpui::AnyElement,
) -> impl IntoElement {
    let theme = Theme::global();
    // The list clips its own content and tracks a persistent handle. Wheel input
    // is consumed here even at the scroll bounds, so the surrounding
    // `orchestration-list` never scrolls while the cursor is over the picker.
    let mut scroll = div()
        .id(id)
        .debug_selector(move || debug_id)
        .flex()
        .flex_col()
        .gap(px(6.))
        .w_full()
        .min_h_0()
        .max_h(px(MODEL_PICKER_MAX_HEIGHT))
        .overflow_hidden()
        .track_scroll(picker_scroll)
        .pr(px(crate::scrollbar::GUTTER))
        .on_scroll_wheel(cx.listener(
            |this, event: &gpui::ScrollWheelEvent, window, cx| {
                if crate::ui_scale::is_zoom_modifier(event.modifiers) { return; }
                let handle = this.current_runtime(cx).picker_scroll;
                let max = f32::from(handle.max_offset().y).max(0.0);
                let dy = f32::from(event.delta.pixel_delta(window.line_height()).y);
                let old = f32::from(handle.offset().y);
                let next = (old + dy).clamp(-max, 0.0);
                if (next - old).abs() > 0.01 {
                    handle.set_offset(gpui::point(px(0.0), px(next)));
                    cx.notify();
                }
                cx.stop_propagation();
            },
        ));
    for group in &layout.groups {
        let mut group_box = div()
            .flex()
            .flex_col()
            .gap(px(3.))
            .child(
                div()
                    .text_size(crate::ui_scale::px(10.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme.TEXT_FAINT)
                    .child(group.label.clone()),
            );
        let mut row = div().flex().flex_wrap().items_center().gap(px(4.));
        for option in &group.options {
            row = row.child(render_option(option, cx));
        }
        group_box = group_box.child(row);
        scroll = scroll.child(group_box);
    }
    div()
        .relative()
        .w_full()
        .min_h_0()
        .child(scroll)
        .child(crate::scrollbar::vertical(
            picker_scroll,
            scrollbar_selector,
        ))
}

fn render_model_options(
    role: AgentRole,
    current: &Option<String>,
    context: &OrchestrationContext,
    picker_provider: Option<&str>,
    picker_show_all_providers: bool,
    picker_scroll: &ScrollHandle,
    cx: &mut Context<Panel>,
) -> impl IntoElement {
    let theme = Theme::global();
    let routes = picker_routes(context);
    let layout = build_picker_layout(&routes, context.provider.as_deref(), picker_provider);
    let mut container = div()
        .debug_selector(move || format!("orchestration-role-picker-{}", role.key()))
        .flex()
        .flex_col()
        .gap(px(6.))
        .p_2()
        .rounded(Theme::radius_card())
        .bg(theme.surface_float_bg())
        .border_1()
        .border_color(theme.surface_float_border())
        .on_mouse_down_out(cx.listener(|this, _, _, cx| {
            this.close_orchestration_pickers(cx);
        }));
    container = container.child(
        div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(4.))
            .child(model_option_pill(
                role,
                0,
                crate::tr("Follow main model (default)").to_string(),
                current.is_none(),
                None,
                cx,
            )),
    );
    if routes.is_empty() {
        return container.child(
            div()
                .text_size(crate::ui_scale::px(10.5))
                .text_color(theme.TEXT_FAINT)
                .child(crate::tr(
                    "Pick a model from an open conversation first, or use Accounts on the left to configure models.",
                )),
        );
    }
    if layout.show_tabs || layout.all_swarm {
        container = container.child(render_picker_header(
            &layout,
            role.key(),
            picker_show_all_providers,
            cx,
        ));
    }
    let show_markers = layout.show_markers;
    let scroll = picker_scroll_body(
        gpui::ElementId::from(("orchestration-role-picker-scroll", role.index())),
        format!("orchestration-role-picker-scroll-{}", role.key()),
        &layout,
        picker_scroll,
        "orchestration-role-picker-scrollbar",
        cx,
        |option, cx| {
            let selected = option_matches_saved(current.as_deref(), option);
            role_picker_option_pill(role, option, selected, show_markers, cx).into_any_element()
        },
    );
    container.child(scroll)
}

fn role_picker_option_pill(
    role: AgentRole,
    option: &PickerOption,
    selected: bool,
    show_swarm_markers: bool,
    cx: &mut Context<Panel>,
) -> impl IntoElement {
    let theme = Theme::global();
    let debug_role = role.key();
    let debug_index = option.route_index + 1;
    let model = option.spec.clone();
    let mut pill = div()
        .id((
            "orchestration-model-option",
            role.index() * 100_000 + debug_index,
        ))
        .debug_selector(move || format!("orchestration-model-option-{debug_role}-{debug_index}"))
        .flex_none()
        .px_2()
        .py(px(2.5))
        .rounded_full()
        .cursor_pointer()
        .text_size(crate::ui_scale::px(11.))
        .bg(if selected {
            theme.ACCENT_DIM
        } else {
            theme.HEADER_BG
        })
        .text_color(if selected { theme.ACCENT } else { theme.TEXT_DIM })
        .hover(|el| {
            el.bg(Theme::global().ACCENT_DIM)
                .text_color(Theme::global().ACCENT)
        })
        .on_click(cx.listener(move |this, _event, _window, cx| {
            this.select_role_model(role, Some(model.clone()), cx);
            cx.stop_propagation();
        }))
        .child(picker_pill_label(theme, option, show_swarm_markers));
    if selected {
        pill = pill.border_1().border_color(theme.ACCENT);
    }
    pill
}

fn switch_to_swarm_model_pill(cx: &mut Context<Panel>) -> impl IntoElement {
    let theme = Theme::global();
    div()
        .id("orchestration-switch-swarm-model")
        .debug_selector(|| "orchestration-switch-swarm-model".into())
        .flex_none()
        .px(px(10.))
        .py(px(4.))
        .rounded_full()
        .bg(theme.ACCENT)
        .text_color(theme.BG)
        .text_size(crate::ui_scale::px(11.))
        .font_weight(FontWeight::MEDIUM)
        .cursor_pointer()
        .hover(|el| {
            el.bg(Theme::global().ACCENT_DIM)
                .text_color(Theme::global().ACCENT)
        })
        .on_click(cx.listener(|this, _event, _window, cx| {
            this.toggle_main_model_picker(cx);
            cx.stop_propagation();
        }))
        .child(crate::tr("Switch to a swarm-capable model ▾"))
}

fn render_main_model_options(
    context: &OrchestrationContext,
    host: Option<&OrchestrationHost>,
    self_id: EntityId,
    weak_panel: WeakEntity<Panel>,
    picker_provider: Option<&str>,
    picker_show_all_providers: bool,
    picker_scroll: &ScrollHandle,
    cx: &mut Context<Panel>,
) -> impl IntoElement {
    let theme = Theme::global();
    let routes = picker_routes(context);
    let has_swarm = routes.iter().any(|opt| opt.supports_swarm);
    let layout = build_picker_layout(&routes, context.provider.as_deref(), picker_provider);
    let mut picker = div()
        .debug_selector(|| "orchestration-main-model-picker".into())
        .flex()
        .flex_col()
        .gap(px(6.))
        .p_2()
        .rounded(Theme::radius_card())
        .bg(theme.surface_float_bg())
        .border_1()
        .border_color(theme.surface_float_border())
        .on_mouse_down_out(cx.listener(|this, _, _, cx| {
            this.close_orchestration_pickers(cx);
        }));
    if !has_swarm {
        picker = picker.child(
            div()
                .debug_selector(|| "orchestration-main-model-hint".into())
                .text_size(crate::ui_scale::px(10.5))
                .text_color(theme.TEXT_DIM)
                .child(crate::tr(
                    "No direct Swarm-capable models connected yet (e.g. OpenAI / Claude / OpenRouter / DeepSeek). Add one via Accounts on the left.",
                )),
        );
    }
    if routes.is_empty() {
        return picker.child(
            div()
                .text_size(crate::ui_scale::px(10.5))
                .text_color(theme.TEXT_FAINT)
                .child(crate::tr(
                    "Pick a model from an open conversation first, or use Accounts on the left to configure models.",
                )),
        );
    }
    if layout.show_tabs || layout.all_swarm {
        picker = picker.child(render_picker_header(
            &layout,
            "main",
            picker_show_all_providers,
            cx,
        ));
    }
    let select = host.map(|host| host.select_main_model.clone());
    let show_markers = layout.show_markers;
    let scroll = picker_scroll_body(
        gpui::ElementId::from("orchestration-model-picker-scroll"),
        "orchestration-model-picker-scroll".to_string(),
        &layout,
        picker_scroll,
        "orchestration-main-picker-scrollbar",
        cx,
        |option, _cx| {
            let supports_swarm = option.supports_swarm;
            let is_acp = option.is_acp;
            let route_index = option.route_index;
            let mut pill = div()
                .id(("orchestration-main-model-option", route_index))
                .debug_selector(move || format!("orchestration-main-model-option-{route_index}"))
                .flex_none()
                .px_2()
                .py(px(2.5))
                .rounded_full()
                .cursor_pointer()
                .text_size(crate::ui_scale::px(11.))
                .bg(if supports_swarm {
                    theme.ACCENT_DIM
                } else {
                    theme.HEADER_BG
                })
                .text_color(if supports_swarm {
                    theme.ACCENT
                } else if is_acp {
                    theme.TEXT_FAINT
                } else {
                    theme.TEXT_DIM
                })
                .hover(|el| {
                    el.bg(Theme::global().ACCENT_DIM)
                        .text_color(Theme::global().ACCENT)
                })
                .child(picker_pill_label(theme, option, show_markers));
            if supports_swarm {
                pill = pill.border_1().border_color(theme.ACCENT);
            }
            if let Some(select) = select.clone() {
                let spec = option.spec.clone();
                let name = model_display_name(&option.spec);
                let weak_panel = weak_panel.clone();
                // Plain on_click: never hold a Panel lease while calling host.select_main_model.
                pill = pill.on_click(move |_event, _window, cx| {
                    let notice = if jcode_desktop_i18n::is_zh() {
                        format!("已切换主模型为 {name}（后台生效中）")
                    } else {
                        format!("Switching main model to {name}…")
                    };
                    update_runtime(self_id, |runtime| {
                        runtime.picking_main_model = false;
                        runtime.picker_provider = None;
                        runtime.picker_show_all_providers = false;
                        runtime
                            .picker_scroll
                            .set_offset(gpui::point(px(0.), px(0.)));
                        runtime.main_notice = Some(Notice { ok: true, text: notice });
                    });
                    select(spec.clone(), cx);
                    let _ = weak_panel.update(cx, |_, cx| cx.notify());
                    cx.stop_propagation();
                });
            }
            pill.into_any_element()
        },
    );
    picker.child(scroll)
}

fn model_option_pill(
    role: AgentRole,
    index: usize,
    label: String,
    selected: bool,
    model: Option<String>,
    cx: &mut Context<Panel>,
) -> impl IntoElement {
    let theme = Theme::global();
    let debug_role = role.key();
    div()
        .id(("orchestration-model-option", role.index() * 100_000 + index))
        .debug_selector(move || format!("orchestration-model-option-{debug_role}-{index}"))
        .flex_none()
        .px_2()
        .py(px(2.5))
        .rounded_full()
        .cursor_pointer()
        .text_size(crate::ui_scale::px(11.))
        .bg(if selected {
            theme.ACCENT_DIM
        } else {
            theme.HEADER_BG
        })
        .text_color(if selected { theme.ACCENT } else { theme.TEXT_DIM })
        .hover(|el| {
            el.bg(Theme::global().ACCENT_DIM)
                .text_color(Theme::global().ACCENT)
        })
        .on_click(cx.listener(move |this, _event, _window, cx| {
            this.select_role_model(role, model.clone(), cx);
            cx.stop_propagation();
        }))
        .child(label)
}

fn render_session(
    index: usize,
    session: &LiveSession,
    opener: Option<SessionOpener>,
) -> impl IntoElement {
    let theme = Theme::global();
    let total = session.todos.len();
    let done = session.completed_todos();
    let target = session.as_unfinished();
    let mut card = div()
        .id(("orchestration-session", index))
        .debug_selector(move || format!("orchestration-session-{index}"))
        .px_3()
        .py_2()
        .rounded(Theme::radius_card())
        .bg(theme.surface_panel_bg())
        .border_1()
        .border_color(theme.surface_panel_border())
        .cursor_pointer()
        .hover(|el| el.bg(Theme::global().ACCENT_DIM))
        .on_mouse_down(gpui::MouseButton::Left, move |_event, window, cx| {
            // Routing into the workspace may read this panel. Never hold a
            // Panel update lease while invoking the opener.
            if let Some(open) = &opener {
                open(target.clone(), window, cx);
                cx.stop_propagation();
            }
        })
        .on_mouse_up(gpui::MouseButton::Left, |_event, _window, cx| {
            cx.stop_propagation()
        })
        .flex()
        .flex_col()
        .gap_1()
        .child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .child(status_pill(index, session.running))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_size(crate::ui_scale::px(13.))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.TEXT)
                        .child(session.title.clone()),
                )
                .when(total > 0, |row| {
                    row.child(
                        div()
                            .flex_none()
                            .text_size(crate::ui_scale::px(11.))
                            .text_color(theme.TEXT_DIM)
                            .child(format!("{done}/{total}")),
                    )
                }),
        );
    let role = session_role_name(&session.title);
    let model = session
        .model
        .as_deref()
        .map(str::trim)
        .filter(|model| !model.is_empty())
        .map(compact_model_display_name);
    let effort = session
        .effort
        .as_deref()
        .map(str::trim)
        .filter(|effort| !effort.is_empty())
        .map(|effort| effort_label(Some(effort)));
    if role.is_some() || model.is_some() || effort.is_some() {
        let zh = jcode_desktop_i18n::is_zh();
        let mut meta = div()
            .debug_selector(move || format!("orchestration-session-meta-{index}"))
            .flex()
            .items_center()
            .gap_1()
            .flex_wrap();
        if let Some(role) = role {
            let display = workflow_role_display_name(&role);
            let text = if zh {
                if display != role {
                    format!("角色：{display} ({role})")
                } else {
                    format!("角色：{role}")
                }
            } else {
                format!("Role: {role}")
            };
            meta = meta.child(session_meta_chip(text));
        }
        if let Some(model) = model {
            meta = meta.child(session_meta_chip(format!(
                "{}：{}",
                if zh { "模型" } else { "Model" },
                model
            )));
        }
        if let Some(effort) = effort {
            meta = meta.child(session_meta_chip(format!(
                "{}：{}",
                if zh { "强度" } else { "Effort" },
                effort
            )));
        }
        card = card.child(meta);
    }
    if let Some(dir) = session.working_dir.as_deref() {
        card = card.child(
            div()
                .truncate()
                .text_size(crate::ui_scale::px(10.))
                .text_color(theme.TEXT_FAINT)
                .child(short_dir(dir)),
        );
    }
    if total == 0 {
        return card.child(
            div()
                .text_size(crate::ui_scale::px(11.))
                .text_color(theme.TEXT_FAINT)
                .child(crate::tr("No todos")),
        );
    }
    let mut todos = div().pt_1().flex().flex_col().gap(px(3.));
    for todo in &session.todos {
        todos = todos.child(render_todo(todo));
    }
    card.child(todos)
}

/// Extract the workflow role name from a spawned role worker's session title.
/// Role workers start with `[Role Contract] - Role: <name>` or the localized
/// `[角色约定] - 角色：<name>` prefix; custom titles are left alone.
fn session_role_name(title: &str) -> Option<String> {
    let trimmed = title.trim_start();
    if !(trimmed.starts_with("[Role Contract]") || trimmed.starts_with("[角色约定]")) {
        return None;
    }
    for marker in ["Role:", "角色：", "角色:"] {
        if let Some(index) = trimmed.find(marker) {
            let rest = trimmed[index + marker.len()..].trim_start();
            let role: String = rest
                .chars()
                .take_while(|ch| {
                    !ch.is_whitespace()
                        && !matches!(ch, '(' | '（' | ',' | '，' | '。' | '：' | ':')
                })
                .collect();
            if !role.is_empty() {
                return Some(role);
            }
        }
    }
    None
}

fn session_meta_chip(text: String) -> impl IntoElement {
    let theme = Theme::global();
    div()
        .flex_none()
        .px_2()
        .py(px(1.))
        .rounded_full()
        .bg(theme.PANEL_BG)
        .text_size(crate::ui_scale::px(10.))
        .text_color(theme.TEXT_DIM)
        .child(text)
}

fn status_pill(index: usize, running: bool) -> impl IntoElement {
    let theme = Theme::global();
    let color = if running {
        theme.ACCENT
    } else {
        theme.TEXT_FAINT
    };
    div()
        .debug_selector(move || {
            format!(
                "orchestration-status-{index}-{}",
                if running { "running" } else { "idle" }
            )
        })
        .flex_none()
        .px_2()
        .py(px(1.))
        .rounded_full()
        .bg(theme.surface_pill_bg(running))
        .border_1()
        .border_color(theme.surface_pill_border(running))
        .flex()
        .items_center()
        .text_size(crate::ui_scale::px(10.))
        .text_color(color)
        .child(crate::tr(if running { "running" } else { "idle" }))
}

fn render_todo(todo: &UnfinishedTodo) -> impl IntoElement {
    let theme = Theme::global();
    let status = todo.status.to_ascii_lowercase();
    let (color, text) = match status.as_str() {
        "completed" => (theme.OK, theme.TEXT_FAINT),
        "in_progress" => (theme.ACCENT, theme.TEXT),
        "cancelled" => (theme.TEXT_FAINT, theme.TEXT_FAINT),
        _ => (theme.TEXT_FAINT, theme.TEXT_DIM),
    };
    let filled = matches!(status.as_str(), "completed" | "in_progress");
    div()
        .flex()
        .items_start()
        .gap_2()
        .text_size(crate::ui_scale::px(12.))
        .text_color(text)
        .child(
            div()
                .flex_none()
                .mt(px(2.))
                .size(px(11.))
                .rounded_full()
                .border_1()
                .border_color(color)
                .p(px(2.))
                .when(filled, |marker| {
                    marker.child(div().size_full().rounded_full().bg(color))
                }),
        )
        .child(div().flex_1().min_w_0().child(todo.content.clone()))
}

fn short_dir(dir: &str) -> String {
    crate::platform_dirs::tilde(dir)
}

fn fixture_sessions() -> Vec<LiveSession> {
    let todo = |content: &str, status: &str| UnfinishedTodo {
        content: content.into(),
        status: status.into(),
        group: None,
    };
    vec![
        LiveSession {
            session_id: "session_fox_1789000000000_a".into(),
            title: "Orchestration panel".into(),
            working_dir: Some("/home/user/jcode-desktop".into()),
            running: true,
            todos: vec![
                todo("Load live sessions from presence markers", "completed"),
                todo("Render status pills and todos", "in_progress"),
                todo("Wire shortcut and sidebar action", "pending"),
            ],
            model: Some("agy-cli/gemini-4-neon".into()),
            provider: Some("magpie".into()),
            effort: Some("high".into()),
        },
        LiveSession {
            session_id: "session_owl_1788000000000_b".into(),
            title: "Sidebar spacing".into(),
            working_dir: Some("/home/user/jcode-desktop".into()),
            running: false,
            todos: vec![
                todo("Tighten row spacing", "completed"),
                todo("Fix selection highlight", "completed"),
            ],
            model: None,
            provider: None,
            effort: None,
        },
        LiveSession {
            session_id: "session_elk_1787000000000_c".into(),
            title: "api reviewer".into(),
            working_dir: Some("/home/user/jcode".into()),
            running: true,
            todos: Vec::new(),
            model: Some("opencode-go/muse-ember-1.1".into()),
            provider: Some("magpie".into()),
            effort: Some("high".into()),
        },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn swarm_config_effort_defaults_and_transitions() {
        let mut config = SwarmConfigState::fixture();
        assert_eq!(config.swarm_root_effort, "high");
        assert!(config.strict_coordinator);
        assert_eq!(config.swarm_effort, "low");
        assert_eq!(config.review_effort, None);
        assert_eq!(config.judge_effort, None);

        config.swarm_root_effort = "xhigh".into();
        config.swarm_effort = "xhigh".into();
        config.review_effort = Some("high".into());
        config.judge_effort = Some("low".into());
        assert_eq!(config.swarm_root_effort, "xhigh");
        assert_eq!(config.swarm_effort, "xhigh");
        assert_eq!(config.review_effort.as_deref(), Some("high"));
        assert_eq!(config.judge_effort.as_deref(), Some("low"));

        // Clearing the optional roles returns them to Auto (None).
        config.review_effort = None;
        config.judge_effort = None;
        assert_eq!(config.review_effort, None);
        assert_eq!(config.judge_effort, None);
    }

    #[test]
    fn effort_targets_offer_expected_values_and_selectors() {
        assert_eq!(
            EffortTarget::Root.values(),
            &[
                Some("low"),
                Some("medium"),
                Some("high"),
                Some("xhigh"),
                Some("max")
            ]
        );
        assert_eq!(
            EffortTarget::Swarm.values(),
            &[
                Some("low"),
                Some("medium"),
                Some("high"),
                Some("xhigh"),
                Some("max")
            ]
        );
        assert_eq!(
            EffortTarget::Review.values(),
            &[
                None,
                Some("low"),
                Some("medium"),
                Some("high"),
                Some("xhigh"),
                Some("max")
            ]
        );
        assert_eq!(
            EffortTarget::Judge.values(),
            &[
                None,
                Some("low"),
                Some("medium"),
                Some("high"),
                Some("xhigh"),
                Some("max")
            ]
        );
        assert_eq!(EffortTarget::Root.debug_prefix(), "orchestration-root-effort");
        assert_eq!(EffortTarget::Swarm.debug_prefix(), "orchestration-effort");
        assert_eq!(
            EffortTarget::Review.debug_prefix(),
            "orchestration-review-effort"
        );
        assert_eq!(EffortTarget::Judge.debug_prefix(), "orchestration-judge-effort");
        assert_eq!(effort_debug_suffix(None), "auto");
        assert_eq!(effort_debug_suffix(Some("xhigh")), "xhigh");
    }

    #[test]
    fn effort_values_follow_target_model_capability() {
        // Gemini judge route: exposes `xhigh`, never `max`.
        let judge = EffortTarget::Judge.values_for_model(None, Some("magpie:agy-cli/gemini-4-neon"));
        assert!(judge.contains(&Some("xhigh")), "{judge:?}");
        assert!(!judge.contains(&Some("max")), "{judge:?}");
        // DeepSeek review route: exposes `max`, never `xhigh`.
        let review = EffortTarget::Review
            .values_for_model(Some("deepseek"), Some("deepseek-v4.1-flash"));
        assert!(review.contains(&Some("max")), "{review:?}");
        assert!(!review.contains(&Some("xhigh")), "{review:?}");
        let review_bare = EffortTarget::Review.values_for_model(None, Some("deepseek-v4.1-flash"));
        assert!(review_bare.contains(&Some("max")), "{review_bare:?}");
        assert!(!review_bare.contains(&Some("xhigh")), "{review_bare:?}");
        // Unconfigured: compatible superset keeps both rungs.
        let unknown = EffortTarget::Judge.values_for_model(None, None);
        assert!(unknown.contains(&Some("xhigh")) && unknown.contains(&Some("max")));
    }

    #[test]
    fn workflow_role_effort_values_follow_role_model() {
        // Workflow role cards use the same filtering as the main selectors.
        let gemini = workflow_role_effort_values(Some("magpie:agy-cli/gemini-4-neon"));
        assert!(gemini.contains(&Some("xhigh")), "{gemini:?}");
        assert!(!gemini.contains(&Some("max")), "{gemini:?}");
        let deepseek = workflow_role_effort_values(Some("deepseek-v4.1-flash"));
        assert!(deepseek.contains(&Some("max")), "{deepseek:?}");
        assert!(!deepseek.contains(&Some("xhigh")), "{deepseek:?}");
        // Unconfigured role keeps the compatible superset (incl. Auto).
        let unconfigured = workflow_role_effort_values(None);
        assert!(unconfigured.contains(&None));
        assert!(unconfigured.contains(&Some("xhigh")) && unconfigured.contains(&Some("max")));
    }

    #[test]
    fn effort_labels_and_tooltips_cover_every_level() {
        // Test builds stay on English (see jcode-desktop-i18n locale defaults).
        assert_eq!(effort_label(None), "Auto");
        assert_eq!(effort_label(Some("low")), "Low");
        assert_eq!(effort_label(Some("medium")), "Medium");
        assert_eq!(effort_label(Some("high")), "High");
        assert_eq!(effort_label(Some("xhigh")), "XHigh");
        assert_eq!(effort_label(Some("max")), "Max");
        assert_eq!(
            effort_tooltip(None),
            "Follow subagent or model default"
        );
        assert_eq!(effort_tooltip(Some("low")), "Low (fast / cheap)");
        assert_eq!(effort_tooltip(Some("medium")), "Medium (balanced)");
        assert_eq!(effort_tooltip(Some("high")), "High (deep)");
        assert_eq!(
            effort_tooltip(Some("xhigh")),
            "XHigh (strongest reasoning)"
        );
        assert_eq!(
            effort_tooltip(Some("max")),
            "Max (maximum reasoning)"
        );
    }

    #[test]
    fn operator_ops_access_labels_and_default_description() {
        assert_eq!(normalize_workflow_role_access("ops"), "ops");
        assert_eq!(normalize_workflow_role_access("operator"), "ops");
        assert_eq!(normalize_workflow_role_access("read-only"), "read_only");
        assert_eq!(normalize_workflow_role_access("write"), "edit");

        assert_eq!(workflow_role_access_label_localized("ops", true), "受控运维");
        assert_eq!(
            workflow_role_access_label_localized("ops", false),
            "Controlled ops"
        );
        assert_eq!(
            workflow_role_access_label_localized("read_only", true),
            "只读"
        );
        assert_eq!(
            workflow_role_access_label_localized("verify", true),
            "验证"
        );
        assert_eq!(workflow_role_access_label_localized("edit", true), "读写");

        assert!(workflow_role_default_description("operator", true)
            .is_some_and(|desc| desc.contains("受控运维")));
        assert!(workflow_role_default_description("builder", true).is_none());
    }

    #[test]
    fn orchestration_governance_toml_round_trips_losslessly() {
        let initial = r#"# User comment preserved
[provider]
default_model = "gpt-5.4"

[agents.orchestration]
strict_coordinator = false
custom_flag = "keep-me"

[agents.orchestration.roles.operator]
model = "claude-sonnet"
access = "ops"
"#;
        let mut state = SwarmConfigState::fixture();
        state.workflow_roles = vec![WorkflowRoleState {
            name: "operator".into(),
            model: Some("claude-sonnet".into()),
            effort: None,
            access: "edit".into(),
            description: None,
        }];
        load_orchestration_governance_from_toml(initial, &mut state);
        assert!(!state.strict_coordinator);
        assert_eq!(state.workflow_roles[0].access, "ops");

        state.strict_coordinator = true;
        state.isolate_parallel_worktrees = true;
        state.auto_review = true;
        state.auto_judge = true;
        state.audit_ops_commands = true;
        state.max_worker_budget_tokens = Some(2_000_000);

        let updated = patch_orchestration_governance_toml(initial, &state).unwrap();
        assert!(updated.contains("# User comment preserved"));
        assert!(updated.contains("custom_flag = \"keep-me\""));
        assert!(updated.contains("strict_coordinator = true"));
        assert!(updated.contains("isolate_parallel_worktrees = true"));
        assert!(updated.contains("auto_review = true"));
        assert!(updated.contains("auto_judge = true"));
        assert!(updated.contains("audit_ops_commands = true"));
        assert!(updated.contains("max_worker_budget_tokens = 2000000"));
        assert!(updated.contains("access = \"ops\""));

        // Selecting unlimited persists explicit 0 sentinel and reloads as None.
        state.max_worker_budget_tokens = None;
        let unlimited = patch_orchestration_governance_toml(&updated, &state).unwrap();
        assert!(unlimited.contains("max_worker_budget_tokens = 0"));
        assert!(unlimited.contains("auto_judge = true"));
        assert!(unlimited.contains("access = \"ops\""));

        let mut reloaded = SwarmConfigState::fixture();
        reloaded.auto_judge = false;
        reloaded.max_worker_budget_tokens = Some(2_000_000);
        load_orchestration_governance_from_toml(&unlimited, &mut reloaded);
        assert!(reloaded.auto_judge);
        assert_eq!(reloaded.max_worker_budget_tokens, None);
        assert_eq!(worker_budget_debug_suffix(reloaded.max_worker_budget_tokens), "unlimited");
        assert_eq!(worker_budget_debug_suffix(Some(0)), "unlimited");
    }

    #[test]
    fn emergency_stop_targets_only_running_swarm_workers() {
        let sessions = fixture_sessions();
        let mut workers = HashSet::new();
        workers.insert("session_fox_1789000000000_a".to_string()); // running
        workers.insert("session_owl_1788000000000_b".to_string()); // idle
        workers.insert("session_elk_1787000000000_c".to_string()); // running, excluded as main

        let targets = emergency_stop_worker_ids(
            &sessions,
            &workers,
            Some("session_elk_1787000000000_c"),
        );
        assert_eq!(targets, vec!["session_fox_1789000000000_a".to_string()]);

        // With no active swarm worker IDs, nothing ordinary is ever targeted.
        let empty = emergency_stop_worker_ids(&sessions, &HashSet::new(), None);
        assert!(empty.is_empty());
    }
}
