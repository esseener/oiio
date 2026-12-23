//! [INPUT]: 依赖 serde/serde_json 读写 JSON，依赖 anyhow 统一错误，依赖 std 文件系统与时间。
//! [OUTPUT]: 提供隔离状态目录解析、Account/Config(BridgeConfig)/RuntimeState/PeerRoute 结构、原子读写、stop.flag、进程存活检测、ContextTokenStore、令牌校验与轮转日志。
//! [POS]: 状态层；ilink/media 不依赖它，bridge 通过它持久化登录凭据、配置与运行状态。
//! [PROTOCOL]: Update this header on change, then check CLAUDE.md

use anyhow::{Context, Result, anyhow};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const STATUS_STOPPED: &str = "stopped";
pub const STATUS_STARTING: &str = "starting";
pub const STATUS_RUNNING: &str = "running";
pub const STATUS_EXPIRED: &str = "expired";
pub const STATUS_DEGRADED: &str = "degraded";
pub const STATUS_ERROR: &str = "error";
/// `RuntimeState.health` 的健康值：桥接正常轮询。
pub const HEALTH_HEALTHY: &str = "healthy";

/// Windows 创建子进程时不闪控制台窗口的标志位。
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

const ACCOUNT_FILE: &str = "account.json";
const CONFIG_FILE: &str = "config.json";
const RUNTIME_FILE: &str = "runtime.json";
const STOP_FLAG_FILE: &str = "stop.flag";
const CONTEXT_TOKENS_FILE: &str = "context-tokens.json";
const SERVE_LOCK_FILE: &str = "serve.lock";
const BRIDGE_LOG_FILE: &str = "bridge.log";
const BRIDGE_LOG_ROTATED_FILE: &str = "bridge.log.1";
const BRIDGE_LOG_MAX_BYTES: u64 = 2 * 1024 * 1024;

/// 微信登录凭据，由 `login` 扫码确认后写入。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Account {
    #[serde(default)]
    pub bot_token: String,
    #[serde(default)]
    pub account_id: String,
    #[serde(default)]
    pub base_url: String,
    #[serde(default)]
    pub user_id: String,
}

/// 按 `account_id:peer_id` 持久化的单对端路由：会话、工作目录与偏好模型互不干扰。
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct PeerRoute {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub working_dir: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preferred_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at_ms: Option<i64>,
}

/// 旧 `config.json` 缺少 `auto_start` 时默认为 true，保证向后兼容。
pub fn default_auto_start() -> bool { true }

/// 桥接配置：白名单、工作目录、当前会话与长轮询游标。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Config {
    #[serde(default)]
    pub allow_from: Vec<String>,
    #[serde(default)]
    pub working_dir: Option<String>,
    #[serde(default)]
    pub active_session_id: Option<String>,
    #[serde(default)]
    pub get_updates_buf: String,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub peers: std::collections::BTreeMap<String, PeerRoute>,
    #[serde(default = "default_auto_start")]
    pub auto_start: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            allow_from: Vec::new(),
            working_dir: None,
            active_session_id: None,
            get_updates_buf: String::new(),
            peers: std::collections::BTreeMap::new(),
            auto_start: default_auto_start(),
        }
    }
}

/// `Config` 的别名，供使用 `BridgeConfig` 命名的调用方无缝接入，序列化格式不变。
#[allow(dead_code)]
pub type BridgeConfig = Config;

fn trimmed_non_empty(value: &str) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn normalized_optional(value: &Option<String>) -> Option<String> {
    value.as_deref().and_then(trimmed_non_empty)
}

impl Config {
    /// 把磁盘上外部（OiiO）更新的路由/配置字段合并到内存配置。
    /// 仅当内存 `get_updates_buf` 为空时才采用磁盘游标，绝不让外部改配置
    /// 导致长轮询游标回退或重复消费消息。
    pub fn merge_external_updates(&mut self, disk: Config) {
        let preserve_buf = !self.get_updates_buf.is_empty();
        let preserved_buf = self.get_updates_buf.clone();
        self.allow_from = disk.allow_from;
        self.working_dir = disk.working_dir;
        self.active_session_id = disk.active_session_id;
        self.peers = disk.peers;
        self.auto_start = disk.auto_start;
        if preserve_buf {
            self.get_updates_buf = preserved_buf;
        } else {
            self.get_updates_buf = disk.get_updates_buf;
        }
    }

    pub fn peer_route_key(account_id: &str, peer_id: &str) -> String {
        format!("{}:{}", account_id.trim(), peer_id.trim())
    }

    pub fn peer_route(&self, account_id: &str, peer_id: &str) -> Option<&PeerRoute> {
        self.peers.get(&Self::peer_route_key(account_id, peer_id))
    }

    pub fn resolve_peer_session(&self, account_id: &str, peer_id: &str) -> Option<String> {
        if let Some(route) = self.peer_route(account_id, peer_id) {
            if let Some(value) = normalized_optional(&route.active_session_id) {
                return Some(value);
            }
        }
        normalized_optional(&self.active_session_id)
    }

    pub fn resolve_peer_working_dir(&self, account_id: &str, peer_id: &str) -> Option<String> {
        if let Some(route) = self.peer_route(account_id, peer_id) {
            if let Some(value) = normalized_optional(&route.working_dir) {
                return Some(value);
            }
        }
        normalized_optional(&self.working_dir)
    }

    pub fn resolve_peer_model(&self, account_id: &str, peer_id: &str) -> Option<String> {
        self.peer_route(account_id, peer_id)
            .and_then(|route| normalized_optional(&route.preferred_model))
    }

    pub fn set_peer_session(
        &mut self,
        account_id: &str,
        peer_id: &str,
        session_id: Option<String>,
        working_dir: Option<String>,
        now_ms: i64,
    ) {
        let normalized_session = session_id.as_deref().and_then(trimmed_non_empty);
        let has_working_dir = working_dir.is_some();
        let normalized_working = working_dir.as_deref().and_then(trimmed_non_empty);
        let key = Self::peer_route_key(account_id, peer_id);
        let route = self.peers.entry(key).or_default();
        route.active_session_id = normalized_session.clone();
        if has_working_dir {
            route.working_dir = normalized_working.clone();
        }
        route.updated_at_ms = Some(now_ms);
        self.active_session_id = normalized_session;
        if has_working_dir {
            self.working_dir = normalized_working;
        }
    }

