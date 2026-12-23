//! [INPUT]: 依赖 workspace 的 Theme / SidebarView / 工作目录与子进程工具，依赖 qr_code 的编码与渲染器；只读隔离状态目录的 account.json、runtime.json 与 config.json。
//! [OUTPUT]: 提供 Workspace.weixin 状态、扫码登录/验证码/启动停止/退出解绑/选目录/打开会话动作，以及 Settings「微信连接」极简卡片渲染。
//! [POS]: workspace 的 Settings 子视图模块；未点击按钮时不启动任何线程、进程或后台轮询，仅在设置渲染与动作完成时惰性刷新状态文件。
//! [PROTOCOL]: Update this header on change, then check CLAUDE.md

use super::*;
use super::qr_code;
use serde::Deserialize;
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};

const REFRESH_DEBOUNCE: Duration = Duration::from_millis(900);
const RESTART_WINDOW: Duration = Duration::from_secs(4);
const GUARDIAN_MAX_FAILURES: u32 = 5;
/// Bridge single-instance exit code: another live instance owns the bridge.
pub(crate) const WEIXIN_EXIT_ALREADY_RUNNING: i32 = 75;

#[derive(Clone, Debug, Default, Deserialize)]
#[allow(dead_code)]
struct AccountSnapshot {
    #[serde(default)]
    account_id: String,
    #[serde(default)]
    user_id: String,
    #[serde(default)]
    bot_token: Option<String>,
    #[serde(default)]
    token: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[allow(dead_code)]
struct RuntimeSnapshot {
    #[serde(default)]
    status: String,
    #[serde(default)]
    pid: Option<u32>,
    #[serde(default)]
    bound_user: Option<String>,
    #[serde(default)]
    working_dir: Option<String>,
    #[serde(default)]
    active_session_id: Option<String>,
    #[serde(default)]
    preferred_model: Option<String>,
    #[serde(default)]
    health: Option<String>,
    #[serde(default)]
    last_error: Option<String>,
    #[serde(default)]
    updated_at_ms: u64,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[allow(dead_code)]
struct PeerRouteSnapshot {
    #[serde(default)]
    active_session_id: Option<String>,
    #[serde(default)]
    working_dir: Option<String>,
    #[serde(default)]
    preferred_model: Option<String>,
    #[serde(default)]
    updated_at_ms: i64,
}

fn default_auto_start() -> bool {
    true
}

#[derive(Clone, Debug, Deserialize)]
#[allow(dead_code)]
struct ConfigSnapshot {
    #[serde(default = "default_auto_start")]
    auto_start: bool,
    #[serde(default)]
    working_dir: Option<String>,
    #[serde(default)]
    active_session_id: Option<String>,
    #[serde(default)]
    preferred_model: Option<String>,
    #[serde(default)]
    allow_from: Vec<String>,
    #[serde(default)]
    peers: BTreeMap<String, PeerRouteSnapshot>,
}

impl Default for ConfigSnapshot {
    fn default() -> Self {
        Self {
            auto_start: true,
            working_dir: None,
            active_session_id: None,
            preferred_model: None,
            allow_from: Vec::new(),
            peers: BTreeMap::new(),
        }
    }
}

#[derive(Clone, Default)]
struct Snapshot {
    account: Option<AccountSnapshot>,
    runtime: Option<RuntimeSnapshot>,
    config: Option<ConfigSnapshot>,
    stop_override: bool,
    logout_pending: bool,
    manual_stop: bool,
    local_auto_start: Option<bool>,
}

impl Snapshot {
    fn has_login(&self) -> bool {
        if self.logout_pending {
            return false;
        }
        let Some(account) = self.account.as_ref() else {
            return false;
        };
        account
            .bot_token
            .as_deref()
            .or(account.token.as_deref())
            .is_some_and(is_valid_bot_token)
    }

    fn auto_start_enabled(&self) -> bool {
        if self.manual_stop {
            return false;
        }
        self.config.as_ref().map(|config| config.auto_start).unwrap_or(true)
    }

    fn runtime_degraded(&self) -> bool {
        self.runtime
            .as_ref()
            .and_then(|runtime| runtime.health.as_deref())
            .is_some_and(|health| health.trim().eq_ignore_ascii_case("degraded"))
    }

    fn peer_key(&self) -> Option<String> {
        let account = self.account.as_ref()?;
        let account_id = non_empty_trimmed(Some(account.account_id.as_str()))?;
        // Mirrors the bridge's target_peer_id: allow_from.first(), then user_id.
        let peer_id = self
            .config
            .as_ref()
            .and_then(|config| {
                config
                    .allow_from
                    .iter()
                    .find_map(|user| non_empty_trimmed(Some(user.as_str())))
            })
            .or_else(|| non_empty_trimmed(Some(account.user_id.as_str())))
            .or_else(|| {
                self.runtime
                    .as_ref()
                    .and_then(|runtime| non_empty_trimmed(runtime.bound_user.as_deref()))
            })?;
        Some(format!("{account_id}:{peer_id}"))
    }

    fn peer_route(&self) -> Option<&PeerRouteSnapshot> {
        let key = self.peer_key()?;
        self.config.as_ref()?.peers.get(&key)
    }

    /// Saved WeChat working folder: live `runtime.json` first, then the
    /// persisted `config.json` value (shown even while the bridge is stopped).
    fn saved_working_dir(&self) -> Option<String> {
        self.peer_route()
            .and_then(|peer| non_empty_trimmed(peer.working_dir.as_deref()))
            .or_else(|| non_empty_trimmed(
            self.runtime
                .as_ref()
                .and_then(|runtime| runtime.working_dir.as_deref()),
        ))
        .or_else(|| {
            non_empty_trimmed(
                self.config
                    .as_ref()
                    .and_then(|config| config.working_dir.as_deref()),
            )
        })
    }

    /// Active WeChat session: per-peer route first, then runtime, then top-level config.
    fn saved_active_session_id(&self) -> Option<String> {
        self.peer_route()
            .and_then(|peer| non_empty_trimmed(peer.active_session_id.as_deref()))
            .or_else(|| non_empty_trimmed(
            self.runtime
                .as_ref()
                .and_then(|runtime| runtime.active_session_id.as_deref()),
        ))
        .or_else(|| {
            non_empty_trimmed(
                self.config
                    .as_ref()
                    .and_then(|config| config.active_session_id.as_deref()),
            )
        })
    }