    pub fn set_peer_model(
        &mut self,
        account_id: &str,
        peer_id: &str,
        model: Option<String>,
        now_ms: i64,
    ) {
        let normalized = model.as_deref().and_then(trimmed_non_empty);
        let key = Self::peer_route_key(account_id, peer_id);
        let route = self.peers.entry(key).or_default();
        route.preferred_model = normalized;
        route.updated_at_ms = Some(now_ms);
    }
}

/// 运行状态快照，供桌面端 `status` 查询与 UI 展示。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeState {
    pub status: String,
    #[serde(default)]
    pub pid: Option<u32>,
    #[serde(default)]
    pub bound_user: Option<String>,
    #[serde(default)]
    pub working_dir: Option<String>,
    #[serde(default)]
    pub active_session_id: Option<String>,
    #[serde(default)]
    pub last_error: Option<String>,
    /// 健康子状态（`healthy` / `degraded`）；`status` 始终保持 OiiO 可识别的
    /// `running`，桌面端旧版不会把降级误判为停止。缺失时按 `None`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health: Option<String>,
    #[serde(default)]
    pub updated_at_ms: u64,
}

impl RuntimeState {
    pub fn new(status: &str) -> Self {
        Self {
            status: status.to_string(),
            pid: None,
            bound_user: None,
            working_dir: None,
            active_session_id: None,
            last_error: None,
            health: None,
            updated_at_ms: now_ms(),
        }
    }
}

/// 当前毫秒时间戳；系统时钟早于 1970 时返回 0。
pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or(0)
}

/// 解析状态目录：`JCODE_WEIXIN_STATE_DIR` > `$OIIO_HOME/weixin-bridge` >
/// `$JCODE_HOME/weixin-bridge` > `~/.oiio/weixin-bridge`。
/// 与桌面端 `platform_dirs::jcode_home()` 同一优先级（本 crate 不依赖
/// model，故在此复刻解析并用纯函数单测锁定顺序）。
pub fn state_dir() -> PathBuf {
    resolve_state_dir(
        std::env::var_os("JCODE_WEIXIN_STATE_DIR"),
        std::env::var_os("OIIO_HOME"),
        std::env::var_os("JCODE_HOME"),
        std::env::var_os("USERPROFILE"),
        std::env::var_os("HOME"),
        std::env::temp_dir(),
    )
}

fn resolve_state_dir(
    override_dir: Option<std::ffi::OsString>,
    oiio_home: Option<std::ffi::OsString>,
    jcode_home: Option<std::ffi::OsString>,
    user_profile: Option<std::ffi::OsString>,
    home: Option<std::ffi::OsString>,
    temp_fallback: PathBuf,
) -> PathBuf {
    let non_empty = |value: Option<std::ffi::OsString>| {
        value.filter(|value| !value.is_empty())
    };
    if let Some(override_dir) = non_empty(override_dir) {
        let path = PathBuf::from(&override_dir);
        if path.file_name().is_some() {
            return path;
        }
    }
    if let Some(home) = non_empty(oiio_home).or_else(|| non_empty(jcode_home)) {
        return PathBuf::from(home).join("weixin-bridge");
    }
    let home = non_empty(user_profile).or_else(|| non_empty(home));
    match home {
        Some(home) => PathBuf::from(home).join(".oiio").join("weixin-bridge"),
        None => temp_fallback.join("oiio-weixin-bridge"),
    }
}

pub fn account_path(dir: &Path) -> PathBuf {
    dir.join(ACCOUNT_FILE)
}

pub fn config_path(dir: &Path) -> PathBuf {
    dir.join(CONFIG_FILE)
}

pub fn runtime_path(dir: &Path) -> PathBuf {
    dir.join(RUNTIME_FILE)
}

pub fn stop_flag_path(dir: &Path) -> PathBuf {
    dir.join(STOP_FLAG_FILE)
}

fn ensure_dir(dir: &Path) -> Result<()> {
    fs::create_dir_all(dir)
        .with_context(|| format!("无法创建状态目录 {}", dir.display()))
}

fn read_json<T: DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(anyhow!(error)).with_context(|| format!("读取 {} 失败", path.display()));
        }
    };
    let value = serde_json::from_str(&text)
        .with_context(|| format!("解析 {} 失败", path.display()))?;
    Ok(Some(value))
}

/// 进程内单调序号，保证并发写盘的临时文件名互不冲突。
static ATOMIC_WRITE_SEQ: AtomicU64 = AtomicU64::new(0);
/// 进程级写盘串行锁：主线程与工作线程的状态写盘依次进行。
static STATE_WRITE_LOCK: Mutex<()> = Mutex::new(());
/// 日志轮转与写入串行锁，避免主线程与工作线程同时轮转损坏 `bridge.log`。
static BRIDGE_LOG_LOCK: Mutex<()> = Mutex::new(());

fn lock_unpoisoned(mutex: &Mutex<()>) -> std::sync::MutexGuard<'_, ()> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// 先写同目录临时文件再重命名，避免进程中断留下半截 JSON。
/// 临时名含 PID 与单调序号，进程内写盘由互斥锁串行；Windows rename
/// 失败时短暂重试，绝不删除目标文件，杜绝并发时 `config.json` 丢失。
fn atomic_write(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| anyhow!("路径没有父目录: {}", path.display()))?;
    ensure_dir(parent)?;
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| anyhow!("路径没有文件名: {}", path.display()))?;
    let _guard = lock_unpoisoned(&STATE_WRITE_LOCK);
    let seq = ATOMIC_WRITE_SEQ.fetch_add(1, Ordering::SeqCst);
    let tmp_path = parent.join(format!(".{file_name}.tmp-{}-{seq}", std::process::id()));
    fs::write(&tmp_path, bytes)
        .with_context(|| format!("写入临时文件 {} 失败", tmp_path.display()))?;
    let mut first_error: Option<std::io::Error> = None;
    for attempt in 0..6u32 {
        match fs::rename(&tmp_path, path) {
            Ok(()) => return Ok(()),
            Err(error) => {
                if first_error.is_none() {
                    first_error = Some(error);
                }
                // Windows 上目标被其他进程短暂占用时 rename 会失败，退避重试；切勿删目标文件。
                thread::sleep(Duration::from_millis(10u64 * (attempt as u64 + 1)));
            }
        }
    }
    let _ = fs::remove_file(&tmp_path);
    Err(anyhow!("替换 {} 失败（首次错误: {})", path.display(), first_error.unwrap()))
}

fn write_json<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    let json = serde_json::to_vec_pretty(value).context("序列化状态 JSON 失败")?;
    atomic_write(path, &json)
}

pub fn load_account(dir: &Path) -> Result<Option<Account>> {
    read_json(&account_path(dir))
}

pub fn save_account(dir: &Path, account: &Account) -> Result<()> {
    write_json(&account_path(dir), account)
}

/// 缺失或损坏时回退到默认配置；损坏的配置会记录警告并按空白名单处理（默认拒绝）。
pub fn load_config(dir: &Path) -> Config {
    match read_json::<Config>(&config_path(dir)) {
        Ok(Some(config)) => config,
        Ok(None) => Config::default(),
        Err(error) => {
            eprintln!("警告：配置文件不可用，已回退到默认配置：{error:#}");
            Config::default()
        }
    }
}

pub fn save_config(dir: &Path, config: &Config) -> Result<()> {
    write_json(&config_path(dir), config)
}

/// 读取 `config.json` 指纹（mtime + len）：文件不存在或元数据不可用时为 None。
pub fn config_file_fingerprint(dir: &Path) -> Option<(SystemTime, u64)> {
    let metadata = fs::metadata(config_path(dir)).ok()?;
    let modified = metadata.modified().ok()?;
    Some((modified, metadata.len()))
}

fn context_tokens_path(dir: &Path) -> PathBuf {
    dir.join(CONTEXT_TOKENS_FILE)
}

/// 按 `account_id:peer_id` 原子持久化的微信上下文令牌表，借鉴 Hermes `context-tokens.json`。
/// 落盘失败时回滚内存变更，保证内存与文件一致；加载失败安全降级为空表。
#[derive(Debug, Clone, Default)]
pub struct ContextTokenStore {
    dir: PathBuf,
    tokens: BTreeMap<String, String>,
}

impl ContextTokenStore {
    pub fn load(dir: &Path) -> Self {
        let tokens = match read_json::<BTreeMap<String, String>>(&context_tokens_path(dir)) {
            Ok(Some(tokens)) => tokens,
            _ => BTreeMap::new(),
        };
        Self {
            dir: dir.to_path_buf(),
            tokens,
        }
    }

    pub fn get(&self, account_id: &str, peer_id: &str) -> Option<String> {
        self.tokens.get(&Config::peer_route_key(account_id, peer_id)).cloned()
    }

    pub fn set(&mut self, account_id: &str, peer_id: &str, token: &str) -> Result<bool> {
        let Some(normalized) = trimmed_non_empty(token) else {
            return Ok(false);
        };
        let key = Config::peer_route_key(account_id, peer_id);
        if self.tokens.get(&key) == Some(&normalized) {
            return Ok(false);
        }
        let previous = self.tokens.insert(key.clone(), normalized);
        if let Err(error) = self.persist() {
            match previous {
                Some(old) => {
                    self.tokens.insert(key, old);
                }
                None => {
                    self.tokens.remove(&key);
                }
            }
            return Err(error);
        }
        Ok(true)
    }

    pub fn discard_if_matches(
        &mut self,
        account_id: &str,
        peer_id: &str,
        expected_token: &str,
    ) -> Result<bool> {
        let key = Config::peer_route_key(account_id, peer_id);
        let expected = expected_token.trim();
        if self.tokens.get(&key).map(|value| value.as_str()) != Some(expected) {
            return Ok(false);
        }
        let previous = self.tokens.remove(&key);
        if let Err(error) = self.persist() {
            if let Some(old) = previous {
                self.tokens.insert(key, old);
            }
            return Err(error);
        }
        Ok(true)
    }

    pub fn len(&self) -> usize {
        self.tokens.len()
    }

    #[allow(dead_code)]
    pub fn is_empty(&self) -> bool {
        self.tokens.is_empty()
    }

    fn persist(&self) -> Result<()> {
        write_json(&context_tokens_path(&self.dir), &self.tokens)
    }
}

/// 校验机器人令牌：去空白后长度至少 4，不是常见占位符，也不是 `<...>` 占位形式。
pub fn is_valid_bot_token(token: &str) -> bool {
    let trimmed = token.trim();
    if trimmed.chars().count() < 4 {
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
            | "none"
            | "null"
    )
}

pub fn bridge_log_path(dir: &Path) -> PathBuf {
    dir.join(BRIDGE_LOG_FILE)
}

/// 轻量轮转文件日志：单行写入，超过 2 MiB 轮转到 `bridge.log.1`，任何 IO 错误静默忽略。
pub fn append_bridge_log(dir: &Path, level: &str, message: &str) {
    let _guard = lock_unpoisoned(&BRIDGE_LOG_LOCK);
    let _ = append_bridge_log_inner(dir, level, message);
}

fn append_bridge_log_inner(dir: &Path, level: &str, message: &str) -> Result<()> {
    ensure_dir(dir)?;
    let path = bridge_log_path(dir);
    if let Ok(metadata) = fs::metadata(&path) {
        if metadata.len() > BRIDGE_LOG_MAX_BYTES {
            let rotated = dir.join(BRIDGE_LOG_ROTATED_FILE);
            let _ = fs::remove_file(&rotated);
            let _ = fs::rename(&path, &rotated);
        }
    }
    let single_line = message
        .replace("\r\n", "\\n")
        .replace('\n', "\\n")
        .replace('\r', "\\n");
    let line = format!("{} [{}] {}\n", now_ms(), level.trim(), single_line);
    let mut file = OpenOptions::new().create(true).append(true).open(&path)?;
    file.write_all(line.as_bytes())?;
    Ok(())
}

pub fn load_runtime(dir: &Path) -> Option<RuntimeState> {
    match read_json::<RuntimeState>(&runtime_path(dir)) {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("警告：运行状态文件不可用：{error:#}");
            None
        }
    }
}

pub fn save_runtime(dir: &Path, runtime: &RuntimeState) -> Result<()> {
    let mut snapshot = runtime.clone();
    snapshot.updated_at_ms = now_ms();
    write_json(&runtime_path(dir), &snapshot)
}