    fn saved_preferred_model(&self) -> Option<String> {
        self.peer_route()
            .and_then(|peer| non_empty_trimmed(peer.preferred_model.as_deref()))
            .or_else(|| {
                non_empty_trimmed(
                    self.config
                        .as_ref()
                        .and_then(|config| config.preferred_model.as_deref()),
                )
            })
            .or_else(|| {
                non_empty_trimmed(
                    self.runtime
                        .as_ref()
                        .and_then(|runtime| runtime.preferred_model.as_deref()),
                )
            })
    }
}

fn non_empty_trimmed(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

/// Mirrors the bridge's `is_valid_bot_token`, plus rejects interior
/// whitespace/control characters (real bot tokens never contain them).
fn is_valid_bot_token(token: &str) -> bool {
    let trimmed = token.trim();
    if trimmed.chars().count() < 4 {
        return false;
    }
    if trimmed.chars().any(|ch| ch.is_whitespace() || ch.is_control()) {
        return false;
    }
    if trimmed.starts_with('<') && trimmed.ends_with('>') {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    !matches!(
        lower.as_str(),
        "your_token"
            | "your-token"
            | "changeme"
            | "placeholder"
            | "token"
            | "test"
            | "dummy"
            | "invalid"
            | "none"
            | "null"
    )
}

/// Pure guardian decision shared by the 5s housekeeping tick and unit tests.
fn guardian_should_start(
    has_login: bool,
    auto_start_enabled: bool,
    bridge_running: bool,
    in_starting_grace: bool,
    gave_up: bool,
    expired: bool,
) -> bool {
    has_login && auto_start_enabled && !bridge_running && !in_starting_grace && !gave_up && !expired
}

/// Backoff 5s -> 15s -> 30s -> 60s -> 60s; `None` once failures reach the cap.
fn guardian_backoff_delay(failures: u32) -> Option<Duration> {
    match failures {
        0 => Some(Duration::from_secs(5)),
        1 => Some(Duration::from_secs(15)),
        2 => Some(Duration::from_secs(30)),
        _ if failures < GUARDIAN_MAX_FAILURES => Some(Duration::from_secs(60)),
        _ => None,
    }
}

/// A child we spawned is still alive after the starting grace window yet
/// the bridge never became ready: one real failure, recorded once.
fn serve_child_timed_out(
    started_at: Option<Instant>,
    now: Instant,
    child_running: bool,
    bridge_ready: bool,
) -> bool {
    child_running
        && !bridge_ready
        && started_at.is_some_and(|started| now.duration_since(started) >= RESTART_WINDOW)
}

#[derive(Clone, Debug, Default)]
struct GuardianState {
    failures: u32,
    next_attempt_at: Option<Instant>,
    running_since: Option<Instant>,
    gave_up: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ServeExitEffect {
    /// Exit 75: a live instance already owns the bridge. Never a failure.
    AlreadyRunning,
    /// Clean exit (0): not a failure.
    Clean,
    /// Real failure recorded; `gave_up` once the consecutive cap is hit.
    Failed { gave_up: bool },
}

fn classify_serve_exit(code: Option<i32>) -> ServeExitEffect {
    match code {
        Some(code) if code == WEIXIN_EXIT_ALREADY_RUNNING => ServeExitEffect::AlreadyRunning,
        Some(0) => ServeExitEffect::Clean,
        _ => ServeExitEffect::Failed { gave_up: false },
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ServePoll {
    None,
    Running,
    Exited(Option<i32>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StartOutcome {
    Running,
    AlreadyRunning,
    Failed,
}

impl GuardianState {
    fn reset(&mut self) {
        self.failures = 0;
        self.next_attempt_at = None;
        self.running_since = None;
        self.gave_up = false;
    }

    /// Record one real failure (spawn error, or nonzero/non-75 exit, or a
    /// spawned child still not ready after the starting grace window).
    /// Never call this before spawning: a spawn may succeed, or exit 75
    /// because another instance is already running.
    fn record_failure(&mut self, now: Instant) -> bool {
        self.running_since = None;
        let delay = guardian_backoff_delay(self.failures);
        self.failures = self.failures.saturating_add(1);
        if self.failures >= GUARDIAN_MAX_FAILURES {
            self.gave_up = true;
            self.next_attempt_at = None;
        } else {
            self.next_attempt_at = delay.map(|delay| now + delay);
        }
        self.gave_up
    }

    fn observe_serve_exit(&mut self, now: Instant, code: Option<i32>) -> ServeExitEffect {
        match classify_serve_exit(code) {
            ServeExitEffect::AlreadyRunning => {
                self.running_since = None;
                ServeExitEffect::AlreadyRunning
            }
            ServeExitEffect::Clean => {
                self.running_since = None;
                ServeExitEffect::Clean
            }
            ServeExitEffect::Failed { .. } => {
                let gave_up = self.record_failure(now);
                ServeExitEffect::Failed { gave_up }
            }
        }
    }

    /// Observing a live bridge clears failure backoff immediately, so a
    /// manual or external recovery re-arms auto-start at once.
    fn observe_running(&mut self, now: Instant, running: bool) -> bool {
        if !running {
            self.running_since = None;
            return false;
        }
        self.running_since.get_or_insert(now);
        let had_backoff = self.failures > 0 || self.gave_up || self.next_attempt_at.is_some();
        self.failures = 0;
        self.gave_up = false;
        self.next_attempt_at = None;
        had_backoff
    }

    fn due(&self, now: Instant) -> bool {
        !self.gave_up && self.failures < GUARDIAN_MAX_FAILURES
            && self.next_attempt_at.is_none_or(|next| now >= next)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LoginStatus {
    Waiting,
    Scanned,
    NeedVerifyCode,
    Expired,
}

struct LoginSession {
    id: u64,
    child: Child,
    stdin: Option<ChildStdin>,
    qr: Option<qr_code::QrMatrix>,
    status: LoginStatus,
    working_dir: String,
}

enum LoginEvent {
    Qr { url: String, qrcode: String },
    Status(String),
    Confirmed,
    Error(String),
    Closed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Unbound,
    Waiting,
    Scanned,
    NeedVerifyCode,
    Connected,
    Stopped,
    Expired,
}

#[derive(Default)]
pub(crate) struct State {
    snapshot: RefCell<Snapshot>,
    last_refresh: Cell<Option<Instant>>,
    login: Option<LoginSession>,
    code_input: Option<Entity<PromptInput>>,
    error: Option<String>,
    serve_child: Option<Child>,
    next_login_id: u64,
    starting_at: Cell<Option<Instant>>,
    guardian: RefCell<GuardianState>,
    guardian_error: Cell<bool>,
}

impl Drop for State {
    fn drop(&mut self) {
        if let Some(login) = self.login.take() {
            reap_login(login);
        }
    }
}

impl State {
    pub(super) fn saved_active_session_id_cached(&self) -> Option<String> {
        self.snapshot.borrow().saved_active_session_id()
    }

    fn refresh(&self) {
        self.refresh_inner(false);
    }

    pub(super) fn refresh_now(&self) {
        self.refresh_inner(true);
    }

    fn refresh_inner(&self, force: bool) {
        let now = Instant::now();
        let previous = self.last_refresh.get();
        if !force
            && let Some(last) = previous
            && now.duration_since(last) < REFRESH_DEBOUNCE
        {
            return;
        }
        self.last_refresh.set(Some(now));
        let dir = state_dir();
        let file_account = read_json::<AccountSnapshot>(&dir.join("account.json"));
        let file_config = read_json::<ConfigSnapshot>(&dir.join("config.json"));
        let mut file_runtime = read_json::<RuntimeSnapshot>(&dir.join("runtime.json"));
        if force || previous.is_none() {
            if let Some(runtime) = file_runtime.as_mut()
                && matches!(runtime.status.as_str(), "running" | "starting")
                && !runtime.pid.map(pid_alive).unwrap_or(false)
            {
                runtime.status = "stopped".into();
                runtime.pid = None;
            }
        }
        let mut snapshot = self.snapshot.borrow_mut();
        if snapshot.logout_pending && file_account.is_none() {
            snapshot.logout_pending = false;
            snapshot.stop_override = false;
        }
        snapshot.account = if snapshot.logout_pending {
            None
        } else {
            file_account
        };
        snapshot.runtime = file_runtime;
        snapshot.config = file_config;
        if let Some(local) = snapshot.local_auto_start {
            match snapshot.config.as_mut() {
                Some(config) if config.auto_start == local => snapshot.local_auto_start = None,
                Some(config) => config.auto_start = local,
                None => {
                    let mut config = ConfigSnapshot::default();
                    config.auto_start = local;
                    snapshot.config = Some(config);
                }
            }
        }
        if snapshot.stop_override {
            let status = snapshot
                .runtime
                .as_ref()
                .map(|runtime| runtime.status.as_str())
                .unwrap_or("");
            if matches!(status, "" | "stopped" | "expired" | "error") {
                snapshot.stop_override = false;
            }
        }
    }

    fn phase(&self) -> Phase {
        if let Some(login) = &self.login {
            return match login.status {
                LoginStatus::Waiting => Phase::Waiting,
                LoginStatus::Scanned => Phase::Scanned,
                LoginStatus::NeedVerifyCode => Phase::NeedVerifyCode,
                LoginStatus::Expired => Phase::Expired,
            };
        }
        let snapshot = self.snapshot.borrow();
        if snapshot.logout_pending || snapshot.account.is_none() {
            return Phase::Unbound;
        }
        if snapshot.stop_override {
            return Phase::Stopped;
        }
        let starting = match self.starting_at.get() {
            Some(at) if at.elapsed() < RESTART_WINDOW => true,
            Some(_) => {
                self.starting_at.set(None);
                false
            }
            None => false,
        };
        let status = snapshot
            .runtime
            .as_ref()
            .map(|runtime| runtime.status.as_str())
            .unwrap_or("");
        match status {
            "running" | "starting" => Phase::Connected,
            "error" => Phase::Stopped,
            "expired" if !starting => Phase::Expired,
            _ if starting => Phase::Connected,
            _ => Phase::Stopped,
        }
    }

    fn mark_starting(&self, working_dir: &str) {
        let mut snapshot = self.snapshot.borrow_mut();
        snapshot.stop_override = false;
        snapshot.manual_stop = false;
        snapshot.logout_pending = false;
        let runtime = snapshot.runtime.get_or_insert_with(RuntimeSnapshot::default);
        runtime.status = "starting".into();
        runtime.last_error = None;
        let working_dir = working_dir.trim();
        if !working_dir.is_empty() {
            runtime.working_dir = Some(working_dir.to_string());
        }
    }

    fn mark_stopping(&self) {
        let mut snapshot = self.snapshot.borrow_mut();
        snapshot.stop_override = true;
        snapshot.manual_stop = true;
        let config = snapshot.config.get_or_insert_with(ConfigSnapshot::default);
        config.auto_start = false;
        if let Some(runtime) = snapshot.runtime.as_mut() {
            runtime.status = "stopped".into();
            runtime.pid = None;
            runtime.last_error = None;
        }
    }

    /// Guardian timeout cleanup: stop locally without touching the
    /// persisted auto-start preference, so backoff can retry later.
    fn mark_stopping_keep_backoff(&self) {
        let mut snapshot = self.snapshot.borrow_mut();
        snapshot.stop_override = true;
        if let Some(runtime) = snapshot.runtime.as_mut() {
            runtime.status = "stopped".into();
            runtime.pid = None;
        }
    }

    fn apply_auto_start_local(&self, enabled: bool) {
        let mut snapshot = self.snapshot.borrow_mut();
        snapshot.manual_stop = !enabled;
        snapshot.local_auto_start = Some(enabled);
        if enabled {
            snapshot.stop_override = false;
        }
        snapshot.config.get_or_insert_with(ConfigSnapshot::default).auto_start = enabled;
    }

    fn apply_bind_local(&self, session_id: &str, working_dir: Option<&str>, model: Option<&str>) {
        let session_id = session_id.trim();
        if session_id.is_empty() {
            return;
        }
        let dir = working_dir.map(str::trim).filter(|dir| !dir.is_empty());
        let model = model.map(str::trim).filter(|model| !model.is_empty());
        let mut snapshot = self.snapshot.borrow_mut();
        let key = snapshot.peer_key();
        let config = snapshot.config.get_or_insert_with(ConfigSnapshot::default);
        config.active_session_id = Some(session_id.to_string());
        if let Some(dir) = dir {
            config.working_dir = Some(dir.to_string());
        }
        if let Some(model) = model {
            config.preferred_model = Some(model.to_string());
        }
        if let Some(key) = key {
            let peer = config.peers.entry(key).or_default();
            peer.active_session_id = Some(session_id.to_string());
            if let Some(dir) = dir {
                peer.working_dir = Some(dir.to_string());
            }
            if let Some(model) = model {
                peer.preferred_model = Some(model.to_string());
            }
            peer.updated_at_ms = bridge_now_ms() as i64;
        }
        let runtime = snapshot.runtime.get_or_insert_with(RuntimeSnapshot::default);
        runtime.active_session_id = Some(session_id.to_string());
        if let Some(dir) = dir {
            runtime.working_dir = Some(dir.to_string());
        }
        if let Some(model) = model {
            runtime.preferred_model = Some(model.to_string());
        }
    }

    fn apply_preferred_model_local(&self, model: &str) {
        let model = model.trim();
        if model.is_empty() {
            return;
        }
        let mut snapshot = self.snapshot.borrow_mut();
        let key = snapshot.peer_key();
        let config = snapshot.config.get_or_insert_with(ConfigSnapshot::default);
        config.preferred_model = Some(model.to_string());
        if let Some(key) = key {
            let peer = config.peers.entry(key).or_default();
            peer.preferred_model = Some(model.to_string());
            peer.updated_at_ms = bridge_now_ms() as i64;
        }
        snapshot.runtime.get_or_insert_with(RuntimeSnapshot::default).preferred_model =
            Some(model.to_string());
    }

    fn poll_serve_child(&mut self) -> ServePoll {
        let Some(mut child) = self.serve_child.take() else {
            return ServePoll::None;
        };
        match child.try_wait() {
            Ok(None) => {
                self.serve_child = Some(child);
                ServePoll::Running
            }
            Ok(Some(status)) => ServePoll::Exited(status.code()),
            Err(_) => ServePoll::Exited(None),
        }
    }

    fn bridge_running_from_snapshot(&self) -> bool {
        let snapshot = self.snapshot.borrow();
        if snapshot.stop_override || snapshot.manual_stop {
            return false;
        }
        let Some(runtime) = snapshot.runtime.as_ref() else {
            return false;
        };
        matches!(runtime.status.as_str(), "running" | "starting") && runtime.pid.is_some_and(pid_alive)
    }

    fn mark_logged_out(&self) {
        let mut snapshot = self.snapshot.borrow_mut();
        snapshot.logout_pending = true;
        snapshot.account = None;
        snapshot.stop_override = true;
        snapshot.manual_stop = true;
        if let Some(runtime) = snapshot.runtime.as_mut() {
            runtime.status = "stopped".into();
            runtime.pid = None;
            runtime.last_error = None;
        }
    }

    /// Offline (test/screenshot) folder pick: update the in-memory snapshot
    /// only, mirroring `set-dir` (new folder clears the active session),
    /// with zero disk or process side effects.
    fn apply_working_dir_local(&self, folder: &str) {
        let folder = folder.trim();
        if folder.is_empty() {
            return;
        }
        let mut snapshot = self.snapshot.borrow_mut();
        let changed = snapshot.saved_working_dir().as_deref() != Some(folder);
        let config = snapshot.config.get_or_insert_with(ConfigSnapshot::default);
        config.working_dir = Some(folder.to_string());
        if changed {
            config.active_session_id = None;
        }
        if let Some(runtime) = snapshot.runtime.as_mut() {
            runtime.working_dir = Some(folder.to_string());
            if changed {
                runtime.active_session_id = None;
            }
        }
    }

    /// Writes the stop flag and terminates the bridge cleanly: the owned child
    /// handle first, otherwise the live pid recorded in runtime.json.
    fn stop_serve_process(&mut self) {
        let dir = state_dir();
        let _ = std::fs::create_dir_all(&dir);
        let _ = std::fs::write(dir.join("stop.flag"), bridge_now_ms().to_string());
        let owned = self.serve_child.take();
        if let Some(mut child) = owned {
            std::thread::spawn(move || {
                for _ in 0..20 {
                    match child.try_wait() {
                        Ok(Some(_)) => return,
                        Ok(None) => std::thread::sleep(Duration::from_millis(100)),
                        Err(_) => break,
                    }
                }
                let _ = child.kill();
                let _ = child.wait();
            });
            return;
        }
        let pid = self
            .snapshot
            .borrow()
            .runtime
            .as_ref()
            .and_then(|runtime| runtime.pid);
        if let Some(pid) = pid.filter(|&pid| pid != 0 && pid != std::process::id()) {
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(1200));
                if pid_alive(pid) {
                    terminate_pid(pid);
                }
            });
        }
    }
}

impl Workspace {
    pub(super) fn start_weixin_login(&mut self, cx: &mut Context<Self>) {
        if let Some(login) = self.weixin.login.take() {
            reap_login(login);
        }
        self.weixin.code_input = None;
        self.weixin.error = None;
        let working_dir = self
            .active_session_working_dir(cx)
            .or_else(|| self.default_working_dir());
        let Some(bridge) = resolve_bridge_binary() else {
            self.weixin.error = Some(missing_bridge_message());
            cx.notify();
            return;
        };
        let mut command = Command::new(&bridge);
        command.arg("login");
        if let Some(dir) = working_dir
            .as_deref()
            .map(str::trim)
            .filter(|dir| !dir.is_empty())
        {
            command.arg("--working-dir").arg(dir);
        }
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        crate::platform::no_console_window(&mut command);
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(error) => {
                self.weixin.error = Some(spawn_error_message(&error));
                cx.notify();
                return;
            }
        };
        let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
            let _ = child.kill();
            let _ = child.wait();
            self.weixin.error = Some(missing_bridge_message());
            cx.notify();
            return;
        };
        let id = self.weixin.next_login_id.wrapping_add(1).max(1);
        self.weixin.next_login_id = id;
        self.weixin.login = Some(LoginSession {
            id,
            child,
            stdin: Some(stdin),
            qr: None,
            status: LoginStatus::Waiting,
            working_dir: working_dir.unwrap_or_default(),
        });
        self.weixin.refresh_now();
        let (tx, rx) = async_channel::unbounded::<LoginEvent>();
        std::thread::spawn(move || {
            let reader = std::io::BufReader::new(stdout);
            for line in reader.lines() {
                let Ok(line) = line else { break };
                let line = line.trim();
                if line.is_empty() {
                    continue;
                }
                if let Some(event) = parse_login_event(line)
                    && tx.send_blocking(event).is_err()
                {
                    return;
                }
            }
            let _ = tx.send_blocking(LoginEvent::Closed);
        });
        cx.spawn(async move |workspace, cx| {
            while let Ok(event) = rx.recv().await {
                let keep = workspace
                    .update(cx, |workspace, cx| {
                        workspace.handle_weixin_login_event(id, event, cx)
                    })
                    .unwrap_or(false);
                if !keep {
                    break;
                }
            }
        })
        .detach();
        cx.notify();
    }

    pub(super) fn cancel_weixin_login(&mut self, cx: &mut Context<Self>) {
        if let Some(login) = self.weixin.login.take() {
            reap_login(login);
        }
        self.weixin.code_input = None;
        self.weixin.error = None;
        self.weixin.refresh_now();
        cx.notify();
    }

    pub(super) fn submit_weixin_code(&mut self, code: &str, cx: &mut Context<Self>) {
        let code = code.trim();
        if code.is_empty() {
            return;
        }
        let mut failed = false;
        if let Some(login) = self.weixin.login.as_mut() {
            match login.stdin.as_mut() {
                Some(stdin) => {
                    if writeln!(stdin, "{code}")
                        .and_then(|()| stdin.flush())
                        .is_err()
                    {
                        failed = true;
                    } else {
                        login.status = LoginStatus::Scanned;
                    }
                }
                None => failed = true,
            }
        }
        if failed {
            self.weixin.error = Some(weixin_owned(
                jcode_desktop_i18n::is_zh(),
                "验证码发送失败，请重新扫码",
                "Could not send the verification code. Please scan again.",
            ));
        } else {
            self.weixin.code_input = None;
        }
        cx.notify();
    }

    fn set_weixin_guardian_error(&mut self, cx: &mut Context<Self>) {
        self.weixin.error = Some(weixin_owned(
            jcode_desktop_i18n::is_zh(),
            "微信桥接多次启动失败，已暂停自动拉起，请手动启动",
            "WeChat bridge failed to start repeatedly. Automatic restart paused — start it manually.",
        ));
        self.weixin.guardian_error.set(true);
        cx.notify();
    }

    fn on_weixin_bridge_running(&mut self, cx: &mut Context<Self>) {
        let had_backoff = self
            .weixin
            .guardian
            .borrow_mut()
            .observe_running(Instant::now(), true);
        let had_error = self.weixin.guardian_error.get();
        if had_error {
            self.weixin.error = None;
            self.weixin.guardian_error.set(false);
        }
        if had_backoff || had_error {
            cx.notify();
        }
    }

    /// Returns true when the poll already settled this tick (exit 75, or a
    /// real failure just recorded) and the caller must not spawn again now.
    fn handle_weixin_serve_poll(&mut self, poll: ServePoll, cx: &mut Context<Self>) -> bool {
        let ServePoll::Exited(code) = poll else {
            return false;
        };
        let effect = self
            .weixin
            .guardian
            .borrow_mut()
            .observe_serve_exit(Instant::now(), code);
        match effect {
            ServeExitEffect::AlreadyRunning => {
                self.weixin.refresh_now();
                if self.weixin.bridge_running_from_snapshot() {
                    self.on_weixin_bridge_running(cx);
                }
                true
            }
            ServeExitEffect::Clean => false,
            ServeExitEffect::Failed { gave_up } => {
                if gave_up {
                    self.set_weixin_guardian_error(cx);
                }
                true
            }
        }
    }

    pub(super) fn ensure_weixin_auto_start(&mut self, cx: &mut Context<Self>) {
        if !live() {
            return;
        }
        self.weixin.refresh_now();
        let poll = self.weixin.poll_serve_child();
        if self.handle_weixin_serve_poll(poll, cx) {
            return;
        }
        let (has_login, auto_enabled, expired, running, gave_up) = {
            let snapshot = self.weixin.snapshot.borrow();
            (
                snapshot.has_login(),
                snapshot.auto_start_enabled(),
                snapshot.runtime.as_ref().is_some_and(|runtime| runtime.status == "expired"),
                !snapshot.manual_stop && !snapshot.stop_override
                    && snapshot.runtime.as_ref().is_some_and(|runtime| {
                        matches!(runtime.status.as_str(), "running" | "starting")
                    }),
                self.weixin.guardian.borrow().gave_up,
            )
        };
        let child_running = matches!(poll, ServePoll::Running);
        if child_running || running && self.weixin.bridge_running_from_snapshot() {
            if running || self.weixin.bridge_running_from_snapshot() {
                self.on_weixin_bridge_running(cx);
            }
            return;
        }
        if !guardian_should_start(has_login, auto_enabled, false, false, gave_up, expired) {
            return;
        }
        let working_dir = self
            .weixin
            .snapshot
            .borrow()
            .saved_working_dir()
            .or_else(|| self.active_session_working_dir(cx))
            .or_else(|| self.default_working_dir())
            .unwrap_or_default();
        self.start_weixin_bridge_with(&working_dir, cx);
    }

    pub(super) fn weixin_guard_tick(&mut self, cx: &mut Context<Self>) {
        if !live() || self.weixin.login.is_some() {
            return;
        }
        self.weixin.refresh_now();
        let now = Instant::now();
        let poll = self.weixin.poll_serve_child();
        if self.handle_weixin_serve_poll(poll, cx) {
            return;
        }
        let pid_running = self.weixin.bridge_running_from_snapshot();
        if pid_running {
            self.on_weixin_bridge_running(cx);
            return;
        }
        if matches!(poll, ServePoll::Running) {
            if serve_child_timed_out(self.weixin.starting_at.get(), now, true, pid_running) {
                let gave_up = self.weixin.guardian.borrow_mut().record_failure(now);
                self.weixin.starting_at.set(None);
                self.weixin.stop_serve_process();
                self.weixin.mark_stopping_keep_backoff();
                if gave_up {
                    self.set_weixin_guardian_error(cx);
                }
            }
            return;
        }
        let (has_login, auto_enabled, expired) = {
            let snapshot = self.weixin.snapshot.borrow();
            (
                snapshot.has_login(),
                snapshot.auto_start_enabled(),
                snapshot.runtime.as_ref().is_some_and(|runtime| runtime.status == "expired"),
            )
        };
        let gave_up = self.weixin.guardian.borrow().gave_up;
        if gave_up {
            if !self.weixin.guardian_error.get() {
                self.set_weixin_guardian_error(cx);
            }
            return;
        }
        if !guardian_should_start(has_login, auto_enabled, false, false, gave_up, expired) {
            return;
        }
        if !self.weixin.guardian.borrow().due(now) {
            return;
        }
        let working_dir = self
            .weixin
            .snapshot
            .borrow()
            .saved_working_dir()
            .or_else(|| self.active_session_working_dir(cx))
            .or_else(|| self.default_working_dir())
            .unwrap_or_default();
        // No failure is pre-recorded here: only a spawn error / missing
        // binary counts now; a later 75 or abnormal exit is classified by
        // poll_serve_child on a subsequent tick.
        if matches!(self.start_weixin_bridge_with(&working_dir, cx), StartOutcome::Failed) {
            let gave_up = self
                .weixin
                .guardian
                .borrow_mut()
                .record_failure(Instant::now());
            if gave_up {
                self.set_weixin_guardian_error(cx);
            }
        }
    }

    fn enable_weixin_auto_start_persisted(&mut self) {
        self.weixin.guardian.borrow_mut().reset();
        self.weixin.apply_auto_start_local(true);
        spawn_bridge_cli(vec!["set-auto-start".into(), "true".into()]);
    }

    pub(super) fn bind_current_weixin_session(&mut self, cx: &mut Context<Self>) {
        let Some(index) = self.active_or_recent_conversation_index(cx) else {
            self.weixin.error = Some(weixin_owned(
                jcode_desktop_i18n::is_zh(),
                "请先打开一个会话再绑定",
                "Open a chat first, then bind it.",
            ));
            cx.notify();
            return;
        };
        let session_id = self.slots[index].panel.read(cx).session_id.clone();
        if session_id.trim().is_empty() || session_id.contains("://") {
            return;
        }
        let working_dir = self.active_session_working_dir(cx);
        let (_, model, _) = self.active_session_model_info(cx);
        self.weixin.apply_bind_local(&session_id, working_dir.as_deref(), model.as_deref());
        self.weixin.error = None;
        spawn_bridge_cli(bind_session_args(&session_id, working_dir.as_deref(), model.as_deref()));
        cx.notify();
    }

    pub(super) fn sync_weixin_model_if_bound(&self, session_id: &str, model: &str) {
        if !live() {
            return;
        }
        let bound = self.weixin.snapshot.borrow().saved_active_session_id();
        if bound.as_deref() != Some(session_id.trim()) {
            return;
        }
        self.weixin.apply_preferred_model_local(model);
        spawn_bridge_cli(vec!["set-model".into(), "--model".into(), model.trim().to_string()]);
    }

    pub(super) fn start_weixin_bridge(&mut self, cx: &mut Context<Self>) {
        let saved = self.weixin.snapshot.borrow().saved_working_dir();
        let working_dir = saved
            .or_else(|| self.active_session_working_dir(cx))
            .or_else(|| self.default_working_dir())
            .unwrap_or_default();
        self.enable_weixin_auto_start_persisted();
        self.start_weixin_bridge_with(&working_dir, cx);
    }

    pub(super) fn stop_weixin_bridge(&mut self, cx: &mut Context<Self>) {
        self.weixin.guardian.borrow_mut().reset();
        self.weixin.guardian_error.set(false);
        self.weixin.apply_auto_start_local(false);
        spawn_bridge_cli(vec!["set-auto-start".into(), "false".into()]);
        self.weixin.error = None;
        self.weixin.starting_at.set(None);
        self.weixin.stop_serve_process();
        self.weixin.mark_stopping();
        self.schedule_weixin_refresh(cx, 700);
        cx.notify();
    }

    pub(super) fn pick_weixin_working_dir(&mut self, cx: &mut Context<Self>) {
        let prompt = weixin_text(
            jcode_desktop_i18n::is_zh(),
            "选择微信工作文件夹",
            "Choose WeChat working folder",
        );
        // `Phase::Connected` also covers the brief starting window.
        let was_connected = matches!(self.weixin.phase(), Phase::Connected);
        let selection = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some(prompt.into()),
        });
        cx.spawn(async move |workspace, cx| {
            let paths = match selection.await {
                Ok(Ok(Some(paths))) => paths,
                Ok(Ok(None)) => return,
                Err(_) | Ok(Err(_)) => return,
            };
            let Some(path) = paths.into_iter().find(|path| path.is_dir()) else {
                return;
            };
            let folder = path.to_string_lossy().into_owned();
            if folder.trim().is_empty() {
                return;
            }
            if !live() {
                let _ = workspace.update(cx, |this, cx| {
                    this.weixin.apply_working_dir_local(&folder);
                    cx.notify();
                });
                return;
            }
            let folder_for_bridge = folder.clone();
            let result = cx
                .background_executor()
                .spawn(async move { run_weixin_set_dir(&folder_for_bridge) })
                .await;
            let _ = workspace.update(cx, |this, cx| match result {
                Ok(()) => {
                    this.weixin.error = None;
                    this.weixin.refresh_now();
                    if was_connected {
                        // Stop a Desktop-owned child first so the restart
                        // below respawns `serve` in the new folder; an
                        // externally started bridge is taken over by the
                        // new `serve` itself.
                        if this.weixin.serve_child.is_some() {
                            this.weixin.stop_serve_process();
                        }
                        this.start_weixin_bridge_with(&folder, cx);
                    } else {
                        cx.notify();
                    }
                }
                Err(message) => {
                    this.weixin.error = Some(message);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(super) fn open_weixin_session(
        &mut self,
        session_id: String,
        working_dir: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let session = self
            .sessions
            .iter()
            .find(|session| session.session_id == session_id)
            .cloned()
            .unwrap_or_else(|| jcode_sdk::SessionInfo {
                user_connected: false,
                session_id,
                working_dir,
                title: Some(weixin_owned(
                    jcode_desktop_i18n::is_zh(),
                    "微信会话",
                    "WeChat chat",
                )),
                status: "idle".into(),
                transcript_bytes: None,
                saved: false,
                updated_at_ms: None,
                last_active_at_ms: None,
                archived: false,
                archived_at_ms: None,
                save_label: None,
                parent_session_id: None,
                agent_label: None,
                swarm_status: None,
                edit_stats: None,
            });
        self.activate_session(session, window, cx);
    }

    pub(super) fn logout_weixin(&mut self, cx: &mut Context<Self>) {
        if let Some(login) = self.weixin.login.take() {
            reap_login(login);
        }
        self.weixin.code_input = None;
        self.weixin.error = None;
        self.weixin.starting_at.set(None);
        self.weixin.stop_serve_process();
        self.weixin.mark_logged_out();
        match resolve_bridge_binary() {
            Some(bridge) => {
                std::thread::spawn(move || {
                    let mut command = Command::new(bridge);
                    command
                        .arg("logout")
                        .stdin(Stdio::null())
                        .stdout(Stdio::null())
                        .stderr(Stdio::null());
                    crate::platform::no_console_window(&mut command);
                    if let Ok(mut child) = command.spawn() {
                        let _ = child.wait();
                    }
                });
            }
            None => {
                self.weixin.error = Some(missing_bridge_message());
            }
        }
        self.schedule_weixin_refresh(cx, 700);
        self.schedule_weixin_refresh(cx, 1800);
        cx.notify();
    }

    fn start_weixin_bridge_with(&mut self, working_dir: &str, cx: &mut Context<Self>) -> StartOutcome {
        self.weixin.error = None;
        self.weixin.guardian_error.set(false);
        let trimmed = working_dir.trim().to_string();
        // Poll (not just running-check) so an exited child is classified:
        // exit 75 means another instance is live, never a failure here.
        if matches!(self.weixin.poll_serve_child(), ServePoll::Running) {
            self.weixin.mark_starting(&trimmed);
            self.schedule_weixin_refresh(cx, 700);
            cx.notify();
            return StartOutcome::AlreadyRunning;
        }
        // Reuse an externally started bridge instead of spawning a second copy.
        self.weixin.refresh_now();
        if self.weixin.bridge_running_from_snapshot() {
            self.on_weixin_bridge_running(cx);
            self.weixin.mark_starting(&trimmed);
            self.schedule_weixin_refresh(cx, 700);
            cx.notify();
            return StartOutcome::AlreadyRunning;
        }
        self.weixin.serve_child = None;
        let Some(bridge) = resolve_bridge_binary() else {
            self.weixin.error = Some(missing_bridge_message());
            cx.notify();
            return StartOutcome::Failed;
        };
        let dir = state_dir();
        let _ = std::fs::create_dir_all(&dir);
        let _ = std::fs::remove_file(dir.join("stop.flag"));
        let mut command = Command::new(&bridge);
        command.arg("serve");
        if !trimmed.is_empty() {
            command.arg("--working-dir").arg(&trimmed);
        }
        command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        crate::platform::no_console_window(&mut command);
        let outcome = match command.spawn() {
            Ok(child) => {
                self.weixin.serve_child = Some(child);
                self.weixin.starting_at.set(Some(Instant::now()));
                self.weixin.mark_starting(&trimmed);
                self.schedule_weixin_refresh(cx, 700);
                self.schedule_weixin_refresh(cx, 2200);
                StartOutcome::Running
            }
            Err(error) => {
                self.weixin.error = Some(spawn_error_message(&error));
                StartOutcome::Failed
            }
        };
        cx.notify();
        outcome
    }

    fn ensure_weixin_code_input(&mut self, cx: &mut Context<Self>) {
        if self.weixin.code_input.is_some() {
            return;
        }
        let weak = cx.weak_entity();
        let placeholder = if jcode_desktop_i18n::is_zh() {
            "输入手机显示的验证码"
        } else {
            "Enter the code shown on your phone"
        };
        let input = cx.new(|cx| {
            PromptInput::new(cx, placeholder, move |text, _, _, app| {
                let _ = weak.update(app, |workspace, cx| {
                    workspace.submit_weixin_code(&text, cx);
                });
            })
        });
        self.weixin.code_input = Some(input);
    }

    fn handle_weixin_login_event(
        &mut self,
        id: u64,
        event: LoginEvent,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self
            .weixin
            .login
            .as_ref()
            .is_some_and(|login| login.id == id)
        {
            return false;
        }
        match event {
            LoginEvent::Qr { url, qrcode } => {
                let fallback = qrcode.trim();
                let matrix = qr_code::encode(&url).or_else(|| {
                    if fallback.is_empty() {
                        None
                    } else {
                        qr_code::encode(fallback)
                    }
                });
                if matrix.is_none() {
                    self.weixin.error = Some(weixin_owned(
                        jcode_desktop_i18n::is_zh(),
                        "二维码内容无效或过长，无法生成扫码图片",
                        "The QR payload could not be rendered. Please try again.",
                    ));
                } else {
                    self.weixin.error = None;
                }
                if let Some(login) = self.weixin.login.as_mut() {
                    login.qr = matrix;
                    login.status = LoginStatus::Waiting;
                }
                cx.notify();
                true
            }
            LoginEvent::Status(status) => {
                match status.as_str() {
                    "wait" => {
                        if let Some(login) = self.weixin.login.as_mut() {
                            login.status = LoginStatus::Waiting;
                        }
                        self.weixin.code_input = None;
                    }
                    "scaned" => {
                        if let Some(login) = self.weixin.login.as_mut() {
                            login.status = LoginStatus::Scanned;
                        }
                        self.weixin.code_input = None;
                    }
                    "need_verifycode" => {
                        if let Some(login) = self.weixin.login.as_mut() {
                            login.status = LoginStatus::NeedVerifyCode;
                        }
                        self.ensure_weixin_code_input(cx);
                    }
                    "expired" => {
                        if let Some(login) = self.weixin.login.as_mut() {
                            login.status = LoginStatus::Expired;
                        }
                        self.weixin.code_input = None;
                    }
                    _ => {}
                }
                cx.notify();
                true
            }
            LoginEvent::Confirmed => {
                let Some(login) = self.weixin.login.take() else {
                    return false;
                };
                let working_dir = if login.working_dir.trim().is_empty() {
                    self.active_session_working_dir(cx)
                        .or_else(|| self.default_working_dir())
                        .unwrap_or_default()
                } else {
                    login.working_dir.clone()
                };
                reap_login(login);
                self.weixin.code_input = None;
                self.weixin.error = None;
                self.enable_weixin_auto_start_persisted();
                self.weixin.refresh_now();
                self.start_weixin_bridge_with(&working_dir, cx);
                true
            }
            LoginEvent::Error(message) => {
                let message = message.trim();
                self.weixin.error = Some(if message.is_empty() {
                    weixin_owned(
                        jcode_desktop_i18n::is_zh(),
                        "微信登录失败，请重试",
                        "WeChat login failed. Please try again.",
                    )
                } else {
                    message.to_string()
                });
                cx.notify();
                true
            }
            LoginEvent::Closed => {
                if let Some(login) = self.weixin.login.take() {
                    reap_login(login);
                }
                self.weixin.code_input = None;
                if self.weixin.error.is_none() {
                    self.weixin.error = Some(weixin_owned(
                        jcode_desktop_i18n::is_zh(),
                        "登录进程已退出，请重试",
                        "Login process exited. Please try again.",
                    ));
                }
                self.weixin.refresh_now();
                cx.notify();
                false
            }
        }
    }

    /// Schedules one lazy status-file read after an action completes, and only
    /// while Settings is still the visible sidebar view. It is not a polling loop.
    fn schedule_weixin_refresh(&self, cx: &mut Context<Self>, delay_ms: u64) {
        cx.spawn(async move |workspace, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(delay_ms))
                .await;
            let _ = workspace.update(cx, |this, cx| {
                if this.sidebar_view != SidebarView::Settings {
                    return;
                }
                this.weixin.refresh_now();
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn render_weixin_settings(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        self.weixin.refresh();
        let zh = jcode_desktop_i18n::is_zh();
        let theme = Theme::global();
        let snapshot = self.weixin.snapshot.borrow().clone();
        let phase = self.weixin.phase();
        let account_present = !snapshot.logout_pending && snapshot.account.is_some();

        let (status_label, status_color, status_active) = match phase {
            Phase::Unbound => (
                weixin_text(zh, "未绑定", "Not linked"),
                theme.TEXT_DIM,
                false,
            ),
            Phase::Waiting => (
                weixin_text(zh, "扫码中", "Waiting for scan"),
                theme.ACCENT,
                true,
            ),
            Phase::Scanned => (
                weixin_text(zh, "已扫码，待确认", "Scanned, confirm on phone"),
                theme.ACCENT,
                true,
            ),
            Phase::NeedVerifyCode => (
                weixin_text(zh, "需输入验证码", "Verification code needed"),
                theme.ACCENT,
                true,
            ),
            Phase::Connected => {
                if snapshot.runtime_degraded() {
                    (
                        weixin_text(zh, "已连接（重连中）", "Connected (reconnecting)"),
                        theme.WARN,
                        true,
                    )
                } else {
                    (weixin_text(zh, "已连接", "Connected"), theme.OK, true)
                }
            }
            Phase::Stopped => (weixin_text(zh, "已停止", "Stopped"), theme.TEXT_DIM, false),
            Phase::Expired => (
                weixin_text(zh, "登录已过期", "Session expired"),
                theme.WARN,
                false,
            ),
        };

        let mut card = div()
            .id("settings-weixin-section")
            .debug_selector(|| "settings-weixin-section".into())
            .flex_none()
            .flex()
            .flex_col()
            .gap_2()
            .p_2()
            .rounded_lg()
            .bg(theme.PANEL_BG)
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
                            .text_size(crate::ui_scale::px(12.0))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(theme.TEXT)
                            .child(weixin_text(zh, "微信连接", "WeChat Bridge")),
                    )
                    .child(
                        div()
                            .debug_selector(|| "settings-weixin-status".into())
                            .flex_none()
                            .px_2()
                            .py(px(2.0))
                            .rounded_full()
                            .text_size(crate::ui_scale::px(10.0))
                            .text_color(status_color)
                            .when(status_active, |el| el.bg(theme.ACCENT_DIM))
                            .when(!status_active, |el| el.bg(theme.TOOL_BG))
                            .child(status_label),
                    ),
            )
            .child(
                div()
                    .text_size(crate::ui_scale::px(10.0))
                    .line_height(crate::ui_scale::px(15.0))
                    .text_color(theme.TEXT_DIM)
                    .child(weixin_text(
                        zh,
                        "手机微信发消息/图片/文件直连本机 Jcode（默认仅限本人白名单；未开启零占用）",
                        "Message, images and files from WeChat go straight to local Jcode (bound account only; zero overhead while off)",
                    )),
            );

        if let Some(login) = self.weixin.login.as_ref() {
            let qr_area: gpui::AnyElement = match login.qr.as_ref() {
                Some(matrix) => div()
                    .id("settings-weixin-qr")
                    .debug_selector(|| "settings-weixin-qr".into())
                    .flex_none()
                    .p_1()
                    .rounded_md()
                    .bg(gpui::white())
                    .child(qr_code::render_qr(matrix, 168.0))
                    .into_any_element(),
                None => div()
                    .id("settings-weixin-qr")
                    .debug_selector(|| "settings-weixin-qr".into())
                    .flex_none()
                    .size(px(168.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded_md()
                    .bg(theme.TOOL_BG)
                    .text_color(theme.TEXT_DIM)
                    .child(weixin_text(zh, "正在获取二维码…", "Fetching QR code…"))
                    .into_any_element(),
            };
            let mut panel = div()
                .flex()
                .flex_col()
                .items_center()
                .gap_2()
                .w_full()
                .child(qr_area);
            match login.status {
                LoginStatus::Expired => {
                    panel = panel
                        .child(
                            div()
                                .text_color(theme.WARN)
                                .child(weixin_text(
                                    zh,
                                    "二维码已过期，请重新扫码",
                                    "QR code expired. Scan again.",
                                )),
                        )
                        .child(
                            action_pill(
                                "settings-weixin-retry-login",
                                weixin_text(zh, "重新扫码", "Scan again"),
                                true,
                            )
                            .on_mouse_down(
                                gpui::MouseButton::Left,
                                cx.listener(|this, _, _, cx| this.start_weixin_login(cx)),
                            ),
                        )
                        .child(
                            action_pill(
                                "settings-weixin-cancel-login",
                                weixin_text(zh, "取消扫码", "Cancel"),
                                false,
                            )
                            .on_mouse_down(
                                gpui::MouseButton::Left,
                                cx.listener(|this, _, _, cx| this.cancel_weixin_login(cx)),
                            ),
                        );
                }
                LoginStatus::NeedVerifyCode => {
                    panel = panel.child(
                        div()
                            .text_color(theme.TEXT)
                            .child(weixin_text(
                                zh,
                                "请输入手机微信上显示的验证码",
                                "Enter the verification code shown in WeChat",
                            )),
                    );
                    if let Some(input) = self.weixin.code_input.clone() {
                        panel = panel.child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap_1()
                                .w_full()
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .px_2()
                                        .py_1()
                                        .rounded_md()
                                        .border_1()
                                        .border_color(theme.INPUT_BORDER)
                                        .bg(theme.INPUT_BG)
                                        .child(input),
                                )
                                .child(
                                    action_pill(
                                        "settings-weixin-submit-code",
                                        weixin_text(zh, "提交", "Submit"),
                                        true,
                                    )
                                    .on_mouse_down(
                                        gpui::MouseButton::Left,
                                        cx.listener(|this, _, _, cx| {
                                            let code = this
                                                .weixin
                                                .code_input
                                                .as_ref()
                                                .map(|input| {
                                                    input.read(cx).content.trim().to_string()
                                                })
                                                .unwrap_or_default();
                                            this.submit_weixin_code(&code, cx);
                                        }),
                                    ),
                                ),
                        );
                    }
                    panel = panel.child(
                        action_pill(
                            "settings-weixin-cancel-login",
                            weixin_text(zh, "取消扫码", "Cancel"),
                            false,
                        )
                        .on_mouse_down(
                            gpui::MouseButton::Left,
                            cx.listener(|this, _, _, cx| this.cancel_weixin_login(cx)),
                        ),
                    );
                }
                LoginStatus::Waiting | LoginStatus::Scanned => {
                    panel = panel
                        .child(
                            div().text_color(theme.TEXT).child(weixin_text(
                                zh,
                                "请用手机微信扫一扫",
                                "Scan with WeChat on your phone",
                            )),
                        )
                        .child(
                            action_pill(
                                "settings-weixin-cancel-login",
                                weixin_text(zh, "取消扫码", "Cancel"),
                                false,
                            )
                            .on_mouse_down(
                                gpui::MouseButton::Left,
                                cx.listener(|this, _, _, cx| this.cancel_weixin_login(cx)),
                            ),
                        );
                }
            }
            card = card.child(panel);
        } else if !account_present {
            card = card.child(
                div().flex().flex_row().items_center().gap_2().child(
                    action_pill(
                        "settings-weixin-login",
                        weixin_text(zh, "扫码绑定微信", "Scan QR to Connect"),
                        true,
                    )
                    .on_mouse_down(
                        gpui::MouseButton::Left,
                        cx.listener(|this, _, _, cx| this.start_weixin_login(cx)),
                    ),
                ),
            );
        } else {
            let account = snapshot.account.as_ref();
            let runtime = snapshot.runtime.as_ref();
            let bound_user = runtime
                .and_then(|runtime| runtime.bound_user.as_deref())
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .or_else(|| {
                    account
                        .map(|account| account.user_id.trim())
                        .filter(|value| !value.is_empty())
                });
            let account_line = match bound_user {
                Some(user) => format!(
                    "{}：{}",
                    weixin_text(zh, "已绑定微信", "Linked WeChat"),
                    short_user(user)
                ),
                None => weixin_text(zh, "已绑定微信", "WeChat linked").to_string(),
            };
            let working_dir = snapshot.saved_working_dir();
            let active_session_id = snapshot.saved_active_session_id();
            let current_session_id = self
                .active_or_recent_conversation_index(cx)
                .map(|index| self.slots[index].panel.read(cx).session_id.clone());
            let is_current_bound = active_session_id.is_some()
                && active_session_id == current_session_id;
            let mut info = div()
                .flex()
                .flex_col()
                .gap(px(2.0))
                .w_full()
                .min_w_0()
                .child(div().text_color(theme.TEXT).child(account_line))
                .child(
                    div()
                        .text_size(crate::ui_scale::px(10.0))
                        .text_color(theme.TEXT_DIM)
                        .child(weixin_text(
                            zh,
                            "仅限本人白名单，未开启时零占用",
                            "Whitelisted to the bound account only; zero overhead while off",
                        )),
                );
            if let Some(dir) = working_dir.as_deref() {
                info = info.child(
                    div()
                        .debug_selector(|| "settings-weixin-working-dir".into())
                        .text_size(crate::ui_scale::px(10.0))
                        .text_color(theme.TEXT_DIM)
                        .truncate()
                        .child(format!(
                            "{}：{}",
                            weixin_text(zh, "当前目录", "Working folder"),
                            dir
                        )),
                );
            }
            let session_line = match active_session_id.as_deref() {
                Some(session_id) => {
                    let title = self
                        .sessions
                        .iter()
                        .find(|session| session.session_id == session_id)
                        .and_then(|session| session.title.as_deref())
                        .map(str::trim)
                        .filter(|title| !title.is_empty());
                    let display = match title {
                        Some(title) => format!("{title} · {}", short_session_id(session_id)),
                        None => session_id.to_string(),
                    };
                    let suffix = if is_current_bound {
                        format!("（{}）", weixin_text(zh, "当前会话", "current chat"))
                    } else {
                        String::new()
                    };
                    Some(format!(
                        "{}：{}{suffix}",
                        weixin_text(zh, "已绑定会话", "Bound chat"),
                        display
                    ))
                }
                None if phase == Phase::Connected => Some(format!(
                    "{}：{}",
                    weixin_text(zh, "当前会话", "Active session"),
                    weixin_text(zh, "待发首条消息创建", "Created on first message")
                )),
                None => None,
            };
            if let Some(line) = session_line {
                info = info.child(
                    div()
                        .debug_selector(|| "settings-weixin-active-session".into())
                        .text_size(crate::ui_scale::px(10.0))
                        .text_color(theme.TEXT_DIM)
                        .truncate()
                        .child(line),
                );
            }
            let bound_open_model = active_session_id.as_ref().and_then(|bound| {
                self.slots
                    .iter()
                    .find(|slot| slot.panel.read(cx).session_id == *bound)
                    .and_then(|slot| slot.panel.read(cx).model.clone())
                    .filter(|model| !model.trim().is_empty())
            });
            let model_line = bound_open_model
                .or_else(|| {
                    if is_current_bound {
                        self.active_session_model_info(cx)
                            .1
                            .filter(|model| !model.trim().is_empty())
                    } else {
                        None
                    }
                })
                .or_else(|| snapshot.saved_preferred_model())
                .unwrap_or_else(|| {
                    weixin_owned(
                        zh,
                        "跟随会话默认（打开会话后可直接切换）",
                        "Follows the chat default (switch it after opening the chat)",
                    )
                });
            info = info.child(
                div()
                    .debug_selector(|| "settings-weixin-model".into())
                    .text_size(crate::ui_scale::px(10.0))
                    .text_color(theme.TEXT_DIM)
                    .truncate()
                    .child(format!(
                        "{}：{}",
                        weixin_text(zh, "微信当前模型", "WeChat model"),
                        model_line
                    )),
            );
            if snapshot.runtime_degraded() && phase == Phase::Connected {
                info = info.child(
                    div()
                        .text_size(crate::ui_scale::px(10.0))
                        .text_color(theme.WARN)
                        .child(weixin_text(
                            zh,
                            "连接不稳定，桥接正在重连",
                            "Connection unstable, bridge reconnecting",
                        )),
                );
            }
            let mut actions = div().flex().flex_row().flex_wrap().items_center().gap_1();
            match phase {
                Phase::Connected => {
                    actions = actions.child(
                        action_pill(
                            "settings-weixin-stop",
                            weixin_text(zh, "停止桥接", "Stop bridge"),
                            false,
                        )
                        .on_mouse_down(
                            gpui::MouseButton::Left,
                            cx.listener(|this, _, _, cx| this.stop_weixin_bridge(cx)),
                        ),
                    );
                }
                Phase::Expired => {
                    actions = actions
                        .child(
                            action_pill(
                                "settings-weixin-start",
                                weixin_text(zh, "启动桥接", "Start bridge"),
                                false,
                            )
                            .on_mouse_down(
                                gpui::MouseButton::Left,
                                cx.listener(|this, _, _, cx| this.start_weixin_bridge(cx)),
                            ),
                        )
                        .child(
                            action_pill(
                                "settings-weixin-relogin",
                                weixin_text(zh, "重新扫码", "Scan again"),
                                false,
                            )
                            .on_mouse_down(
                                gpui::MouseButton::Left,
                                cx.listener(|this, _, _, cx| this.start_weixin_login(cx)),
                            ),
                        );
                }
                _ => {
                    actions = actions.child(
                        action_pill(
                            "settings-weixin-start",
                            weixin_text(zh, "启动桥接", "Start bridge"),
                            false,
                        )
                        .on_mouse_down(
                            gpui::MouseButton::Left,
                            cx.listener(|this, _, _, cx| this.start_weixin_bridge(cx)),
                        ),
                    );
                }
            }
            actions = actions.child(
                action_pill(
                    "settings-weixin-pick-dir",
                    weixin_text(zh, "选目录", "Choose folder"),
                    false,
                )
                .on_mouse_down(
                    gpui::MouseButton::Left,
                    cx.listener(|this, _, _, cx| this.pick_weixin_working_dir(cx)),
                ),
            );
            if current_session_id.is_some() && !is_current_bound {
                actions = actions.child(
                    action_pill(
                        "settings-weixin-bind-current-session",
                        weixin_text(zh, "绑定当前会话", "Bind current chat"),
                        true,
                    )
                    .on_mouse_down(
                        gpui::MouseButton::Left,
                        cx.listener(|this, _, _, cx| this.bind_current_weixin_session(cx)),
                    ),
                );
            }
            if let Some(session_id) = active_session_id.clone() {
                let working_dir_for_open = working_dir.clone();
                actions = actions.child(
                    action_pill(
                        "settings-weixin-open-session",
                        weixin_text(zh, "打开微信会话", "Open WeChat chat"),
                        false,
                    )
                    .on_mouse_down(
                        gpui::MouseButton::Left,
                        cx.listener(move |this, _, window, cx| {
                            this.open_weixin_session(
                                session_id.clone(),
                                working_dir_for_open.clone(),
                                window,
                                cx,
                            );
                        }),
                    ),
                );
            }
            actions = actions.child(
                action_pill(
                    "settings-weixin-logout",
                    weixin_text(zh, "退出解绑", "Unlink"),
                    false,
                )
                .on_mouse_down(
                    gpui::MouseButton::Left,
                    cx.listener(|this, _, _, cx| this.logout_weixin(cx)),
                ),
            );
            card = card.child(info).child(actions);
        }

        let error_line = self.weixin.error.clone().or_else(|| {
            snapshot
                .runtime
                .as_ref()
                .filter(|runtime| runtime.status == "error")
                .and_then(|runtime| runtime.last_error.clone())
        });
        if let Some(error) = error_line
            .map(|error| error.trim().to_string())
            .filter(|error| !error.is_empty())
        {
            card = card.child(
                div()
                    .debug_selector(|| "settings-weixin-error".into())
                    .w_full()
                    .min_w_0()
                    .px_2()
                    .py_1()
                    .rounded_md()
                    .bg(theme.ERROR_BG)
                    .text_color(theme.ERROR)
                    .text_size(crate::ui_scale::px(10.0))
                    .truncate()
                    .child(error),
            );
        }
        card.into_any_element()
    }
}

fn weixin_text(zh: bool, zh_text: &'static str, en_text: &'static str) -> &'static str {
    if zh { zh_text } else { en_text }
}

fn weixin_owned(zh: bool, zh_text: &'static str, en_text: &'static str) -> String {
    weixin_text(zh, zh_text, en_text).to_string()
}

fn short_user(user: &str) -> String {
    let count = user.chars().count();
    if count <= 24 {
        return user.to_string();
    }
    let prefix: String = user.chars().take(10).collect();
    let suffix: String = user.chars().skip(count - 6).collect();
    format!("{prefix}…{suffix}")
}

fn short_session_id(session_id: &str) -> String {
    let count = session_id.chars().count();
    if count <= 24 {
        return session_id.to_string();
    }
    let prefix: String = session_id.chars().take(14).collect();
    let suffix: String = session_id.chars().skip(count - 4).collect();
    format!("{prefix}…{suffix}")
}

fn bind_session_args(session_id: &str, working_dir: Option<&str>, model: Option<&str>) -> Vec<String> {
    let mut args = vec![
        "bind-session".to_string(),
        "--session-id".to_string(),
        session_id.trim().to_string(),
    ];
    if let Some(dir) = working_dir.map(str::trim).filter(|dir| !dir.is_empty()) {
        args.push("--working-dir".into());
        args.push(dir.to_string());
    }
    if let Some(model) = model.map(str::trim).filter(|model| !model.is_empty()) {
        args.push("--model".into());
        args.push(model.to_string());
    }
    args
}

fn spawn_bridge_cli(args: Vec<String>) {
    if !live() {
        return;
    }
    let Some(bridge) = resolve_bridge_binary() else {
        return;
    };
    std::thread::spawn(move || {
        let mut command = Command::new(bridge);
        command
            .args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        crate::platform::no_console_window(&mut command);
        if let Ok(mut child) = command.spawn() {
            let _ = child.wait();
        }
    });
}

fn action_pill(
    id: &'static str,
    label: impl Into<gpui::SharedString>,
    primary: bool,
) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .debug_selector(move || id.into())
        .flex_none()
        .px_3()
        .py(px(4.0))
        .rounded_full()
        .cursor_pointer()
        .text_size(crate::ui_scale::px(10.5))
        .when(primary, |el| {
            el.bg(Theme::global().ACCENT).text_color(Theme::global().BG)
        })
        .when(!primary, |el| {
            el.bg(Theme::global().TOOL_BG)
                .text_color(Theme::global().TEXT_DIM)
        })
        .hover(move |el| {
            if primary {
                el.opacity(0.88)
            } else {
                el.bg(Theme::global().HEADER_BG)
                    .text_color(Theme::global().TEXT)
            }
        })
        .child(label.into())
}

fn reap_login(mut login: LoginSession) {
    drop(login.stdin.take());
    let _ = login.child.kill();
    let _ = login.child.wait();
}

fn parse_login_event(line: &str) -> Option<LoginEvent> {
    let value: serde_json::Value = serde_json::from_str(line).ok()?;
    match value.get("event").and_then(|value| value.as_str())? {
        "qr" => Some(LoginEvent::Qr {
            url: value
                .get("url")
                .and_then(|value| value.as_str())
                .unwrap_or("")
                .to_string(),
            qrcode: value
                .get("qrcode")
                .and_then(|value| value.as_str())
                .unwrap_or("")
                .to_string(),
        }),
        "status" => Some(LoginEvent::Status(
            value
                .get("status")
                .and_then(|value| value.as_str())
                .unwrap_or("")
                .to_string(),
        )),
        "confirmed" => Some(LoginEvent::Confirmed),
        "error" => Some(LoginEvent::Error(
            value
                .get("message")
                .and_then(|value| value.as_str())
                .unwrap_or("")
                .to_string(),
        )),
        _ => None,
    }
}

fn state_dir() -> PathBuf {
    if let Some(override_dir) = std::env::var_os("JCODE_WEIXIN_STATE_DIR") {
        let path = PathBuf::from(&override_dir);
        if !override_dir.is_empty() && path.file_name().is_some() {
            return path;
        }
    }
    crate::platform_dirs::jcode_home()
        .map(|home| home.join("weixin-bridge"))
        .unwrap_or_else(|| std::env::temp_dir().join("jcode-weixin-bridge"))
}

fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Option<T> {
    let text = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}

fn bridge_binary_name() -> &'static str {
    if cfg!(windows) {
        "jcode-weixin-bridge.exe"
    } else {
        "jcode-weixin-bridge"
    }
}

/// Resolution order: the desktop executable's folder, sibling development
/// `target/release` or `target/debug` outputs, then `PATH`.
fn resolve_bridge_binary() -> Option<PathBuf> {
    let name = bridge_binary_name();
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let same_dir = dir.join(name);
        if same_dir.is_file() {
            return Some(same_dir);
        }
        for ancestor in dir.ancestors() {
            let direct = ancestor.join(name);
            if direct.is_file() {
                return Some(direct);
            }
            for profile in ["release", "debug"] {
                let candidate = ancestor.join("target").join(profile).join(name);
                if candidate.is_file() {
                    return Some(candidate);
                }
                let candidate = ancestor.join(profile).join(name);
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
    }
    let paths = std::env::var_os("PATH")?;
    std::env::split_paths(&paths)
        .map(|dir| dir.join(name))
        .find(|candidate| candidate.is_file())
}

fn bridge_now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or(0)
}

/// Real side effects (folder picker bridge call, processes) only outside
/// tests and offline screenshots.
fn live() -> bool {
    !cfg!(test) && !crate::harness::screenshot_mode()
}

/// Runs `jcode-weixin-bridge set-dir <dir>` synchronously; callers run this
/// on a background executor. On failure the bridge's own message is surfaced.
fn run_weixin_set_dir(dir: &str) -> Result<(), String> {
    let Some(bridge) = resolve_bridge_binary() else {
        return Err(missing_bridge_message());
    };
    let mut command = Command::new(&bridge);
    command
        .arg("set-dir")
        .arg(dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    crate::platform::no_console_window(&mut command);
    match command.output() {
        Ok(output) if output.status.success() => Ok(()),
        Ok(output) => {
            let detail = String::from_utf8_lossy(&output.stderr).trim().to_string();
            let detail = if detail.is_empty() {
                String::from_utf8_lossy(&output.stdout).trim().to_string()
            } else {
                detail
            };
            Err(if detail.is_empty() {
                weixin_owned(
                    jcode_desktop_i18n::is_zh(),
                    "切换微信工作文件夹失败，请重试",
                    "Could not change the WeChat working folder. Please try again.",
                )
            } else {
                detail
            })
        }
        Err(error) => Err(if jcode_desktop_i18n::is_zh() {
            format!("切换微信工作文件夹失败：{error}")
        } else {
            format!("Could not change the WeChat working folder: {error}")
        }),
    }
}

fn missing_bridge_message() -> String {
    weixin_owned(
        jcode_desktop_i18n::is_zh(),
        "未找到 jcode-weixin-bridge，请先构建或安装微信桥接组件",
        "jcode-weixin-bridge was not found. Build or install the WeChat bridge first.",
    )
}

fn spawn_error_message(error: &std::io::Error) -> String {
    if jcode_desktop_i18n::is_zh() {
        format!("启动微信桥接失败：{error}")
    } else {
        format!("Could not start the WeChat bridge: {error}")
    }
}

/// Parse `tasklist /FO CSV` output and verify the image name: only a row whose
/// first column contains `jcode-weixin-bridge` (case-insensitive) and whose second
/// column equals `pid` counts, so a reused PID owned by an unrelated process is never killed.
#[cfg(windows)]
fn tasklist_csv_matches_bridge(csv: &str, pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    let expected_pid = pid.to_string();
    for line in csv.lines() {
        let fields = parse_csv_fields(line);
        if fields.len() >= 2
            && fields[1].trim() == expected_pid
            && fields[0]
                .trim()
                .to_ascii_lowercase()
                .contains("jcode-weixin-bridge")
        {
            return true;
        }
    }
    false
}

/// Minimal CSV field parser handling quoted fields and doubled-quote escapes.
#[cfg(windows)]
fn parse_csv_fields(line: &str) -> Vec<String> {
    let mut fields = Vec::new();
    let mut current = String::new();
    let mut in_quotes = false;
    let mut chars = line.chars().peekable();
    while let Some(ch) = chars.next() {
        if in_quotes {
            if ch == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                    current.push('"');
                } else {
                    in_quotes = false;
                }
            } else {
                current.push(ch);
            }
        } else if ch == '"' {
            in_quotes = true;
        } else if ch == ',' {
            fields.push(std::mem::take(&mut current));
        } else {
            current.push(ch);
        }
    }
    fields.push(current);
    fields
}

#[cfg(windows)]
fn pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    let filter = format!("PID eq {pid}");
    let mut command = Command::new("tasklist");
    command
        .args(["/FI", filter.as_str(), "/NH", "/FO", "CSV"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    crate::platform::no_console_window(&mut command);
    match command.output() {
        Ok(output) => {
            tasklist_csv_matches_bridge(&String::from_utf8_lossy(&output.stdout), pid)
        }
        Err(_) => false,
    }
}

#[cfg(not(windows))]
fn pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    let pid_arg = pid.to_string();
    Command::new("kill")
        .args(["-0", pid_arg.as_str()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

#[cfg(windows)]
fn terminate_pid(pid: u32) {
    if pid == 0 || pid == std::process::id() {
        return;
    }
    // Re-verify the image name before killing; never terminate a reused PID.
    if !pid_alive(pid) {
        return;
    }
    let pid_arg = pid.to_string();
    let mut command = Command::new("taskkill");
    command
        .args(["/PID", pid_arg.as_str(), "/T", "/F"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    crate::platform::no_console_window(&mut command);
    let _ = command.status();
}

#[cfg(not(windows))]
fn terminate_pid(pid: u32) {
    if pid == 0 || pid == std::process::id() {
        return;
    }
    let pid_arg = pid.to_string();
    let _ = Command::new("kill")
        .args(["-TERM", pid_arg.as_str()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

#[cfg(test)]
mod weixin_tests {
    use super::*;

    fn snapshot_from(config_json: &str, runtime_json: &str) -> Snapshot {
        Snapshot {
            account: Some(AccountSnapshot {
                account_id: "acct".into(),
                user_id: "peer1".into(),
                bot_token: Some("bot-token-123456".into()),
                token: None,
            }),
            runtime: serde_json::from_str(runtime_json).unwrap(),
            config: serde_json::from_str(config_json).unwrap(),
            ..Snapshot::default()
        }
    }

    #[test]
    fn weixin_old_config_defaults_auto_start_true() {
        let config: ConfigSnapshot = serde_json::from_str(r#"{"working_dir":"D:/x"}"#).unwrap();
        assert!(config.auto_start);
        assert!(config.allow_from.is_empty());
        assert!(config.peers.is_empty());
        assert!(ConfigSnapshot::default().auto_start);
    }

    #[test]
    fn weixin_new_config_parses_peers_and_auto_start_false() {
        let snapshot = snapshot_from(
            r#"{"auto_start":false,"allow_from":["peer1"],"preferred_model":"top-model","peers":{"acct:peer1":{"active_session_id":"peer-sess","working_dir":"D:/peer","preferred_model":"peer-model","updated_at_ms":7}}}"#,
            r#"{"status":"running","bound_user":"peer1","active_session_id":"runtime-sess","working_dir":"D:/runtime","preferred_model":"runtime-model"}"#,
        );
        assert!(!snapshot.auto_start_enabled());
        assert_eq!(snapshot.saved_active_session_id().as_deref(), Some("peer-sess"));
        assert_eq!(snapshot.saved_preferred_model().as_deref(), Some("peer-model"));
        assert_eq!(snapshot.saved_working_dir().as_deref(), Some("D:/peer"));
        assert!(snapshot.has_login());
    }

    #[test]
    fn weixin_saved_values_fall_back_when_peer_key_misses() {
        let snapshot = snapshot_from(
            r#"{"active_session_id":"top-sess","working_dir":"D:/top","preferred_model":"top-model","peers":{"acct:other":{"active_session_id":"other-sess","preferred_model":"other-model"}}}"#,
            r#"{"status":"running","bound_user":"peer1","active_session_id":"runtime-sess","working_dir":"D:/runtime","preferred_model":"runtime-model"}"#,
        );
        // peer1 has no route, so runtime wins over top-level config.
        assert_eq!(snapshot.saved_active_session_id().as_deref(), Some("runtime-sess"));
        assert_eq!(snapshot.saved_preferred_model().as_deref(), Some("top-model"));
        assert_eq!(snapshot.saved_working_dir().as_deref(), Some("D:/runtime"));
        assert!(snapshot.auto_start_enabled());
    }

    #[test]
    fn weixin_degraded_runtime_still_phases_connected() {
        let state = State::default();
        *state.snapshot.borrow_mut() = snapshot_from(
            r#"{}"#,
            r#"{"status":"running","health":"degraded","bound_user":"peer1"}"#,
        );
        assert!(state.snapshot.borrow().runtime_degraded());
        assert_eq!(state.phase(), Phase::Connected);
    }

    #[test]
    fn weixin_guardian_decision_and_backoff() {
        assert!(guardian_should_start(true, true, false, false, false, false));
        assert!(!guardian_should_start(false, true, false, false, false, false));
        assert!(!guardian_should_start(true, false, false, false, false, false));
        assert!(!guardian_should_start(true, true, true, false, false, false));
        assert!(!guardian_should_start(true, true, false, true, false, false));
        assert!(!guardian_should_start(true, true, false, false, true, false));
        assert!(!guardian_should_start(true, true, false, false, false, true));
        assert_eq!(guardian_backoff_delay(0), Some(Duration::from_secs(5)));
        assert_eq!(guardian_backoff_delay(1), Some(Duration::from_secs(15)));
        assert_eq!(guardian_backoff_delay(2), Some(Duration::from_secs(30)));
        assert_eq!(guardian_backoff_delay(3), Some(Duration::from_secs(60)));
        assert_eq!(guardian_backoff_delay(4), Some(Duration::from_secs(60)));
        assert_eq!(guardian_backoff_delay(5), None);
    }

    #[test]
    fn weixin_guardian_state_gives_up_and_resets_on_running() {
        let now = Instant::now();
        let mut guardian = GuardianState::default();
        assert!(guardian.due(now));
        assert!(!guardian.record_failure(now));
        assert_eq!(guardian.failures, 1);
        assert!(!guardian.due(now + Duration::from_secs(4)));
        assert!(guardian.due(now + Duration::from_secs(5)));
        // Observing a live bridge clears backoff immediately.
        assert!(guardian.observe_running(now, true));
        assert_eq!(guardian.failures, 0);
        assert!(!guardian.gave_up);
        assert!(guardian.due(now));
        for _ in 0..GUARDIAN_MAX_FAILURES {
            guardian.record_failure(now);
        }
        assert_eq!(guardian.failures, GUARDIAN_MAX_FAILURES);
        assert!(guardian.gave_up);
        assert!(!guardian.due(now + Duration::from_secs(3600)));
        // Recovery (manual or external) clears the cap at once.
        assert!(guardian.observe_running(now, true));
        assert_eq!(guardian.failures, 0);
        assert!(!guardian.gave_up);
        assert!(guardian.due(now));
    }

    #[test]
    fn weixin_exit_75_is_already_running_not_a_failure() {
        assert_eq!(WEIXIN_EXIT_ALREADY_RUNNING, 75);
        assert_eq!(classify_serve_exit(Some(75)), ServeExitEffect::AlreadyRunning);
        assert_eq!(classify_serve_exit(Some(0)), ServeExitEffect::Clean);
        assert!(matches!(classify_serve_exit(Some(1)), ServeExitEffect::Failed { .. }));
        assert!(matches!(classify_serve_exit(None), ServeExitEffect::Failed { .. }));
        let now = Instant::now();
        let mut guardian = GuardianState::default();
        guardian.record_failure(now);
        guardian.record_failure(now);
        let effect = guardian.observe_serve_exit(now, Some(WEIXIN_EXIT_ALREADY_RUNNING));
        assert_eq!(effect, ServeExitEffect::AlreadyRunning);
        assert_eq!(guardian.failures, 2, "exit 75 must not add a failure");
        assert!(!guardian.gave_up);
        // A clean exit is not a failure either.
        assert_eq!(guardian.observe_serve_exit(now, Some(0)), ServeExitEffect::Clean);
        assert_eq!(guardian.failures, 2);
        // A nonzero, non-75 exit is exactly one failure.
        assert_eq!(
            guardian.observe_serve_exit(now, Some(1)),
            ServeExitEffect::Failed { gave_up: false }
        );
        assert_eq!(guardian.failures, 3);
    }

    #[test]
    fn weixin_guardian_stops_starting_at_failure_cap() {
        let now = Instant::now();
        let mut guardian = GuardianState::default();
        let mut last = false;
        for _ in 0..GUARDIAN_MAX_FAILURES {
            last = guardian.record_failure(now);
        }
        assert!(last);
        assert!(guardian.gave_up);
        assert!(!guardian.due(now + Duration::from_secs(3600)));
        assert!(!guardian_should_start(
            true,
            true,
            false,
            false,
            guardian.gave_up,
            false
        ));
        // Further failure reports cannot push it back into starting.
        assert!(!guardian.due(now));
        assert!(guardian.gave_up);
    }

    #[test]
    fn weixin_serve_child_timeout_only_after_grace() {
        let now = Instant::now();
        assert!(!serve_child_timed_out(Some(now), now, true, false));
        assert!(!serve_child_timed_out(
            Some(now),
            now + Duration::from_secs(3),
            true,
            false
        ));
        assert!(serve_child_timed_out(
            Some(now),
            now + Duration::from_secs(4),
            true,
            false
        ));
        assert!(!serve_child_timed_out(
            Some(now),
            now + Duration::from_secs(60),
            true,
            true
        ));
        assert!(!serve_child_timed_out(
            None,
            now + Duration::from_secs(60),
            true,
            false
        ));
    }

    #[test]
    fn weixin_has_login_requires_valid_bot_token() {
        let mut snapshot = snapshot_from(r#"{}"#, r#"{"status":"stopped"}"#);
        assert!(snapshot.has_login());
        for bad in [
            "",
            "   ",
            "abc",
            "test",
            "TEST",
            "dummy",
            "placeholder",
            "invalid",
            "none",
            "null",
            "your_token",
            "changeme",
            "token",
            "<abcd>",
            "  <token-value>  ",
            "ab cd",
            "abcd\tefgh",
        ] {
            snapshot.account.as_mut().unwrap().bot_token = Some(bad.to_string());
            assert!(!snapshot.has_login(), "token should be rejected: {bad:?}");
            assert!(!is_valid_bot_token(bad));
        }
        // Missing token entirely: account ids alone never count as logged in.
        snapshot.account.as_mut().unwrap().bot_token = None;
        assert!(!snapshot.has_login());
        snapshot.account.as_mut().unwrap().bot_token = Some("  bot-token-123456  ".into());
        assert!(snapshot.has_login());
    }

    #[test]
    fn weixin_bind_session_args_skip_empty_optionals() {
        assert_eq!(
            bind_session_args("sid", Some("D:/x"), Some("m1")),
            vec![
                "bind-session".to_string(),
                "--session-id".to_string(),
                "sid".to_string(),
                "--working-dir".to_string(),
                "D:/x".to_string(),
                "--model".to_string(),
                "m1".to_string(),
            ]
        );
        assert_eq!(
            bind_session_args("sid", Some("  "), None),
            vec![
                "bind-session".to_string(),
                "--session-id".to_string(),
                "sid".to_string(),
            ]
        );
    }
}