pub fn serve_lock_path(dir: &Path) -> PathBuf {
    dir.join(SERVE_LOCK_FILE)
}

/// 原子单实例锁守卫：持有期间同一 `state_dir` 只能有一个 `serve` 进程。
/// Windows 用共享模式 0 独占打开锁文件，进程崩溃/强杀后 OS 自动释放；
/// 非 Windows 用 `create_new` 与过期 PID 检测，`Drop` 时清理自己留下的文件。
pub struct InstanceLock {
    path: PathBuf,
    _file: fs::File,
}

impl InstanceLock {
    /// 尝试获取单实例锁：`Ok(Some)` 已持有，`Ok(None)` 被其他存活实例占用。
    pub fn try_acquire(dir: &Path) -> Result<Option<Self>> {
        ensure_dir(dir)?;
        let path = serve_lock_path(dir);
        #[cfg(windows)]
        {
            use std::io::{Seek, SeekFrom};
            use std::os::windows::fs::OpenOptionsExt;
            let opened = OpenOptions::new()
                .write(true)
                .create(true)
                .share_mode(0)
                .open(&path);
            match opened {
                Ok(mut file) => {
                    file.set_len(0)
                        .with_context(|| format!("截断单实例锁文件 {} 失败", path.display()))?;
                    file.seek(SeekFrom::Start(0))
                        .with_context(|| format!("定位单实例锁文件 {} 失败", path.display()))?;
                    writeln!(file, "{}", std::process::id())
                        .with_context(|| format!("写入单实例锁文件 {} 失败", path.display()))?;
                    file.flush().ok();
                    return Ok(Some(Self { path, _file: file }));
                }
                Err(error) => {
                    // 32 = ERROR_SHARING_VIOLATION，其他进程以共享模式 0 持有中。
                    if matches!(error.raw_os_error(), Some(32) | Some(5))
                        || error.kind() == std::io::ErrorKind::PermissionDenied
                    {
                        return Ok(None);
                    }
                    return Err(anyhow!(error))
                        .with_context(|| format!("打开单实例锁文件 {} 失败", path.display()));
                }
            }
        }
        #[cfg(not(windows))]
        {
            for attempt in 0..2u32 {
                match OpenOptions::new().write(true).create_new(true).open(&path) {
                    Ok(mut file) => {
                        writeln!(file, "{}", std::process::id())
                            .with_context(|| format!("写入单实例锁文件 {} 失败", path.display()))?;
                        file.flush().ok();
                        return Ok(Some(Self { path, _file: file }));
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                        if attempt == 1 {
                            return Ok(None);
                        }
                        let stale = match fs::read_to_string(&path) {
                            Ok(content) => content
                                .trim()
                                .parse::<u32>()
                                .map(|pid| pid == 0 || !pid_alive(pid))
                                .unwrap_or(true),
                            Err(_) => true,
                        };
                        if stale {
                            let _ = fs::remove_file(&path);
                            continue;
                        }
                        return Ok(None);
                    }
                    Err(error) => {
                        return Err(anyhow!(error))
                            .with_context(|| format!("创建单实例锁文件 {} 失败", path.display()));
                    }
                }
            }
            return Ok(None);
        }
    }
}

impl Drop for InstanceLock {
    fn drop(&mut self) {
        // Windows 仅靠关闭句柄释放内核独占锁；删文件路径会与接管者竞态，故不删。
        #[cfg(not(windows))]
        {
            if let Ok(content) = fs::read_to_string(&self.path) {
                if content.trim() == std::process::id().to_string() {
                    let _ = fs::remove_file(&self.path);
                }
            }
        }
        #[cfg(windows)]
        {
            let _ = &self.path;
        }
    }
}

/// 写入 stop.flag，请求正在运行的 `serve` 在两次轮询之间退出。
pub fn request_stop(dir: &Path) -> Result<()> {
    ensure_dir(dir)?;
    let path = stop_flag_path(dir);
    fs::write(&path, now_ms().to_string().as_bytes())
        .with_context(|| format!("写入 {} 失败", path.display()))
}

pub fn stop_requested(dir: &Path) -> bool {
    stop_flag_path(dir).exists()
}

/// 删除 stop.flag；文件本来不存在时视为成功。
pub fn clear_stop_flag(dir: &Path) -> Result<()> {
    let path = stop_flag_path(dir);
    match fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(anyhow!(error)).with_context(|| format!("删除 {} 失败", path.display())),
    }
}

/// 解析 `tasklist /FO CSV` 输出并核验进程映像名：仅当某行第一列映像名（忽略大小写）包含
/// `jcode-weixin-bridge` 且第二列 PID 与目标一致时才返回 `true`，防止 PID 被无关进程复用时误杀。
pub fn tasklist_csv_matches_bridge(csv: &str, pid: u32) -> bool {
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

/// 极简 CSV 字段解析：处理双引号包裹与双引号转义，足够解析 tasklist 的 CSV 输出。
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

/// 在不使用 unsafe 平台 API 的前提下检测进程是否存活。
/// Windows 上还必须验明映像名是微信桥接进程，PID 被复用给无关进程时视为不存活。
#[cfg(windows)]
pub fn pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    let filter = format!("PID eq {pid}");
    let mut command = std::process::Command::new("tasklist");
    command
        .args(["/FI", filter.as_str(), "/NH", "/FO", "CSV"]);
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    let output = command.output();
    match output {
        Ok(output) => {
            let stdout = String::from_utf8_lossy(&output.stdout);
            tasklist_csv_matches_bridge(&stdout, pid)
        }
        Err(_) => false,
    }
}

/// POSIX 平台用 `kill -0` 探测进程是否存在。
#[cfg(not(windows))]
pub fn pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    std::process::Command::new("kill")
        .args(["-0", &pid.to_string()])
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

/// 强制终止进程（Windows: `taskkill /T /F`；POSIX: `kill -TERM`），仅通过安全 Command API。
#[cfg(windows)]
fn terminate_pid(pid: u32) {
    if pid == 0 || pid == std::process::id() {
        return;
    }
    // 终止前再次核验映像名是微信桥接进程；PID 已被无关进程复用时绝不误杀。
    if !pid_alive(pid) {
        return;
    }
    let pid_arg = pid.to_string();
    let mut command = std::process::Command::new("taskkill");
    command
        .args(["/PID", pid_arg.as_str(), "/T", "/F"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    let _ = command.status();
}

/// POSIX 平台先发送 SIGTERM 请求进程退出。
#[cfg(not(windows))]
fn terminate_pid(pid: u32) {
    if pid == 0 || pid == std::process::id() {
        return;
    }
    let pid_arg = pid.to_string();
    let _ = std::process::Command::new("kill")
        .args(["-TERM", pid_arg.as_str()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

/// 单实例接管：若 runtime.json 记录了另一个仍存活的桥接进程，先写 stop.flag
/// 请其优雅退出，最多等待 1200ms；仍未退出则强制终止，确保同一时刻只有一个
/// 实例轮询微信 iLink。
pub fn stop_existing_bridge(dir: &Path, current_pid: u32) {
    let Some(runtime) = load_runtime(dir) else {
        return;
    };
    let Some(old_pid) = runtime.pid.filter(|pid| *pid != 0 && *pid != current_pid) else {
        return;
    };
    if !pid_alive(old_pid) {
        return;
    }
    if let Err(error) = request_stop(dir) {
        eprintln!("警告：写入停机标记失败，将继续尝试终止旧桥接进程：{error:#}");
    }
    for _ in 0..12 {
        thread::sleep(Duration::from_millis(100));
        if !pid_alive(old_pid) {
            return;
        }
    }
    if pid_alive(old_pid) {
        terminate_pid(old_pid);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_dir_uses_oiio_weixin_bridge_suffix() {
        let dir = state_dir();
        assert!(dir.ends_with(Path::new(".oiio").join("weixin-bridge")) ||
            dir.ends_with(Path::new("weixin-bridge")) ||
            std::env::var_os("JCODE_WEIXIN_STATE_DIR").is_some());
    }

    #[test]
    fn resolve_state_dir_precedence_oiio_then_jcode_then_dot_oiio() {
        let os = |s: &str| Some(s.into());
        let temp = PathBuf::from("/tmp");
        // OIIO_HOME 最大。
        assert_eq!(
            resolve_state_dir(None, os("/oiio"), os("/jcode"), os("/u"), os("/h"), temp.clone()),
            PathBuf::from("/oiio/weixin-bridge")
        );
        // 空 OIIO_HOME 视为未设置，回落 JCODE_HOME。
        assert_eq!(
            resolve_state_dir(None, os(""), os("/jcode"), os("/u"), os("/h"), temp.clone()),
            PathBuf::from("/jcode/weixin-bridge")
        );
        assert_eq!(
            resolve_state_dir(None, None, os("/jcode"), os("/u"), os("/h"), temp.clone()),
            PathBuf::from("/jcode/weixin-bridge")
        );
        // 都未设置：USERPROFILE 优先于 HOME，拼 .oiio。
        assert_eq!(
            resolve_state_dir(None, None, None, os("/u"), os("/h"), temp.clone()),
            PathBuf::from("/u/.oiio/weixin-bridge")
        );
        assert_eq!(
            resolve_state_dir(None, None, None, None, os("/h"), temp.clone()),
            PathBuf::from("/h/.oiio/weixin-bridge")
        );
        // 无家目录：临时回落。
        assert_eq!(
            resolve_state_dir(None, None, None, None, None, temp),
            PathBuf::from("/tmp/oiio-weixin-bridge")
        );
    }

    #[test]
    fn resolve_state_dir_override_wins_over_oiio_home() {
        let os = |s: &str| Some(s.into());
        assert_eq!(
            resolve_state_dir(
                os("/custom/state"),
                os("/oiio"),
                None,
                None,
                None,
                PathBuf::from("/tmp"),
            ),
            PathBuf::from("/custom/state")
        );
    }

    #[test]
    fn account_config_runtime_round_trip() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();

        assert!(load_account(dir).unwrap().is_none());
        let account = Account {
            bot_token: "token-123".into(),
            account_id: "bot-42".into(),
            base_url: "https://ilinkai.weixin.qq.com".into(),
            user_id: "owner-1".into(),
        };
        save_account(dir, &account).unwrap();
        assert_eq!(load_account(dir).unwrap(), Some(account));

        let mut config = load_config(dir);
        assert!(config.allow_from.is_empty());
        config.allow_from = vec!["owner-1".into()];
        config.working_dir = Some("D:/work".into());
        config.active_session_id = Some("ses_1".into());
        config.get_updates_buf = "cursor-1".into();
        save_config(dir, &config).unwrap();
        assert_eq!(load_config(dir), config);

        assert!(load_runtime(dir).is_none());
        let mut runtime = RuntimeState::new(STATUS_RUNNING);
        runtime.pid = Some(4321);
        runtime.bound_user = Some("owner-1".into());
        save_runtime(dir, &runtime).unwrap();
        let loaded = load_runtime(dir).unwrap();
        assert_eq!(loaded.status, STATUS_RUNNING);
        assert_eq!(loaded.pid, Some(4321));
        assert_eq!(loaded.bound_user.as_deref(), Some("owner-1"));
        assert!(loaded.updated_at_ms > 0);

        // 原子写入不残留临时文件。
        let leftovers: Vec<_> = fs::read_dir(dir)
            .unwrap()
            .filter_map(|entry| entry.ok())
            .filter(|entry| entry.file_name().to_string_lossy().contains(".tmp-"))
            .collect();
        assert!(leftovers.is_empty());
    }

    #[test]
    fn stop_flag_round_trip() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        assert!(!stop_requested(dir));
        request_stop(dir).unwrap();
        assert!(stop_requested(dir));
        clear_stop_flag(dir).unwrap();
        assert!(!stop_requested(dir));
        // 重复清理仍然成功。
        clear_stop_flag(dir).unwrap();
    }

    #[test]
    fn corrupt_config_falls_back_to_empty_allowlist() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        fs::write(config_path(dir), b"{not json").unwrap();
        let config = load_config(dir);
        assert!(config.allow_from.is_empty());
    }

    #[test]
    fn tasklist_csv_matches_bridge_accepts_bridge_process() {
        let csv = "\"jcode-weixin-bridge.exe\",\"4321\",\"Console\",\"1\",\"8,000 K\"\r\n";
        assert!(tasklist_csv_matches_bridge(csv, 4321));
        let upper = "\"JCODE-WEIXIN-BRIDGE.EXE\",\"4321\",\"Console\",\"1\",\"8,000 K\"\n";
        assert!(tasklist_csv_matches_bridge(upper, 4321));
    }

    #[test]
    fn tasklist_csv_matches_bridge_rejects_unrelated_and_mismatched() {
        let notepad = "\"notepad.exe\",\"4321\",\"Console\",\"1\",\"8,000 K\"\n";
        assert!(!tasklist_csv_matches_bridge(notepad, 4321));
        let other_pid = "\"jcode-weixin-bridge.exe\",\"9999\",\"Console\",\"1\",\"8,000 K\"\n";
        assert!(!tasklist_csv_matches_bridge(other_pid, 4321));
        assert!(!tasklist_csv_matches_bridge(notepad, 0));
        assert!(!tasklist_csv_matches_bridge("", 4321));
    }

    #[test]
    fn tasklist_csv_matches_bridge_rejects_chinese_error_lines() {
        let info = "信息: 没有运行与指定条件匹配的任务。\n";
        assert!(!tasklist_csv_matches_bridge(info, 4321));
        let error_line = "错误: 没有找到进程 \"4321\"\n";
        assert!(!tasklist_csv_matches_bridge(error_line, 4321));
    }

    #[test]
    fn status_degraded_constant() {
        assert_eq!(STATUS_DEGRADED, "degraded");
        assert_eq!(STATUS_STARTING, "starting");
        assert_eq!(STATUS_RUNNING, "running");
        assert_eq!(STATUS_STOPPED, "stopped");
        assert_eq!(STATUS_EXPIRED, "expired");
    }

    #[test]
    fn legacy_config_json_without_peers_deserializes_and_omits_peers() {
        let legacy = r#"{"allow_from":["owner-1"],"working_dir":"D:/work","active_session_id":"ses_old","get_updates_buf":"cursor-1"}"#;
        let config: Config = serde_json::from_str(legacy).unwrap();
        assert!(config.peers.is_empty());
        assert_eq!(config.active_session_id.as_deref(), Some("ses_old"));
        assert_eq!(config.working_dir.as_deref(), Some("D:/work"));
        // 别名与原名是同一类型。
        let aliased: BridgeConfig = config.clone();
        assert_eq!(aliased, config);
        let serialized = serde_json::to_string(&config).unwrap();
        assert!(!serialized.contains("\"peers\""));
        assert!(serialized.contains("ses_old"));
    }

    #[test]
    fn peer_route_key_trims_both_sides() {
        assert_eq!(Config::peer_route_key(" acct ", " peer "), "acct:peer");
        assert_eq!(BridgeConfig::peer_route_key("a", "p"), "a:p");
    }

    #[test]
    fn peer_resolve_falls_back_to_top_level_and_prefers_peer() {
        let mut config = Config {
            working_dir: Some("D:/top".into()),
            active_session_id: Some("ses_top".into()),
            ..Config::default()
        };
        // 无 peer 路由时回退顶层（旧配置兼容）。
        assert_eq!(config.resolve_peer_session("acct", "peer"), Some("ses_top".into()));
        assert_eq!(config.resolve_peer_working_dir("acct", "peer"), Some("D:/top".into()));
        assert_eq!(config.resolve_peer_model("acct", "peer"), None);
        assert!(config.peer_route("acct", "peer").is_none());

        // peer 为空白时仍回退顶层，模型无回退。
        config.peers.insert(
            Config::peer_route_key("acct", "peer"),
            PeerRoute {
                active_session_id: Some("   ".into()),
                working_dir: Some(String::new()),
                preferred_model: Some("  ".into()),
                updated_at_ms: Some(1),
            },
        );
        assert_eq!(config.resolve_peer_session(" acct ", " peer "), Some("ses_top".into()));
        assert_eq!(config.resolve_peer_working_dir("acct", "peer"), Some("D:/top".into()));
        assert_eq!(config.resolve_peer_model("acct", "peer"), None);

        // peer 非空时优先 peer。
        config.peers.insert(
            Config::peer_route_key("acct", "peer"),
            PeerRoute {
                active_session_id: Some("ses_peer".into()),
                working_dir: Some("D:/peer".into()),
                preferred_model: Some("model-x".into()),
                updated_at_ms: Some(2),
            },
        );
        assert_eq!(config.resolve_peer_session("acct", "peer"), Some("ses_peer".into()));
        assert_eq!(config.resolve_peer_working_dir("acct", "peer"), Some("D:/peer".into()));
        assert_eq!(config.resolve_peer_model("acct", "peer"), Some("model-x".into()));
        assert_eq!(
            config.peer_route("acct", "peer").and_then(|route| route.updated_at_ms),
            Some(2)
        );
    }

    #[test]
    fn set_peer_session_syncs_top_level_and_preserves_model() {
        let mut config = Config::default();
        config.set_peer_model("acct", "peer", Some("model-x".into()), 100);
        config.set_peer_session(
            "acct",
            "peer",
            Some("ses_1".into()),
            Some("D:/work".into()),
            200,
        );
        let route = config.peer_route("acct", "peer").unwrap();
        assert_eq!(route.active_session_id.as_deref(), Some("ses_1"));
        assert_eq!(route.working_dir.as_deref(), Some("D:/work"));
        assert_eq!(route.preferred_model.as_deref(), Some("model-x"));
        assert_eq!(route.updated_at_ms, Some(200));
        // 桌面端只读顶层字段时仍能看到最新会话与目录。
        assert_eq!(config.active_session_id.as_deref(), Some("ses_1"));
        assert_eq!(config.working_dir.as_deref(), Some("D:/work"));
        assert_eq!(config.resolve_peer_session("acct", "peer"), Some("ses_1".into()));

        // working_dir 为 None 时不清除 peer 与顶层工作目录，仅更新会话。
        config.set_peer_session("acct", "peer", Some("ses_2".into()), None, 300);
        let route = config.peer_route("acct", "peer").unwrap();
        assert_eq!(route.active_session_id.as_deref(), Some("ses_2"));
        assert_eq!(route.working_dir.as_deref(), Some("D:/work"));
        assert_eq!(route.updated_at_ms, Some(300));
        assert_eq!(config.active_session_id.as_deref(), Some("ses_2"));
        assert_eq!(config.working_dir.as_deref(), Some("D:/work"));
    }

    #[test]
    fn set_peer_model_blank_normalizes_to_none_and_preserves_session() {
        let mut config = Config::default();
        config.set_peer_session(
            "acct",
            "peer",
            Some("ses_1".into()),
            Some("D:/work".into()),
            10,
        );
        config.set_peer_model("acct", "peer", Some("  model-x  ".into()), 20);
        assert_eq!(config.resolve_peer_model("acct", "peer"), Some("model-x".into()));
        assert_eq!(config.peer_route("acct", "peer").unwrap().updated_at_ms, Some(20));
        assert_eq!(config.resolve_peer_session("acct", "peer"), Some("ses_1".into()));

        config.set_peer_model("acct", "peer", Some("   ".into()), 30);
        assert_eq!(config.resolve_peer_model("acct", "peer"), None);
        let route = config.peer_route("acct", "peer").unwrap();
        assert_eq!(route.preferred_model, None);
        assert_eq!(route.active_session_id.as_deref(), Some("ses_1"));
        assert_eq!(route.updated_at_ms, Some(30));
    }

    #[test]
    fn config_with_peers_round_trips_through_save_load() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let mut config = Config::default();
        config.set_peer_session(
            "acct",
            "peer",
            Some("ses_1".into()),
            Some("D:/work".into()),
            42,
        );
        config.set_peer_model("acct", "peer", Some("model-x".into()), 43);
        save_config(dir, &config).unwrap();
        let text = fs::read_to_string(config_path(dir)).unwrap();
        assert!(text.contains("\"peers\""));
        assert!(text.contains("acct:peer"));
        assert_eq!(load_config(dir), config);
    }

    #[test]
    fn context_token_store_persists_and_reloads() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let mut store = ContextTokenStore::load(dir);
        assert!(store.is_empty());
        assert_eq!(store.len(), 0);
        assert_eq!(store.get("acct", "peer"), None);

        assert!(!store.set("acct", "peer", "   ").unwrap());
        assert!(store.is_empty());
        assert!(!dir.join("context-tokens.json").exists());

        assert!(store.set(" acct ", " peer ", "  tok-1  ").unwrap());
        assert_eq!(store.get("acct", "peer"), Some("tok-1".into()));
        assert_eq!(store.len(), 1);
        assert!(!store.set("acct", "peer", "tok-1").unwrap());
        assert!(store.set("acct", "peer", "tok-2").unwrap());
        assert!(store.set("acct", "other", "tok-3").unwrap());
        assert_eq!(store.len(), 2);

        // 文件为 BTreeMap JSON，键是 peer_route_key。
        let parsed: std::collections::BTreeMap<String, String> =
            serde_json::from_str(&fs::read_to_string(dir.join("context-tokens.json")).unwrap())
                .unwrap();
        assert_eq!(parsed.get("acct:peer").map(|value| value.as_str()), Some("tok-2"));

        let reloaded = ContextTokenStore::load(dir);
        assert_eq!(reloaded.get("acct", "peer"), Some("tok-2".into()));
        assert_eq!(reloaded.get("acct", "other"), Some("tok-3".into()));
        assert_eq!(reloaded.len(), 2);
    }

    #[test]
    fn context_token_store_missing_or_corrupt_loads_empty() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        assert!(ContextTokenStore::load(dir).is_empty());
        fs::write(dir.join("context-tokens.json"), b"{not json").unwrap();
        let store = ContextTokenStore::load(dir);
        assert!(store.is_empty());
        assert_eq!(store.get("acct", "peer"), None);
    }

    #[test]
    fn context_token_store_discard_if_matches_protects_new_token() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let mut store = ContextTokenStore::load(dir);
        assert!(store.set("acct", "peer", "tok-new").unwrap());
        // 旧 token 试图删除新 token 时不误删。
        assert!(!store.discard_if_matches("acct", "peer", "tok-old").unwrap());
        assert_eq!(store.get("acct", "peer"), Some("tok-new".into()));
        // 匹配（含空白归一化）时删除并落盘。
        assert!(store.discard_if_matches("acct", "peer", "  tok-new  ").unwrap());
        assert_eq!(store.get("acct", "peer"), None);
        assert!(!store.discard_if_matches("acct", "peer", "tok-new").unwrap());
        assert!(ContextTokenStore::load(dir).is_empty());
        // 不存在的键删除返回 false。
        let mut reloaded = ContextTokenStore::load(dir);
        assert!(!reloaded.discard_if_matches("acct", "missing", "tok-new").unwrap());
    }

    #[test]
    fn is_valid_bot_token_accepts_real_and_rejects_placeholders() {
        assert!(is_valid_bot_token("bot-token-123456"));
        assert!(is_valid_bot_token("  abcd  "));
        assert!(!is_valid_bot_token(""));
        assert!(!is_valid_bot_token("   "));
        assert!(!is_valid_bot_token("abc"));
        for placeholder in [
            "your_token",
            "your-token",
            "changeme",
            "placeholder",
            "token",
            "test",
            "dummy",
            "none",
            "null",
            "YOUR_TOKEN",
            "Your-Token",
            "  ChangeMe  ",
        ] {
            assert!(!is_valid_bot_token(placeholder), "placeholder 应拒绝: {placeholder}");
        }
        assert!(!is_valid_bot_token("<your_token>"));
        assert!(!is_valid_bot_token("<abcd>"));
        assert!(!is_valid_bot_token("  <token-value>  "));
    }

    #[test]
    fn bridge_log_writes_single_line_with_timestamp() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        assert_eq!(bridge_log_path(dir), dir.join("bridge.log"));
        append_bridge_log(dir, "INFO", "hello\nsecond line\r\nthird");
        let content = fs::read_to_string(bridge_log_path(dir)).unwrap();
        assert_eq!(content.lines().count(), 1);
        assert!(content.contains("[INFO]"));
        assert!(content.contains("hello\\nsecond line\\nthird"));
        let timestamp = content.split_whitespace().next().unwrap();
        assert!(timestamp.chars().all(|ch| ch.is_ascii_digit()));
        assert!(timestamp.len() >= 10);

        // 不存在的嵌套目录会自动创建且不 panic。
        let nested = dir.join("nested").join("logs");
        append_bridge_log(&nested, "ERROR", "boom");
        assert!(fs::read_to_string(bridge_log_path(&nested))
            .unwrap()
            .contains("boom"));
    }

    #[test]
    fn bridge_log_rotates_when_over_two_mib() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let oversized = vec![b'x'; 2 * 1024 * 1024 + 1];
        fs::write(bridge_log_path(dir), &oversized).unwrap();
        append_bridge_log(dir, "WARN", "after-rotation");
        let rotated = dir.join("bridge.log.1");
        assert!(rotated.exists());
        assert_eq!(fs::metadata(&rotated).unwrap().len(), oversized.len() as u64);
        let current = fs::read_to_string(bridge_log_path(dir)).unwrap();
        assert!(current.contains("after-rotation"));
        assert!(current.lines().count() == 1);
        assert!(current.len() < oversized.len());
    }

    #[test]
    fn instance_lock_is_exclusive_and_released_on_drop() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let first = InstanceLock::try_acquire(dir).unwrap();
        assert!(first.is_some());
        let second = InstanceLock::try_acquire(dir).unwrap();
        assert!(second.is_none(), "同一目录第二次获取应被拒绝");
        drop(first);
        let third = InstanceLock::try_acquire(dir).unwrap();
        assert!(third.is_some(), "释放后应可重新获取");
    }

    #[test]
    fn instance_lock_reclaims_stale_pid_file() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        fs::write(serve_lock_path(dir), "999999\n").unwrap();
        let lock = InstanceLock::try_acquire(dir).unwrap();
        assert!(lock.is_some(), "锁文件留有已死 PID 时应可接管");
    }

    #[test]
    fn runtime_health_round_trip_and_legacy_json() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let mut runtime = RuntimeState::new(STATUS_RUNNING);
        runtime.pid = Some(4321);
        runtime.health = Some(STATUS_DEGRADED.to_string());
        runtime.last_error = Some("轮询失败".to_string());
        save_runtime(dir, &runtime).unwrap();
        let loaded = load_runtime(dir).unwrap();
        assert_eq!(loaded.health.as_deref(), Some(STATUS_DEGRADED));
        assert_eq!(loaded.status, STATUS_RUNNING);
        // 旧版 runtime.json 没有 health 字段时应可正常加载。
        let legacy = r#"{"status":"running","pid":7,"updated_at_ms":1}"#;
        let parsed: RuntimeState = serde_json::from_str(legacy).unwrap();
        assert_eq!(parsed.health, None);
    }

    #[test]
    fn concurrent_atomic_writes_keep_files_intact() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().to_path_buf();
        let mut handles = Vec::new();
        for index in 0..8u32 {
            let thread_dir = dir.clone();
            handles.push(thread::spawn(move || {
                for round in 0..10u32 {
                    let mut config = Config::default();
                    config.working_dir = Some(format!("D:/work-{index}-{round}"));
                    save_config(&thread_dir, &config).unwrap();
                    let mut runtime = RuntimeState::new(STATUS_RUNNING);
                    runtime.pid = Some(1000 + index);
                    save_runtime(&thread_dir, &runtime).unwrap();
                }
            }));
        }
        for handle in handles {
            handle.join().unwrap();
        }
        // 并发写后两个文件均应可解析且未丢失。
        let config = load_config(&dir);
        assert!(config.working_dir.unwrap().starts_with("D:/work-"));
        assert!(runtime_path(&dir).exists());
        let runtime = load_runtime(&dir).expect("runtime.json 应完整可读");
        assert_eq!(runtime.status, STATUS_RUNNING);
    }

    #[test]
    fn legacy_config_without_auto_start_defaults_true() {
        let legacy = r#"{"allow_from":["owner-1"],"get_updates_buf":"c1"}"#;
        let config: Config = serde_json::from_str(legacy).unwrap();
        assert!(config.auto_start);
        assert!(Config::default().auto_start);
        let explicit_false: Config = serde_json::from_str(r#"{"auto_start":false}"#).unwrap();
        assert!(!explicit_false.auto_start);
    }

    #[test]
    fn merge_external_updates_absorbs_fields_but_preserves_nonempty_buf() {
        let mut memory = Config::default();
        memory.allow_from = vec!["old".into()];
        memory.working_dir = Some("D:/old".into());
        memory.active_session_id = Some("ses_old".into());
        memory.get_updates_buf = "cursor-memory".into();
        memory.auto_start = true;
        let mut disk = Config::default();
        disk.allow_from = vec!["new".into()];
        disk.working_dir = Some("D:/new".into());
        disk.active_session_id = Some("ses_new".into());
        disk.get_updates_buf = "cursor-disk".into();
        disk.auto_start = false;
        disk.set_peer_model("acct", "new", Some("model-x".into()), 42);
        memory.merge_external_updates(disk);
        assert_eq!(memory.allow_from, vec!["new".to_string()]);
        assert_eq!(memory.working_dir.as_deref(), Some("D:/new"));
        assert_eq!(memory.active_session_id.as_deref(), Some("ses_new"));
        assert!(!memory.auto_start);
        assert_eq!(memory.get_updates_buf, "cursor-memory");
        assert_eq!(memory.resolve_peer_model("acct", "new").as_deref(), Some("model-x"));
        // 内存游标为空时才采用磁盘游标。
        let mut empty_memory = Config::default();
        let mut disk2 = Config::default();
        disk2.get_updates_buf = "cursor-disk-2".into();
        empty_memory.merge_external_updates(disk2);
        assert_eq!(empty_memory.get_updates_buf, "cursor-disk-2");
    }

    #[test]
    fn config_file_fingerprint_tracks_save() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        assert_eq!(config_file_fingerprint(dir), None);
        let mut config = Config::default();
        config.working_dir = Some("D:/work".into());
        save_config(dir, &config).unwrap();
        let first = config_file_fingerprint(dir).expect("应有指纹");
        assert!(first.1 > 0);
        config.working_dir = Some("D:/a-longer-work-dir".into());
        save_config(dir, &config).unwrap();
        let second = config_file_fingerprint(dir).expect("应有指纹");
        assert_ne!(first, second);
    }
}
