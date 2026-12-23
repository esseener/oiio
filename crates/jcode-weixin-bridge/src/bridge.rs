//! [INPUT]: 依赖 crate::ilink 的协议客户端、crate::media 的媒体编解码、crate::state 的持久化与 jcode-sdk。
//! [OUTPUT]: 提供 `login`/`serve`/`status`/`logout`/`set-dir`/`bind-session`/`set-model`/`set-auto-start` 入口，以及白名单判定、命令解析、去重环与文本分块等纯函数。
//! [POS]: 编排层；main 只做参数解析与本模块分发，serve 串起微信长轮询、Jcode 会话与媒体收发。
//! [PROTOCOL]: Update this header on change, then check CLAUDE.md

use crate::ilink::{
    BOT_AGENT, FIXED_BASE_URL, ITEM_FILE, ITEM_IMAGE, ITEM_VIDEO, ITEM_VOICE, IlinkClient,
    LOGIN_TIMEOUT_SECS, MSG_TYPE_USER, WeixinMessage, api_error, build_text_message, extract_text,
    is_context_token_error, is_rate_limited, is_session_expired, is_session_expired_error,
    is_session_timeout, message_identity, normalize_base_url, poll_backoff_secs,
};
use crate::media;
use crate::state::{
    self, Account, Config, ContextTokenStore, RuntimeState, STATUS_DEGRADED, STATUS_ERROR,
    STATUS_EXPIRED, STATUS_RUNNING, STATUS_STARTING, STATUS_STOPPED, is_valid_bot_token,
};
use anyhow::{Context, Result, anyhow, bail};
use jcode_sdk::{
    ConnectOptions, HistoryMessage, JcodeClient, RunOptions, SessionInfo, TurnResult,
};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, mpsc};
use std::thread;
use std::time::{Duration, Instant};

/// 单条微信文本消息的最大字符数；超出后按换行或字符边界切块。
pub const MAX_TEXT_CHUNK_CHARS: usize = 1800;
const DEDUPE_CAPACITY: usize = 512;
const MAX_QR_REFRESHES: usize = 3;
const VOICE_NO_STT_NOTE: &str = "[收到一条语音消息（无转写文字）]";
const IMAGE_ONLY_PROMPT: &str = "请查看我发送的图片并回复。";
const EMPTY_REPLY_NOTE: &str = "（Jcode 没有返回文字回复）";
const SEND_FILE_OPEN: &str = "[SEND_FILE:";
/// 已有存活桥接实例时 `serve` 的专用退出码：守护脚本见此码直接退出、不重启不冲突。
pub const EXIT_ALREADY_RUNNING: u8 = 75;
const DEFAULT_PROMPT_TIMEOUT_SECS: u64 = 600;
const PROMPT_TIMEOUT_ENV: &str = "JCODE_WEIXIN_PROMPT_TIMEOUT_SECS";

/// 哨兵错误：仅用于让 `main` 把「已有存活实例」映射为退出码 75，与普通失败（1）区分。
#[derive(Debug)]
pub struct AlreadyRunning;
impl std::fmt::Display for AlreadyRunning {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "已有微信桥接实例正在运行，拒绝重复启动 serve")
    }
}
impl std::error::Error for AlreadyRunning {}

const HELP_TEXT: &str = "\
可用命令：
/help 查看帮助
/new [名称|目录] 新建会话（名称作标题，目录为已有路径时在该目录新建）
/sessions [数量] 列出最近会话（默认10，上限20），选中的标 *
/use <编号|会话ID|ID前缀> 切换到该会话（别名 /session、/attach）
/models 列出可用模型（标出当前与覆盖模型）
/model 查看模型；/model <编号|模型名> 切换并保存为默认；/model reset 清除默认
/work 一屏查看当前会话、模型、桥接状态和最近对话
/status 查看桥接详细状态
/stop 停止当前会话正在进行的回复
/cd <目录> 切换工作目录并新建会话
/send <文件路径> 发送图片或文件到微信
直接发送文字、语音、图片或文件即可与 Jcode 对话。";

fn emit_event(event: Value) {
    println!("{event}");
    let _ = std::io::stdout().flush();
}

// ---------------------------------------------------------------------------
// login
// ---------------------------------------------------------------------------

/// 扫码登录：stdout 逐行输出 NDJSON 事件，确认后原子保存凭据并锁定白名单。
pub fn run_login(working_dir: Option<String>) -> Result<()> {
    match login_inner(working_dir) {
        Ok(()) => Ok(()),
        Err(error) => {
            let msg = format!("{error:#}");
            state::append_bridge_log(&state::state_dir(), "ERROR", &format!("登录失败：{msg}"));
            emit_event(json!({ "event": "error", "message": msg }));
            Err(error)
        }
    }
}

fn login_inner(working_dir: Option<String>) -> Result<()> {
    let dir = state::state_dir();
    std::fs::create_dir_all(&dir)
        .with_context(|| format!("无法创建状态目录 {}", dir.display()))?;
    let client = IlinkClient::new(FIXED_BASE_URL, "")?;
    let started = Instant::now();
    let mut poll_base_url = FIXED_BASE_URL.to_string();
    let mut refreshes = 0usize;

    loop {
        if started.elapsed() > Duration::from_secs(LOGIN_TIMEOUT_SECS) {
            bail!("登录超时（{LOGIN_TIMEOUT_SECS} 秒），请重新发起登录");
        }
        let qr = client.fetch_qr_code()?;
        if qr.qrcode.trim().is_empty() {
            bail!("get_bot_qrcode 未返回二维码内容");
        }
        emit_event(json!({
            "event": "qr",
            "url": qr.qrcode_img_content,
            "qrcode": qr.qrcode,
        }));
        let mut verify_code: Option<String> = None;
        let mut last_status = String::new();

        loop {
            if started.elapsed() > Duration::from_secs(LOGIN_TIMEOUT_SECS) {
                bail!("登录超时（{LOGIN_TIMEOUT_SECS} 秒），请重新发起登录");
            }
            let status = client.poll_qr_status(&poll_base_url, &qr.qrcode, verify_code.as_deref())?;
            match status.status.as_str() {
                "wait" | "scaned" => {
                    if last_status != status.status {
                        emit_event(json!({ "event": "status", "status": status.status }));
                        last_status = status.status.clone();
                    }
                }
                "need_verifycode" => {
                    emit_event(json!({ "event": "status", "status": "need_verifycode" }));
                    last_status = "need_verifycode".to_string();
                    eprintln!("请输入扫码页面显示的验证码：");
                    let mut line = String::new();
                    let read = std::io::stdin()
                        .lock()
                        .read_line(&mut line)
                        .context("读取验证码失败")?;
                    if read == 0 {
                        bail!("等待验证码输入时标准输入已关闭");
                    }
                    let trimmed = line.trim();
                    verify_code = if trimmed.is_empty() {
                        None
                    } else {
                        Some(trimmed.to_string())
                    };
                }
                "scaned_but_redirect" | "binded_redirect" => {
                    if let Some(host) = status
                        .redirect_host
                        .as_deref()
                        .map(str::trim)
                        .filter(|host| !host.is_empty())
                    {
                        poll_base_url = normalize_base_url(&format!("https://{host}"));
                    } else if status.status == "binded_redirect" {
                        bail!("二维码已被其他微信账号绑定，请重新发起登录");
                    }
                }
                "expired" => {
                    emit_event(json!({ "event": "status", "status": "expired" }));
                    refreshes += 1;
                    if refreshes > MAX_QR_REFRESHES {
                        bail!("二维码已过期，请重新发起登录");
                    }
                    break;
                }
                "verify_code_blocked" => {
                    bail!("验证码已失效或被限制，请重新发起登录");
                }
                "confirmed" => {
                    let bot_token = status
                        .bot_token
                        .unwrap_or_default()
                        .trim()
                        .to_string();
                    if bot_token.is_empty() {
                        bail!("登录确认响应缺少 bot_token");
                    }
                    let account = Account {
                        bot_token,
                        account_id: status
                            .ilink_bot_id
                            .unwrap_or_default()
                            .trim()
                            .to_string(),
                        base_url: normalize_base_url(status.baseurl.as_deref().unwrap_or("")),
                        user_id: status
                            .ilink_user_id
                            .unwrap_or_default()
                            .trim()
                            .to_string(),
                    };
                    state::save_account(&dir, &account)?;
                    let mut config = state::load_config(&dir);
                    if !account.user_id.is_empty() {
                        config.allow_from = vec![account.user_id.clone()];
                    }
                    // 已保存且有效的 working_dir 优先：重新登录不覆盖用户选定的目录。
                    let saved_working_dir_valid = config
                        .working_dir
                        .as_deref()
                        .map(str::trim)
                        .filter(|dir| !dir.is_empty())
                        .is_some_and(|dir| Path::new(dir).is_dir());
                    if !saved_working_dir_valid {
                        if let Some(dir_arg) = working_dir
                            .as_deref()
                            .map(str::trim)
                            .filter(|dir| !dir.is_empty())
                        {
                            config.working_dir = Some(dir_arg.to_string());
                        }
                    }
                    // 新登录重新绑定账号，清理旧会话与旧游标。
                    config.active_session_id = None;
                    config.get_updates_buf.clear();
                    state::save_config(&dir, &config)?;
                    state::append_bridge_log(
                        &dir,
                        "INFO",
                        &format!("微信登录成功 account={}", account.account_id),
                    );
                    emit_event(json!({
                        "event": "confirmed",
                        "account_id": account.account_id,
                        "user_id": account.user_id,
                    }));
                    return Ok(());
                }
                other => {
                    if last_status != other {
                        eprintln!("收到未处理的扫码状态：{other}");
                        last_status = other.to_string();
                    }
                    thread::sleep(Duration::from_millis(300));
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// serve
// ---------------------------------------------------------------------------

/// 获取 serve 单实例锁。
/// 默认（`replace == false`）：锁被存活实例占用时只写日志并返回
/// `AlreadyRunning`（main 映射为退出码 75），绝不停止/覆写存活实例。
/// 仅显式 `--replace` 时才先请求旧实例退出再重试接管。
fn acquire_serve_lock(dir: &Path, replace: bool) -> Result<state::InstanceLock> {
    let my_pid = std::process::id();
    match state::InstanceLock::try_acquire(dir) {
        Ok(Some(lock)) => Ok(lock),
        Ok(None) if !replace => {
            let msg = "已有微信桥接实例正在运行，拒绝重复启动 serve（退出码 75，未停止旧实例、未覆写 runtime.json）";
            state::append_bridge_log(dir, "WARN", msg);
            Err(AlreadyRunning.into())
        }
        Ok(None) => {
            state::append_bridge_log(
                dir,
                "WARN",
                "serve 指定 --replace：请求存活的旧桥接实例退出后重试接管",
            );
            state::stop_existing_bridge(dir, my_pid);
            for _ in 0..20 {
                thread::sleep(Duration::from_millis(100));
                match state::InstanceLock::try_acquire(dir) {
                    Ok(Some(lock)) => return Ok(lock),
                    Ok(None) => continue,
                    Err(error) => {
                        let msg = format!("获取单实例锁失败：{error:#}");
                        state::append_bridge_log(dir, "ERROR", &msg);
                        bail!(msg);
                    }
                }
            }
            let msg = "已有微信桥接实例正在运行，拒绝重复启动 serve（未覆写 runtime.json）";
            state::append_bridge_log(dir, "ERROR", msg);
            Err(AlreadyRunning.into())
        }
        Err(error) => {
            let msg = format!("获取单实例锁失败：{error:#}");
            state::append_bridge_log(dir, "ERROR", &msg);
            bail!(msg)
        }
    }
}

/// 启动配置初始化：`working_dir` 无实际变更时绝不写盘（不覆写 OiiO 并发写入）；
/// 确需变更时先重读磁盘最新配置合并外部字段，再写入启动解析出的工作目录。
fn prepare_serve_config(
    dir: &Path,
    initial: Config,
    cli_working_dir: Option<String>,
) -> Result<(Config, PathBuf)> {
    let mut candidate = initial.clone();
    let working_path = resolve_working_dir(cli_working_dir, &mut candidate)?;
    let desired_working_dir = candidate.working_dir.clone();
    if desired_working_dir == initial.working_dir {
        return Ok((initial, working_path));
    }
    let disk = state::load_config(dir);
    let mut merged = candidate;
    merged.merge_external_updates(disk);
    merged.working_dir = desired_working_dir;
    state::save_config(dir, &merged)?;
    Ok((merged, working_path))
}

fn load_and_prepare_serve_config(
    dir: &Path,
    cli_working_dir: Option<String>,
) -> Result<(Config, PathBuf)> {
    let initial = state::load_config(dir);
    prepare_serve_config(dir, initial, cli_working_dir)
}

/// 长轮询微信消息并转发给本地 Jcode 守护进程，直到 stop.flag 或登录过期。
pub fn run_serve(working_dir: Option<String>, replace: bool) -> Result<()> {
    let dir = state::state_dir();
    std::fs::create_dir_all(&dir)
        .with_context(|| format!("无法创建状态目录 {}", dir.display()))?;
    let my_pid = std::process::id();
    state::append_bridge_log(&dir, "INFO", &format!("serve 启动中 pid={my_pid}"));
    let _serve_lock = acquire_serve_lock(&dir, replace)?;
    let account = match state::load_account(&dir)? {
        Some(account) => account,
        None => {
            let msg = "尚未登录微信，请先运行 jcode-weixin-bridge login".to_string();
            state::append_bridge_log(&dir, "ERROR", &msg);
            let mut runtime = RuntimeState::new(STATUS_STOPPED);
            runtime.last_error = Some(msg);
            let _ = state::save_runtime(&dir, &runtime);
            bail!("尚未登录微信桥接，请先运行 `jcode-weixin-bridge login` 扫码登录");
        }
    };
    if !state::is_valid_bot_token(&account.bot_token) {
        let msg = "bot_token 无效或为占位符，请重新运行 login 扫码登录".to_string();
        state::append_bridge_log(&dir, "ERROR", &msg);
        let mut runtime = RuntimeState::new(STATUS_STOPPED);
        runtime.last_error = Some(msg.clone());
        let _ = state::save_runtime(&dir, &runtime);
        bail!(msg);
    }
    state::clear_stop_flag(&dir)?;

    // 无 working_dir 实际变更时不写盘；确需变更时 prepare 内部已重读磁盘合并后保存。
    // ServeContext::new 将按当前文件计算指纹，后续热感知与写盘前合并继续防覆写。
    let (config, working_dir) = load_and_prepare_serve_config(&dir, working_dir)?;
    let ilink = IlinkClient::new(&account.base_url, &account.bot_token)?;
    let mut context = ServeContext::new(dir, account, config, working_dir, ilink);
    context.set_status(STATUS_STARTING, None);
    state::append_bridge_log(
        &context.dir,
        "INFO",
        &format!(
            "serve 启动 pid={my_pid} account={} working_dir={}",
            context.account.account_id,
            context.working_dir.display()
        ),
    );
    match context.serve_loop() {
        Ok(()) => {
            state::append_bridge_log(&context.dir, "INFO", "serve 优雅停止（主循环正常退出）");
            state::append_bridge_log(&context.dir, "INFO", "serve 正常退出");
            Ok(())
        }
        Err(error) => {
            let msg = format!("{error:#}");
            state::append_bridge_log(&context.dir, "ERROR", &format!("serve 异常退出：{msg}"));
            context.set_status(STATUS_ERROR, Some(msg));
            Err(error)
        }
    }
}

/// 工作目录优先级：已保存且有效的 `config.working_dir`（用户通过 `/cd` 或
/// Settings 选定）> 命令行 `--working-dir` > 当前目录。桌面端启动时传入的
/// 兜底 `--working-dir` 不得覆盖用户已保存的微信项目目录。
fn resolve_working_dir(cli: Option<String>, config: &mut Config) -> Result<PathBuf> {
    if let Some(saved) = config
        .working_dir
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
    {
        let candidate = PathBuf::from(&saved);
        if candidate.is_dir() {
            config.working_dir = Some(saved);
            return Ok(candidate);
        }
    }
    if let Some(value) = cli
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
    {
        let candidate = PathBuf::from(&value);
        if candidate.is_dir() {
            config.working_dir = Some(value);
            return Ok(candidate);
        }
    }
    let candidate = std::env::current_dir().context("无法获取当前工作目录")?;
    if !candidate.is_dir() {
        bail!("工作目录不存在或不是目录：{}", candidate.display());
    }
    config.working_dir = Some(candidate.to_string_lossy().to_string());
    Ok(candidate)
}

/// 连接失败是否属于可重试的瞬时故障（管道忙、连接被拒、断开等）。
fn is_transient_connect_error(error: &jcode_sdk::Error) -> bool {
    if matches!(
        error.kind,
        jcode_sdk::ErrorKind::ConnectFailed
            | jcode_sdk::ErrorKind::Disconnected
            | jcode_sdk::ErrorKind::Transport
            | jcode_sdk::ErrorKind::Timeout
    ) {
        return true;
    }
    let text = format!("{error}").to_ascii_lowercase();
    [
        "pipe busy",
        "os error 231",
        "connectionrefused",
        "connection refused",
        "disconnected",
        "connect_failed",
        "broken pipe",
    ]
    .iter()
    .any(|needle| text.contains(needle))
}

struct JcodeConn {
    client: Option<JcodeClient>,
}

impl JcodeConn {
    fn new() -> Self {
        Self { client: None }
    }

    fn invalidate(&mut self) {
        self.client = None;
    }

    fn client(&mut self) -> Result<JcodeClient> {
        if let Some(client) = &self.client {
            if !client.is_closed() {
                return Ok(client.clone());
            }
        }
        self.client = None;
        const BACKOFFS: [Duration; 2] = [Duration::from_millis(150), Duration::from_millis(350)];
        let mut last_error: Option<jcode_sdk::Error> = None;
        let mut last_was_transient = false;
        for attempt in 0..3 {
            let options = ConnectOptions {
                client_name: BOT_AGENT.to_string(),
                ..Default::default()
            };
            match JcodeClient::connect(options) {
                Ok(client) => {
                    self.client = Some(client.clone());
                    return Ok(client);
                }
                Err(error) => {
                    last_was_transient = is_transient_connect_error(&error);
                    last_error = Some(error);
                    if !last_was_transient || attempt == 2 {
                        break;
                    }
                    thread::sleep(BACKOFFS[attempt]);
                }
            }
        }
        let error = last_error.expect("connect retry loop must record an error");
        if last_was_transient {
            Err(anyhow!("连接本地 Jcode 引擎失败（已自动重试）：{error}"))
        } else {
            Err(anyhow!("连接本地 Jcode 引擎失败：{error}"))
        }
    }
}

/// 配置与文件指纹同锁：避免指纹与配置两把锁之间的竞态。
struct ConfigState {
    config: Config,
    fingerprint: Option<(std::time::SystemTime, u64)>,
}

struct ServeContext {
    dir: PathBuf,
    account: Account,
    /// 配置真源：主循环与提示词工作线程共享同一份，禁止各自持有旧快照覆写。
    config: Arc<Mutex<ConfigState>>,
    working_dir: PathBuf,
    ilink: IlinkClient,
    conn: JcodeConn,
    /// 运行态真源：主循环与工作线程共享，工作线程不得用启动快照覆写。
    runtime: Arc<Mutex<RuntimeState>>,
    dedupe: DedupeRing,
    /// 令牌表真源：主循环与工作线程共享，禁止旧表覆写新令牌。
    token_store: Arc<Mutex<ContextTokenStore>>,
    typing_tickets: HashMap<String, String>,
    /// 按 `account:peer` 缓存最近一次会话列表，供 `/use <编号>` 直接选择。
    sessions_cache: HashMap<String, Vec<SessionInfo>>,
    /// 按 `account:peer` 缓存最近一次模型列表，供 `/model <编号>` 选择。
    models_cache: HashMap<String, Vec<String>>,
    /// 后台提示词任务是否正在执行；主循环据此抢占 `/stop` 并拒绝并发普通消息。
    prompt_busy: Arc<AtomicBool>,
    /// 后台任务当前会话 ID（主循环 `/stop` 短连接取消时读取）。
    prompt_session: Arc<Mutex<Option<String>>>,
    /// 后台任务完成时回传的新会话 ID，主循环排空后同步内存配置。
    prompt_outcome_rx: Option<mpsc::Receiver<Option<String>>>,
}

impl ServeContext {
    fn new(
        dir: PathBuf,
        account: Account,
        config: Config,
        working_dir: PathBuf,
        ilink: IlinkClient,
    ) -> Self {
        let mut runtime = RuntimeState::new(STATUS_STARTING);
        runtime.pid = Some(std::process::id());
        runtime.bound_user = config.allow_from.first().cloned().or_else(|| {
            if account.user_id.trim().is_empty() {
                None
            } else {
                Some(account.user_id.clone())
            }
        });
        runtime.working_dir = Some(working_dir.to_string_lossy().to_string());
        runtime.active_session_id = config.active_session_id.clone();
        let prompt_session = Arc::new(Mutex::new(config.active_session_id.clone()));
        let token_store = Arc::new(Mutex::new(ContextTokenStore::load(&dir)));
        let fingerprint = state::config_file_fingerprint(&dir);
        Self {
            dir,
            account,
            config: Arc::new(Mutex::new(ConfigState { config, fingerprint })),
            working_dir,
            ilink,
            conn: JcodeConn::new(),
            runtime: Arc::new(Mutex::new(runtime)),
            dedupe: DedupeRing::new(DEDUPE_CAPACITY),
            token_store,
            typing_tickets: HashMap::new(),
            sessions_cache: HashMap::new(),
            models_cache: HashMap::new(),
            prompt_busy: Arc::new(AtomicBool::new(false)),
            prompt_session,
            prompt_outcome_rx: None,
        }
    }

    /// 锁定共享真源；中毒时取回内部值继续工作，避免一次 panic 后全链路失效。
    fn shared_lock<T>(shared: &Arc<Mutex<T>>) -> MutexGuard<'_, T> {
        shared.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn config_snapshot(&self) -> Config {
        Self::shared_lock(&self.config).config.clone()
    }

    /// 在已持有 config 锁时检查磁盘指纹并热合并外部更新；返回是否吸收了更新。
    fn sync_config_locked(guard: &mut ConfigState, dir: &Path) -> bool {
        let current = state::config_file_fingerprint(dir);
        if current == guard.fingerprint {
            return false;
        }
        let disk = state::load_config(dir);
        guard.config.merge_external_updates(disk);
        guard.fingerprint = current;
        true
    }

    /// 外部（OiiO）改写 `config.json` 后零重启热加载路由与模型配置。
    fn sync_config_from_disk_if_changed(&self) -> bool {
        let changed = {
            let mut guard = Self::shared_lock(&self.config);
            Self::sync_config_locked(&mut guard, &self.dir)
        };
        if changed {
            self.blog("INFO", "检测到外部更新 config.json，已热加载路由与模型配置");
        }
        changed
    }

    fn runtime_snapshot(&self) -> RuntimeState {
        Self::shared_lock(&self.runtime).clone()
    }

    /// 在锁内更新配置、于同一把锁内落盘并返回更新后快照。
    /// 更新与写盘同锁完成，杜绝「锁外用旧快照覆写并发新值」的竞态；写盘仅为本地小 JSON 同步 IO，不跨越任何异步边界。
    fn update_config(&self, update: impl FnOnce(&mut Config)) -> Config {
        let mut guard = Self::shared_lock(&self.config);
        // 写盘前先合并磁盘外部改动（OiiO 刚写入的绑定/模型），杜绝旧内存覆写。
        let externally_changed = Self::sync_config_locked(&mut guard, &self.dir);
        update(&mut guard.config);
        match state::save_config(&self.dir, &guard.config) {
            Ok(()) => {
                guard.fingerprint = state::config_file_fingerprint(&self.dir);
            }
            Err(error) => {
                eprintln!("警告：保存配置失败：{error:#}");
                self.blog("ERROR", &format!("保存配置失败：{error:#}"));
            }
        }
        if externally_changed {
            self.blog("INFO", "检测到外部更新 config.json，已热加载路由与模型配置");
        }
        guard.config.clone()
    }

    /// 在锁内更新运行态、于同一把锁内落盘并返回更新后快照。
    fn update_runtime(&self, update: impl FnOnce(&mut RuntimeState)) -> RuntimeState {
        let mut guard = Self::shared_lock(&self.runtime);
        update(&mut guard);
        if let Err(error) = state::save_runtime(&self.dir, &guard) {
            eprintln!("警告：写入运行状态失败：{error:#}");
        }
        guard.clone()
    }

    fn working_dir_string(&self) -> String {
        self.working_dir.to_string_lossy().to_string()
    }

    fn account_id_str(&self) -> &str {
        self.account.account_id.trim()
    }

    fn peer_cache_key(&self, peer_id: &str) -> String {
        Config::peer_route_key(self.account_id_str(), peer_id)
    }

    fn blog(&self, level: &str, message: &str) {
        state::append_bridge_log(&self.dir, level, message);
    }

    /// 记录最近错误到共享运行态并落盘（不改变桥接状态），供桌面端与 `/status` 查看。
    fn note_last_error(&mut self, message: &str) {
        // update_runtime 已在锁内完成更新与落盘。
        let _ = self.update_runtime(|runtime| {
            runtime.last_error = Some(message.to_string());
            runtime.updated_at_ms = state::now_ms();
        });
        self.blog("WARN", message);
    }

    /// 解析该 peer 的工作目录：peer 记录优先（回退顶层配置），无效时保留当前目录。
    fn peer_working_dir(&mut self, peer_id: &str) -> PathBuf {
        if let Some(saved) = self
            .config_snapshot()
            .resolve_peer_working_dir(self.account_id_str(), peer_id)
        {
            let candidate = PathBuf::from(&saved);
            if candidate.is_dir() {
                self.working_dir = candidate;
            } else {
                self.blog(
                    "WARN",
                    &format!("peer={peer_id} 保存的工作目录无效：{saved}，沿用当前目录"),
                );
            }
        }
        self.working_dir.clone()
    }

    /// 发送前解析令牌：本次消息令牌优先，否则读持久化表；仍为空则拦截不发。
    fn resolve_outbound_token(&self, peer_id: &str, provided: &str) -> String {
        if !provided.trim().is_empty() {
            return provided.to_string();
        }
        Self::shared_lock(&self.token_store)
            .get(self.account_id_str(), peer_id)
            .unwrap_or_default()
    }

    /// 解析出站令牌并拦截空令牌：为空时写日志并返回 `None`，全部出站路径共用。
    fn outbound_token_or_log(&self, peer_id: &str, provided: &str, source: &str) -> Option<String> {
        let token = self.resolve_outbound_token(peer_id, provided);
        if token.trim().is_empty() {
            self.blog(
                "ERROR",
                &format!("{source} context_token 缺失，已拦截发送 peer={peer_id}（请让用户先给机器人发一条消息）"),
            );
            return None;
        }
        Some(token)
    }

    /// 发送失败分级：会话过期标记 expired；令牌异常安全清除旧令牌（防误删并发新令牌）。
    fn classify_send_error(&mut self, peer_id: &str, used_token: &str, error_text: &str) {
        if is_session_expired_error(error_text) {
            let msg = format!("微信登录已过期，发送失败：{error_text}");
            self.blog("ERROR", &msg);
            self.set_status(STATUS_EXPIRED, Some(msg));
            return;
        }
        if is_context_token_error(error_text) {
            let account_id = self.account_id_str().to_string();
            // guard 在整个 discard（含内部 persist 落盘）期间持有，确保更新与写盘同锁原子完成。
            let mut guard = Self::shared_lock(&self.token_store);
            let discard_result = guard.discard_if_matches(&account_id, peer_id, used_token);
            drop(guard);
            match discard_result {
                Ok(true) => self.blog(
                    "WARN",
                    &format!("context_token 异常已清除旧令牌 peer={peer_id}：{error_text}"),
                ),
                Ok(false) => self.blog(
                    "WARN",
                    &format!("context_token 异常但无匹配旧令牌可清除 peer={peer_id}：{error_text}"),
                ),
                Err(error) => self.blog(
                    "ERROR",
                    &format!("清除 context_token 失败 peer={peer_id}：{error:#}"),
                ),
            }
            return;
        }
        self.blog("ERROR", &format!("发送微信消息失败 peer={peer_id}：{error_text}"));
    }

    /// 按 peer 持久化会话与目录（同步顶层字段保证 OiiO 兼容），并刷新 runtime.json。
    /// 配置与运行态均为共享真源，更新与落盘在同一把锁内完成（见 update_config/update_runtime），
    /// 工作线程不会用启动时的旧快照覆写主循环刚写入的路由或游标。
    fn persist_peer_session(
        &mut self,
        peer_id: &str,
        session_id: Option<String>,
        working_dir: Option<String>,
    ) {
        let now_ms = state::now_ms() as i64;
        let account_id = self.account_id_str().to_string();
        let config_snapshot = self.update_config(|config| {
            config.set_peer_session(&account_id, peer_id, session_id, working_dir, now_ms);
        });
        let _ = self.update_runtime(|runtime| {
            runtime.active_session_id = config_snapshot.active_session_id.clone();
            runtime.working_dir = Some(self.working_dir_string());
        });
    }

    fn set_prompt_session(&self, session_id: Option<&str>) {
        if let Ok(mut guard) = self.prompt_session.lock() {
            *guard = session_id
                .map(str::trim)
                .filter(|id| !id.is_empty())
                .map(str::to_string);
        }
    }

    fn prompt_session_id(&self) -> Option<String> {
        self.prompt_session
            .lock()
            .ok()
            .and_then(|guard| guard.clone())
            .filter(|id| !id.trim().is_empty())
    }

    /// 非阻塞排空后台任务结果：同步会话 ID 并清除忙碌标记。通道断开（线程退出未回传）同样清除，避免主循环永久忙碌。
    fn drain_prompt_outcome(&mut self) {
        let Some(receiver) = self.prompt_outcome_rx.take() else {
            return;
        };
        match receiver.try_recv() {
            Ok(outcome) => {
                // 工作线程已通过共享真源直接持久化配置/运行态/令牌，主循环无需再用旧快照覆写，
                // 仅同步活动会话游标并清除忙碌标记。
                self.prompt_busy.store(false, Ordering::SeqCst);
                self.set_prompt_session(outcome.as_deref());
            }
            Err(mpsc::TryRecvError::Empty) => {
                self.prompt_outcome_rx = Some(receiver);
            }
            Err(mpsc::TryRecvError::Disconnected) => {
                self.prompt_busy.store(false, Ordering::SeqCst);
                let active = self.config_snapshot().active_session_id;
                self.set_prompt_session(active.as_deref());
            }
        }
    }

    /// 在独立后台线程执行一次提示词任务；主循环继续轮询，从而能抢占处理 `/stop`。
    fn spawn_prompt_worker(
        &mut self,
        user_id: String,
        context_token: String,
        message: WeixinMessage,
    ) {
        self.drain_prompt_outcome();
        self.prompt_busy.store(true, Ordering::SeqCst);
        let initial_session = self.config_snapshot().active_session_id;
        self.set_prompt_session(initial_session.as_deref());
        let prompt_busy = self.prompt_busy.clone();
        let prompt_session = self.prompt_session.clone();
        let shared_config = self.config.clone();
        let shared_runtime = self.runtime.clone();
        let shared_token_store = self.token_store.clone();
        let dir = self.dir.clone();
        let account = self.account.clone();
        let config = self.config_snapshot();
        let working_dir = self.working_dir.clone();
        let ilink = self.ilink.clone();
        let (sender, receiver) = mpsc::channel::<Option<String>>();
        self.prompt_outcome_rx = Some(receiver);
        thread::spawn(move || {
            let mut worker = ServeContext::new(dir, account, config, working_dir, ilink);
            // 接管主循环的共享真源（Arc 克隆）：配置、运行态与令牌表始终是同一份，
            // 工作线程绝不用自己启动时的旧快照覆写主线程刚写入的新值。
            worker.config = shared_config;
            worker.runtime = shared_runtime;
            worker.token_store = shared_token_store;
            worker.prompt_busy = prompt_busy;
            worker.prompt_session = prompt_session;
            if let Some(session_id) = worker.config_snapshot().active_session_id {
                worker.set_prompt_session(Some(&session_id));
            }
            worker.handle_prompt(&user_id, &context_token, &message);
            let outcome = worker.config_snapshot().active_session_id;
            worker.set_prompt_session(None);
            let _ = sender.send(outcome);
        });
    }

    /// 运行期间收到 `/stop`：用独立短连接 `JcodeConn` 取消当前会话，回复不等待后台任务收尾。
    fn handle_stop_when_busy(&mut self, user_id: &str, context_token: &str) {
        let session_id = self.prompt_session_id().or_else(|| {
            self.config_snapshot()
                .active_session_id
                .filter(|id| !id.trim().is_empty())
        });
        let Some(session_id) = session_id else {
            self.send_text(user_id, context_token, "当前没有活动会话。");
            return;
        };
        let mut conn = JcodeConn::new();
        let result = conn
            .client()
            .and_then(|client| {
                client
                    .cancel(&session_id)
                    .map_err(|error| anyhow!("取消会话失败：{error}"))
            });
        match result {
            Ok(()) => self.send_text(user_id, context_token, "已请求停止当前回复。"),
            Err(error) => {
                self.send_text(user_id, context_token, &format!("停止失败：{error:#}"))
            }
        }
    }

    /// 写入桥接状态：`degraded` 对外保持 `running` + `health=degraded`，
    /// 保证已安装 OiiO 只认 `running|starting` 的旧版仍显示已连接；
    /// 恢复运行后 `health=healthy` 并清空错误。
    fn set_status(&mut self, status: &str, last_error: Option<String>) {
        let (effective_status, health) = if status == STATUS_DEGRADED {
            (STATUS_RUNNING, Some(STATUS_DEGRADED.to_string()))
        } else if status == STATUS_RUNNING {
            (STATUS_RUNNING, Some(state::HEALTH_HEALTHY.to_string()))
        } else {
            (status, None)
        };
        let bound_user = self.config_snapshot().allow_from.first().cloned().or_else(|| {
            if self.account.user_id.trim().is_empty() {
                None
            } else {
                Some(self.account.user_id.clone())
            }
        });
        let active_session_id = self.config_snapshot().active_session_id;
        let working_dir = self.working_dir_string();
        // update_runtime 已在同一把锁内完成更新与落盘。
        let _ = self.update_runtime(|runtime| {
            runtime.status = effective_status.to_string();
            runtime.health = health;
            runtime.last_error = last_error;
            runtime.updated_at_ms = state::now_ms();
            runtime.pid = if matches!(effective_status, STATUS_RUNNING | STATUS_STARTING) {
                Some(std::process::id())
            } else {
                None
            };
            runtime.bound_user = bound_user;
            runtime.working_dir = Some(working_dir);
            runtime.active_session_id = active_session_id;
        });
    }

    /// 标记降级重试：`status` 保持 `running`（OiiO 兼容），`health=degraded` 并记录最近错误。
    fn set_health_degraded(&mut self, message: String) {
        let active_session_id = self.config_snapshot().active_session_id;
        let working_dir = self.working_dir_string();
        let _ = self.update_runtime(|runtime| {
            runtime.status = STATUS_RUNNING.to_string();
            runtime.health = Some(STATUS_DEGRADED.to_string());
            runtime.last_error = Some(message);
            runtime.updated_at_ms = state::now_ms();
            runtime.pid = Some(std::process::id());
            runtime.working_dir = Some(working_dir);
            runtime.active_session_id = active_session_id;
        });
    }

    /// 退避等待期间每 200ms 检查一次停机标记，避免降级退避阻塞退出。
    fn sleep_or_stopped(&self, total: Duration) {
        let deadline = Instant::now() + total;
        loop {
            if state::stop_requested(&self.dir) {
                return;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return;
            }
            thread::sleep(remaining.min(Duration::from_millis(200)));
        }
    }

    fn serve_loop(&mut self) -> Result<()> {
        // 首次连接 Jcode 尽力而为；失败不阻止接收微信消息，后续按需重连。
        if let Err(error) = self.conn.client() {
            eprintln!("警告：暂时无法连接 Jcode 服务：{error:#}");
            self.blog("WARN", &format!("暂时无法连接 Jcode 服务：{error:#}"));
        }
        self.set_status(STATUS_RUNNING, None);
        self.blog("INFO", "长轮询已启动");

        let mut cursor = self.config_snapshot().get_updates_buf;
        let mut longpoll_ms: Option<u64> = None;
        let mut consecutive_failures: u32 = 0;

        while !state::stop_requested(&self.dir) {
            self.drain_prompt_outcome();
            match self.ilink.get_updates(&cursor, longpoll_ms) {
                Ok(response) => {
                    if is_session_expired(response.ret, response.errcode)
                        || is_session_timeout(&response)
                    {
                        let msg = "微信登录已过期，请重新扫码".to_string();
                        eprintln!("{msg}。");
                        self.blog("ERROR", &msg);
                        self.set_status(STATUS_EXPIRED, Some(msg));
                        return Ok(());
                    }
                    if let Some(error) = api_error(&response) {
                        let rate_limited =
                            is_rate_limited(response.ret, response.errcode);
                        consecutive_failures = consecutive_failures.saturating_add(1);
                        let msg = format!(
                            "getupdates 返回业务错误（连续失败 {consecutive_failures} 次）：{error}"
                        );
                        eprintln!("{msg}");
                        self.blog("WARN", &msg);
                        if consecutive_failures >= 2 {
                            self.set_health_degraded(msg);
                        }
                        let delay_secs =
                            poll_backoff_secs(consecutive_failures, rate_limited);
                        if delay_secs > 0 {
                            self.sleep_or_stopped(Duration::from_secs(delay_secs));
                        }
                        continue;
                    }
                    // 成功（含正常空返回）：清零失败计数并从降级中恢复（health 回 healthy）。
                    let was_degraded = {
                        let snapshot = self.runtime_snapshot();
                        snapshot.health.as_deref() == Some(STATUS_DEGRADED)
                            || snapshot.status == STATUS_DEGRADED
                    };
                    if consecutive_failures > 0 || was_degraded {
                        self.blog("INFO", "长轮询恢复正常");
                        self.set_status(STATUS_RUNNING, None);
                    }
                    consecutive_failures = 0;
                    if let Some(millis) = response.longpolling_timeout_ms {
                        if millis > 0 {
                            longpoll_ms = Some(millis);
                        }
                    }
                    let next_cursor = response.get_updates_buf.filter(|buf| !buf.is_empty());
                    for message in response.msgs {
                        // 入站消息进入处理前先热感知外部改动，确保用最新绑定会话与模型。
                        self.sync_config_from_disk_if_changed();
                        self.drain_prompt_outcome();
                        self.handle_incoming(message);
                    }
                    if let Some(buf) = next_cursor {
                        if buf != cursor {
                            cursor = buf.clone();
                            // 游标写入共享真源（更新与落盘同锁），主循环与工作线程看到同一份最新游标。
                            let _ = self.update_config(|config| {
                                config.get_updates_buf = buf;
                            });
                        }
                    }
                }
                Err(error) => {
                    let error_text = format!("{error:#}");
                    if is_session_expired_error(&error_text) {
                        let msg = format!("微信登录已过期，请重新扫码：{error_text}");
                        eprintln!("{msg}");
                        self.blog("ERROR", &msg);
                        self.set_status(STATUS_EXPIRED, Some(msg));
                        return Ok(());
                    }
                    let rate_limited = poll_error_is_rate_limited(&error_text);
                    consecutive_failures = consecutive_failures.saturating_add(1);
                    let msg = format!(
                        "getupdates 请求失败（连续失败 {consecutive_failures} 次）：{error_text}"
                    );
                    eprintln!("{msg}");
                    self.blog("WARN", &msg);
                    if consecutive_failures >= 2 {
                        self.set_health_degraded(msg);
                    }
                    let delay_secs = poll_backoff_secs(consecutive_failures, rate_limited);
                    if delay_secs > 0 {
                        self.sleep_or_stopped(Duration::from_secs(delay_secs));
                    }
                }
            }
        }

        self.blog("INFO", "收到停机标记，退出长轮询");
        state::clear_stop_flag(&self.dir)?;
        self.set_status(STATUS_STOPPED, None);
        Ok(())
    }

    fn handle_incoming(&mut self, message: WeixinMessage) {
        let from = message.from_user_id.trim().to_string();
        let allow_from = self.config_snapshot().allow_from;
        if !is_message_allowed(
            &allow_from,
            message.message_type,
            &message.group_id,
            &from,
        ) {
            eprintln!(
                "忽略非白名单或非单聊消息：from={from} type={} group={}",
                message.message_type, message.group_id
            );
            return;
        }
        if let Some(identity) = message_identity(&message) {
            if self.dedupe.seen_or_insert(identity) {
                return;
            }
        }
        // 按 peer 切换到其保存的工作目录（无记录时回退顶层目录）。
        let _peer_dir = self.peer_working_dir(&from);
        let raw_preview = extract_text(&message.item_list);
        self.blog(
            "INFO",
            &format!(
                "收到微信消息 peer={from} text={}",
                flatten_preview(&raw_preview, 60)
            ),
        );
        if !message.context_token.trim().is_empty() {
            let account_id = self.account.account_id.clone();
            // guard 在整个 set（含内部 persist 落盘）期间持有，确保更新与写盘同锁原子完成。
            let mut guard = Self::shared_lock(&self.token_store);
            let token_result = guard.set(&account_id, &from, &message.context_token);
            drop(guard);
            match token_result {
                Ok(true) => self.blog("INFO", &format!("context_token 已持久化 peer={from}")),
                Ok(false) => {}
                Err(error) => {
                    eprintln!("警告：保存 context_token 失败：{error:#}");
                    self.blog("ERROR", &format!("保存 context_token 失败 peer={from}：{error:#}"));
                }
            }
        }
        let context_token = self.resolve_outbound_token(&from, &message.context_token);

        let raw_text = extract_text(&message.item_list);
        let has_media = message
            .item_list
            .iter()
            .any(|item| matches!(item.item_type, ITEM_IMAGE | ITEM_FILE | ITEM_VIDEO));
        let command = if has_media {
            None
        } else {
            parse_command(&raw_text)
        };
        // 后台任务运行期间主循环不阻塞：`/stop` 立即抢占取消，其余消息直接回忙碌提示。
        self.drain_prompt_outcome();
        if self.prompt_busy.load(Ordering::SeqCst) {
            match command {
                Some(Command::Stop) => self.handle_stop_when_busy(&from, &context_token),
                _ => self.send_text(
                    &from,
                    &context_token,
                    "当前任务正在执行中，请稍候或发送 /stop 中断后再试。",
                ),
            }
            return;
        }
        match command {
            Some(command) => self.handle_command(&from, &context_token, command),
            None => self.spawn_prompt_worker(from, context_token, message),
        }
    }

    fn handle_command(&mut self, user_id: &str, context_token: &str, command: Command) {
        self.blog(
            "INFO",
            &format!(
                "执行命令 peer={user_id} cmd={}",
                flatten_preview(&format!("{command:?}"), 80)
            ),
        );
        match command {
            Command::Help => self.send_text(user_id, context_token, HELP_TEXT),
            Command::New(arg) => self.handle_new(user_id, context_token, &arg),
            Command::Sessions(arg) => self.handle_sessions(user_id, context_token, &arg),
            Command::Use(arg) => self.handle_use(user_id, context_token, &arg),
            Command::Models => self.handle_models(user_id, context_token),
            Command::Model(arg) => self.handle_model(user_id, context_token, &arg),
            Command::Work => self.handle_work(user_id, context_token),
            Command::Status => self.handle_status_command(user_id, context_token),
            Command::Stop => {
                let session_id = self
                    .config_snapshot()
                    .resolve_peer_session(self.account_id_str(), user_id)
                    .filter(|id| !id.trim().is_empty());
                let Some(session_id) = session_id else {
                    self.send_text(user_id, context_token, "当前没有活动会话。");
                    return;
                };
                let result = (|| -> Result<()> {
                    let client = self.conn.client()?;
                    client
                        .cancel(&session_id)
                        .map_err(|error| anyhow!("取消会话失败：{error}"))
                })();
                match result {
                    Ok(()) => self.send_text(user_id, context_token, "已请求停止当前回复。"),
                    Err(error) => {
                        self.blog("ERROR", &format!("停止会话失败 peer={user_id}：{error:#}"));
                        self.send_text(user_id, context_token, &format!("停止失败：{error:#}"))
                    }
                }
            }
            Command::Cd(arg) => self.handle_cd(user_id, context_token, &arg),
            Command::Send(arg) => self.handle_send(user_id, context_token, &arg),
        }
    }

    fn handle_new(&mut self, user_id: &str, context_token: &str, arg: &str) {
        let arg = arg.trim().trim_matches('"');
        let (target_dir, title) = if arg.is_empty() {
            (self.working_dir.clone(), None)
        } else {
            let candidate = resolve_work_path(&self.working_dir, arg);
            if candidate.is_dir() {
                (candidate, None)
            } else {
                (self.working_dir.clone(), Some(arg.to_string()))
            }
        };
        match self.create_and_persist_session(user_id, &target_dir, title.as_deref()) {
            Ok((session_id, notes)) => {
                let mut text = format!("已新建会话：{session_id}");
                if let Some(title) = &title {
                    text.push_str(&format!("\n标题：{title}"));
                }
                text.push_str(&format!("\n工作目录：{}", target_dir.display()));
                for note in &notes {
                    text.push_str(&format!("\n提示：{note}"));
                }
                if title.is_some() && notes.iter().any(|note| note.contains("标题")) {
                    // rename 失败已在 notes 中说明，标题行仍展示用户输入的名称。
                }
                self.blog("INFO", &format!("新建会话 peer={user_id} sid={session_id}"));
                self.send_text(user_id, context_token, &text);
            }
            Err(error) => {
                self.blog("ERROR", &format!("新建会话失败 peer={user_id}：{error:#}"));
                self.send_text(
                    user_id,
                    context_token,
                    &format!("新建会话失败：{error:#}"),
                );
            }
        }
    }

    fn handle_cd(&mut self, user_id: &str, context_token: &str, arg: &str) {
        let arg = arg.trim();
        if arg.is_empty() {
            self.send_text(user_id, context_token, "用法：/cd <目录>");
            return;
        }
        let target = resolve_work_path(&self.working_dir, arg);
        if !target.is_dir() {
            self.send_text(
                user_id,
                context_token,
                &format!("目录不存在或不是目录：{arg}"),
            );
            return;
        }
        self.working_dir = target.clone();
        // 同步 peer 的工作目录并清掉该 peer 的旧会话绑定。
        self.persist_peer_session(user_id, None, Some(self.working_dir_string()));
        self.blog("INFO", &format!("切换目录 peer={user_id} dir={}", target.display()));
        match self.create_and_persist_session(user_id, &target, None) {
            Ok((session_id, notes)) => {
                let mut text = format!(
                    "已切换到目录：{}\n新会话：{session_id}",
                    self.working_dir.display()
                );
                for note in &notes {
                    text.push_str(&format!("\n提示：{note}"));
                }
                self.send_text(user_id, context_token, &text);
            }
            Err(error) => {
                self.blog("ERROR", &format!("切换目录后新建会话失败 peer={user_id}：{error:#}"));
                self.send_text(
                    user_id,
                    context_token,
                    &format!(
                        "已切换目录：{}，但新建会话失败：{error:#}",
                        self.working_dir.display()
                    ),
                );
            }
        }
    }

    fn handle_send(&mut self, user_id: &str, context_token: &str, arg: &str) {
        // 出站拦截：空 context_token 时只记日志，不尝试上传也不发送失败通知。
        let Some(outbound_token) = self.outbound_token_or_log(user_id, context_token, "/send") else {
            return;
        };
        let arg = arg.trim().trim_matches('"');
        if arg.is_empty() {
            self.send_text(user_id, context_token, "用法：/send <文件路径>");
            return;
        }
        let path = match resolve_and_validate_outbound_path(&self.working_dir, arg) {
            Ok(path) => path,
            Err(message) => {
                self.send_text(user_id, context_token, &message);
                return;
            }
        };
        let bytes = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) => {
                self.send_text(user_id, context_token, &format!("读取文件失败：{error}"));
                return;
            }
        };
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("file")
            .to_string();
        let result = if media::is_image_file_name(&name) {
            media::upload_image(&self.ilink, user_id, &outbound_token, &bytes)
        } else {
            media::upload_file(&self.ilink, user_id, &outbound_token, &name, &bytes)
        };
        match result {
            Ok(()) => self.send_text(user_id, context_token, &format!("已发送文件：{name}")),
            Err(error) => {
                eprintln!("发送文件失败：{error:#}");
                let err_text = format!("{error:#}");
                self.classify_send_error(user_id, &outbound_token, &err_text);
                self.send_text(
                    user_id,
                    context_token,
                    &format!("发送文件失败：{error:#}"),
                );
            }
        }
    }

    fn fetch_sessions_cached(
        &mut self,
        peer_id: &str,
        limit: u32,
    ) -> Result<Vec<SessionInfo>> {
        let client = self.conn.client()?;
        let sessions = client
            .list_sessions_limited(limit)
            .map_err(|error| anyhow!("获取会话列表失败：{error}"))?;
        self.sessions_cache
            .insert(self.peer_cache_key(peer_id), sessions.clone());
        Ok(sessions)
    }

    fn fetch_models_cached(
        &mut self,
        peer_id: &str,
        session_id: &str,
    ) -> Result<(Vec<String>, Option<String>)> {
        let client = self.conn.client()?;
        let (models, current) = client
            .list_models(session_id)
            .map_err(|error| anyhow!("获取模型列表失败：{error}"))?;
        self.models_cache
            .insert(self.peer_cache_key(peer_id), models.clone());
        Ok((models, current))
    }

    fn current_model_of(&mut self, session_id: &str) -> Option<String> {
        let client = self.conn.client().ok()?;
        client
            .get_runtime_info(session_id)
            .ok()
            .and_then(|info| info.model)
            .filter(|model| !model.trim().is_empty())
    }

    fn handle_sessions(&mut self, user_id: &str, context_token: &str, arg: &str) {
        let limit = parse_sessions_limit(arg);
        match self.fetch_sessions_cached(user_id, limit) {
            Ok(sessions) => {
                let current = self
                    .config_snapshot()
                    .resolve_peer_session(self.account_id_str(), user_id);
                let text = format_sessions_list(&sessions, current.as_deref());
                self.blog("INFO", &format!("列出会话 peer={user_id} 共{}个", sessions.len()));
                self.send_text(user_id, context_token, &text);
            }
            Err(error) => {
                self.blog("ERROR", &format!("获取会话列表失败 peer={user_id}：{error:#}"));
                self.send_text(user_id, context_token, &format!("获取会话列表失败：{error:#}"));
            }
        }
    }

    fn handle_use(&mut self, user_id: &str, context_token: &str, arg: &str) {
        let arg = arg.trim();
        if arg.is_empty() {
            self.send_text(user_id, context_token, "用法：/use <编号|会话ID>，可先发 /sessions 查看编号。");
            return;
        }
        let key = self.peer_cache_key(user_id);
        let cached_nonempty = self
            .sessions_cache
            .get(&key)
            .map(|list| !list.is_empty())
            .unwrap_or(false);
        // 解析目标会话 ID：优先用缓存编号/前缀；未列过时自动拉取 20 条。
        let target_id: String = if cached_nonempty {
            let list = self.sessions_cache.get(&key).cloned().unwrap_or_default();
            match resolve_session_ref(arg, &list) {
                Ok(info) => info.session_id.clone(),
                Err(msg) => {
                    self.send_text(user_id, context_token, &msg);
                    return;
                }
            }
        } else {
            match self.fetch_sessions_cached(user_id, 20) {
                Ok(list) => match resolve_session_ref(arg, &list) {
                    Ok(info) => info.session_id.clone(),
                    Err(msg) => {
                        // 纯编号找不到说明列表里没有；完整 ID 前缀解析失败也直接提示。
                        self.send_text(user_id, context_token, &msg);
                        return;
                    }
                },
                Err(error) => {
                    if arg.parse::<usize>().is_ok() {
                        self.send_text(user_id, context_token, &format!("获取会话列表失败，无法按编号切换：{error:#}"));
                        return;
                    }
                    // 拉取失败时把输入当完整会话 ID 交给 attach 验证（失败仍不持久化）。
                    arg.to_string()
                }
            }
        };
        let client = match self.conn.client() {
            Ok(client) => client,
            Err(error) => {
                self.send_text(user_id, context_token, &format!("连接本地 Jcode 失败：{error:#}"));
                return;
            }
        };
        let info = match client.attach_session(&target_id) {
            Ok(info) => info,
            Err(error) => {
                self.blog("ERROR", &format!("切换会话失败 peer={user_id} sid={target_id}：{error}"));
                self.send_text(
                    user_id,
                    context_token,
                    &format!("切换失败：会话不存在或不可用（{target_id}）：{error}"),
                );
                return;
            }
        };
        let wd_string = info
            .working_dir
            .as_deref()
            .map(str::trim)
            .filter(|dir| !dir.is_empty() && Path::new(dir).is_dir())
            .map(str::to_string)
            .unwrap_or_else(|| self.working_dir_string());
        self.working_dir = PathBuf::from(&wd_string);
        self.persist_peer_session(user_id, Some(info.session_id.clone()), Some(wd_string.clone()));
        self.set_prompt_session(Some(&info.session_id));
        let mut notes: Vec<String> = Vec::new();
        if let Some(note) = self.apply_preferred_model(&client, &info.session_id, user_id) {
            notes.push(note);
        }
        let current_model = client
            .get_runtime_info(&info.session_id)
            .ok()
            .and_then(|runtime| runtime.model)
            .filter(|model| !model.trim().is_empty());
        let preview = match client.get_history(&info.session_id) {
            Ok(messages) => format_history_preview(&messages, 2, 120),
            Err(error) => {
                self.blog("WARN", &format!("获取最近消息失败 sid={}：{error}", info.session_id));
                format!("（最近消息获取失败：{error}）")
            }
        };
        let title = info.title.as_deref().map(str::trim).filter(|t| !t.is_empty()).unwrap_or("（无标题）");
        let mut text = format!(
            "已切换会话\nID：{}\n标题：{title}\n目录：{}\n模型：{}",
            info.session_id,
            wd_string,
            current_model.as_deref().unwrap_or("未知")
        );
        for note in &notes {
            text.push_str(&format!("\n提示：{note}"));
        }
        text.push_str(&format!("\n最近消息：\n{preview}"));
        self.blog("INFO", &format!("切换会话 peer={user_id} sid={}", info.session_id));
        self.send_text(user_id, context_token, &text);
    }

    fn handle_models(&mut self, user_id: &str, context_token: &str) {
        let Some(session_id) = self
            .config_snapshot()
            .resolve_peer_session(self.account_id_str(), user_id)
        else {
            self.send_text(user_id, context_token, "当前还没有会话，请先发送 /new 或直接发一句话创建会话。");
            return;
        };
        match self.fetch_models_cached(user_id, &session_id) {
            Ok((models, current)) => {
                let preferred = self.config_snapshot().resolve_peer_model(self.account_id_str(), user_id);
                let text = format_models_list(&models, current.as_deref(), preferred.as_deref());
                self.blog("INFO", &format!("列出模型 peer={user_id} 共{}个", models.len()));
                self.send_text(user_id, context_token, &text);
            }
            Err(error) => {
                self.blog("ERROR", &format!("获取模型列表失败 peer={user_id}：{error:#}"));
                self.send_text(user_id, context_token, &format!("获取模型列表失败：{error:#}（可先发 /new 新建会话）"));
            }
        }
    }

    fn handle_model(&mut self, user_id: &str, context_token: &str, arg: &str) {
        let session_id = self
            .config_snapshot()
            .resolve_peer_session(self.account_id_str(), user_id);
        let preferred = self.config_snapshot().resolve_peer_model(self.account_id_str(), user_id);
        // 无参查看
        if arg.trim().is_empty() {
            let current = session_id
                .as_deref()
                .and_then(|sid| self.current_model_of(sid));
            let text = format!(
                "当前会话模型：{}\n持久化默认覆盖：{}",
                current.as_deref().unwrap_or("未知"),
                preferred.as_deref().unwrap_or("无")
            );
            self.send_text(user_id, context_token, &text);
            return;
        }
        // 编号解析需要缓存；未列过 /models 时按当前会话拉取一次。
        let trimmed = arg.trim();
        let is_number = trimmed.parse::<usize>().is_ok();
        if is_number {
            let key = self.peer_cache_key(user_id);
            let has_cache = self.models_cache.get(&key).map(|v| !v.is_empty()).unwrap_or(false);
            if !has_cache {
                if let Some(sid) = session_id.as_deref() {
                    if let Err(error) = self.fetch_models_cached(user_id, sid) {
                        self.blog("ERROR", &format!("拉取模型列表失败 peer={user_id}：{error:#}"));
                    }
                }
            }
        }
        let cached = self
            .models_cache
            .get(&self.peer_cache_key(user_id))
            .cloned()
            .unwrap_or_default();
        let action = match resolve_model_arg(trimmed, &cached) {
            Ok(action) => action,
            Err(msg) => {
                self.send_text(user_id, context_token, &msg);
                return;
            }
        };
        let account_id = self.account_id_str().to_string();
        match action {
            ModelAction::View => {
                let current = session_id
                    .as_deref()
                    .and_then(|sid| self.current_model_of(sid));
                let text = format!(
                    "当前会话模型：{}\n持久化默认覆盖：{}",
                    current.as_deref().unwrap_or("未知"),
                    preferred.as_deref().unwrap_or("无")
                );
                self.send_text(user_id, context_token, &text);
            }
            ModelAction::Reset => {
                self.update_config(|config| {
                    config.set_peer_model(&account_id, user_id, None, state::now_ms() as i64);
                });
                self.blog("INFO", &format!("清除默认覆盖模型 peer={user_id}"));
                self.send_text(user_id, context_token, "已清除持久化默认覆盖模型。当前会话模型保持不变，不再自动切换。");
            }
            ModelAction::Set(model) => {
                let Some(sid) = session_id else {
                    self.update_config(|config| {
                        config.set_peer_model(
                            &account_id,
                            user_id,
                            Some(model.clone()),
                            state::now_ms() as i64,
                        );
                    });
                    self.blog("INFO", &format!("保存默认覆盖模型（暂无会话）peer={user_id} model={model}"));
                    self.send_text(
                        user_id,
                        context_token,
                        &format!("已保存默认模型：{model}\n当前没有会话可立即切换，下次新建/恢复会话时将自动应用。"),
                    );
                    return;
                };
                let client = match self.conn.client() {
                    Ok(client) => client,
                    Err(error) => {
                        self.send_text(user_id, context_token, &format!("连接本地 Jcode 失败：{error:#}"));
                        return;
                    }
                };
                match client.set_model(&sid, &model) {
                    Ok(()) => {
                        self.update_config(|config| {
                            config.set_peer_model(
                                &account_id,
                                user_id,
                                Some(model.clone()),
                                state::now_ms() as i64,
                            );
                        });
                        self.blog("INFO", &format!("切换模型 peer={user_id} sid={sid} model={model}"));
                        self.send_text(user_id, context_token, &format!("已切换模型：{model}\n已保存为默认覆盖（/model reset 可清除）。"));
                    }
                    Err(error) => {
                        self.blog("ERROR", &format!("切换模型失败 peer={user_id} model={model}：{error}"));
                        self.send_text(user_id, context_token, &format!("切换模型失败（{model}）：{error}，未保存默认覆盖。可先发 /models 查看编号。"));
                    }
                }
            }
        }
    }

    fn handle_work(&mut self, user_id: &str, context_token: &str) {
        let session_id = self.config_snapshot().resolve_peer_session(self.account_id_str(), user_id);
        let preferred = self.config_snapshot().resolve_peer_model(self.account_id_str(), user_id);
        let mut title: Option<String> = None;
        let mut session_status: Option<String> = None;
        let mut dir_string = self.working_dir_string();
        let mut current_model: Option<String> = None;
        let mut preview = "（暂无会话）".to_string();
        if let Some(sid) = session_id.as_deref() {
            if let Ok(client) = self.conn.client() {
                match client.attach_session(sid) {
                    Ok(info) => {
                        title = info.title.clone();
                        session_status = Some(info.status.clone());
                        if let Some(dir) = info.working_dir.as_deref().map(str::trim).filter(|d| !d.is_empty()) {
                            dir_string = dir.to_string();
                        }
                    }
                    Err(error) => {
                        self.blog("WARN", &format!("查看会话失败 sid={sid}：{error}"));
                    }
                }
                if let Ok(runtime) = client.get_runtime_info(sid) {
                    current_model = runtime.model;
                }
                match client.get_history(sid) {
                    Ok(messages) => preview = format_history_preview(&messages, 4, 120),
                    Err(error) => {
                        self.blog("WARN", &format!("获取对话摘要失败 sid={sid}：{error}"));
                        preview = format!("（最近对话获取失败：{error}）");
                    }
                }
            }
        }
        let runtime_snapshot = self.runtime_snapshot();
        let display_status = if runtime_snapshot.health.as_deref() == Some(STATUS_DEGRADED)
            || runtime_snapshot.status == STATUS_DEGRADED
        {
            STATUS_DEGRADED.to_string()
        } else {
            runtime_snapshot.status.clone()
        };
        let text = build_work_summary(
            session_id.as_deref().unwrap_or("未创建（请先 /new）"),
            title.as_deref(),
            &dir_string,
            current_model.as_deref(),
            preferred.as_deref(),
            &display_status,
            session_status.as_deref(),
            self.prompt_busy.load(Ordering::SeqCst),
            &preview,
        );
        self.send_text(user_id, context_token, &text);
    }

    fn handle_status_command(&mut self, user_id: &str, context_token: &str) {
        let session_id = self.config_snapshot().resolve_peer_session(self.account_id_str(), user_id);
        let preferred = self.config_snapshot().resolve_peer_model(self.account_id_str(), user_id);
        let current_model = session_id
            .as_deref()
            .and_then(|sid| self.current_model_of(sid));
        let has_token = Self::shared_lock(&self.token_store)
            .get(self.account_id_str(), user_id)
            .map(|token| !token.trim().is_empty())
            .unwrap_or(false);
        let runtime_snapshot = self.runtime_snapshot();
        let log_path = state::bridge_log_path(&self.dir).to_string_lossy().to_string();
        let text = build_bridge_status_text(
            &runtime_snapshot.status,
            &self.account.account_id,
            user_id,
            session_id.as_deref(),
            &self.working_dir_string(),
            current_model.as_deref(),
            preferred.as_deref(),
            has_token,
            runtime_snapshot.health.as_deref(),
            runtime_snapshot.last_error.as_deref(),
            std::process::id(),
            &log_path,
        );
        self.send_text(user_id, context_token, &text);
    }

    fn handle_prompt(&mut self, user_id: &str, context_token: &str, message: &WeixinMessage) {
        let mut prompt = extract_text(&message.item_list);
        let has_voice_without_text = message.item_list.iter().any(|item| {
            item.item_type == ITEM_VOICE
                && item
                    .voice_item
                    .as_ref()
                    .and_then(|voice| voice.text.as_deref())
                    .map(|text| text.trim().is_empty())
                    .unwrap_or(true)
        });
        let mut notes: Vec<String> = Vec::new();
        if has_voice_without_text {
            notes.push(VOICE_NO_STT_NOTE.to_string());
        }

        let mut images: Vec<(String, String)> = Vec::new();
        for item in &message.item_list {
            match item.item_type {
                ITEM_IMAGE => {
                    if let Some(image) = &item.image_item {
                        match media::prepare_inbound_image(&self.ilink, image) {
                            Ok(prepared) => images.push(prepared),
                            Err(error) => {
                                eprintln!("处理入站图片失败：{error:#}");
                                notes.push(format!("[微信图片接收失败：{error}]"));
                            }
                        }
                    }
                }
                ITEM_FILE | ITEM_VIDEO => {
                    let (name, media_info) = if item.item_type == ITEM_FILE {
                        match &item.file_item {
                            Some(file) => {
                                let name = if file.file_name.trim().is_empty() {
                                    format!("weixin-file-{}.bin", state::now_ms())
                                } else {
                                    file.file_name.trim().to_string()
                                };
                                (name, file.media.clone())
                            }
                            None => continue,
                        }
                    } else {
                        match &item.video_item {
                            Some(video) => (
                                format!("weixin-video-{}.mp4", state::now_ms()),
                                video.media.clone(),
                            ),
                            None => continue,
                        }
                    };
                    match media::fetch_inbound_blob(&self.ilink, &media_info) {
                        Ok(bytes) => match media::save_inbound_file(
                            &self.working_dir,
                            &name,
                            &bytes,
                        ) {
                            Ok(path) => notes.push(format!(
                                "[微信收到文件 {name}，已保存到 {}]",
                                path.display()
                            )),
                            Err(error) => {
                                eprintln!("保存入站文件失败：{error:#}");
                                notes.push(format!("[微信文件保存失败：{error}]"));
                            }
                        },
                        Err(error) => {
                            eprintln!("下载入站文件失败：{error:#}");
                            notes.push(format!("[微信文件接收失败：{error}]"));
                        }
                    }
                }
                _ => {}
            }
        }

        if !notes.is_empty() {
            if !prompt.trim().is_empty() {
                prompt.push('\n');
            }
            prompt.push_str(&notes.join("\n"));
        }
        if prompt.trim().is_empty() && images.is_empty() {
            return;
        }
        if prompt.trim().is_empty() {
            prompt = IMAGE_ONLY_PROMPT.to_string();
        }

        self.blog("INFO", &format!("执行提示词 peer={user_id} text={}", flatten_preview(&prompt, 60)));
        self.send_typing(user_id, context_token, true);
        // 长任务期间每约 4.5 秒续发 typing，直到任务结束关闭；刷新线程持有克隆的 ilink 与票据，
        // 用 recv_timeout 等待停止信号，结束时可立即唤醒退出而不拖慢回复。
        let (typing_stop_tx, typing_stop_rx) = mpsc::channel::<()>();
        let typing_handle = self.typing_tickets.get(user_id).cloned().map(|ticket| {
            let ilink = self.ilink.clone();
            let user = user_id.to_string();
            thread::spawn(move || loop {
                match typing_stop_rx.recv_timeout(Duration::from_millis(4500)) {
                    Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        let _ = ilink.send_typing(&user, &ticket, true);
                    }
                }
            })
        });
        let result = self.run_prompt(user_id, &prompt, images);
        drop(typing_stop_tx);
        if let Some(handle) = typing_handle {
            let _ = handle.join();
        }
        self.send_typing(user_id, context_token, false);
        let turn = match result {
            Ok(turn) => turn,
            Err(error) => {
                eprintln!("Jcode 执行失败：{error:#}");
                self.blog("ERROR", &format!("Jcode 执行失败 peer={user_id}：{error:#}"));
                self.send_text(
                    user_id,
                    context_token,
                    &format!("Jcode 执行失败：{error:#}"),
                );
                return;
            }
        };

        let raw_reply = if !turn.final_text.trim().is_empty() {
            turn.final_text
        } else {
            turn.text
        };
        let reply = if raw_reply.trim().is_empty() {
            EMPTY_REPLY_NOTE.to_string()
        } else {
            raw_reply
        };
        let (clean_text, file_paths) = extract_send_file_markers(&reply);
        for raw_path in file_paths {
            self.send_local_file(user_id, context_token, &raw_path);
        }
        let clean_text = clean_text.trim();
        if clean_text.is_empty() {
            return;
        }
        let chunks = split_chunks(clean_text, MAX_TEXT_CHUNK_CHARS);
        let total_chunks = chunks.len();
        let mut sent_chunks = 0usize;
        for chunk in &chunks {
            match self.send_text_result(user_id, context_token, chunk) {
                Ok(()) => sent_chunks += 1,
                Err(error) => {
                    eprintln!("发送回复失败：{error:#}");
                    self.blog("ERROR", &format!("微信回复发送失败 peer={user_id} err={error:#}"));
                    break;
                }
            }
        }
        if sent_chunks > 0 {
            self.blog("INFO", &format!("微信回复已发送 peer={user_id} chunks={sent_chunks}/{total_chunks}"));
        }
    }

    fn send_local_file(&mut self, user_id: &str, context_token: &str, raw_path: &str) {
        // 出站拦截：空 context_token 时只记日志，不尝试上传文件。
        let Some(outbound_token) =
            self.outbound_token_or_log(user_id, context_token, "send_local_file")
        else {
            return;
        };
        let path = match resolve_and_validate_outbound_path(&self.working_dir, raw_path) {
            Ok(path) => path,
            Err(message) => {
                eprintln!("拒绝发送文件：{message}");
                self.send_text(
                    user_id,
                    context_token,
                    &format!("文件发送失败：{message}"),
                );
                return;
            }
        };
        let bytes = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) => {
                eprintln!("读取待发送文件失败：{error:#}");
                self.send_text(
                    user_id,
                    context_token,
                    &format!("文件发送失败：{error}"),
                );
                return;
            }
        };
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("file")
            .to_string();
        let result = if media::is_image_file_name(&name) {
            media::upload_image(&self.ilink, user_id, &outbound_token, &bytes)
        } else {
            media::upload_file(&self.ilink, user_id, &outbound_token, &name, &bytes)
        };
        if let Err(error) = result {
            eprintln!("发送文件失败：{error:#}");
            let err_text = format!("{error:#}");
            self.classify_send_error(user_id, &outbound_token, &err_text);
            self.send_text(
                user_id,
                context_token,
                &format!("文件发送失败：{error:#}"),
            );
        }
    }

    fn send_text_result(&mut self, to_user: &str, context_token: &str, text: &str) -> Result<()> {
        let used_token = self.resolve_outbound_token(to_user, context_token);
        if used_token.trim().is_empty() {
            let msg = format!("context_token 缺失，已拦截发送 peer={to_user}（请让用户先给机器人发一条消息）");
            eprintln!("{msg}");
            self.note_last_error(&msg);
            bail!("{msg}");
        }
        let message = build_text_message(to_user, &used_token, text);
        match self.ilink.send_message(&message) {
            Ok(()) => Ok(()),
            Err(error) => {
                let err_text = format!("{error:#}");
                self.classify_send_error(to_user, &used_token, &err_text);
                Err(error)
            }
        }
    }

    fn send_text(&mut self, to_user: &str, context_token: &str, text: &str) {
        if let Err(error) = self.send_text_result(to_user, context_token, text) {
            eprintln!("发送微信消息失败：{error:#}");
        }
    }

    fn send_typing(&mut self, user_id: &str, context_token: &str, typing: bool) {
        // 出站拦截：空 context_token 时不获取 ticket、不发送输入状态。
        let Some(outbound_token) = self.outbound_token_or_log(user_id, context_token, "typing") else {
            return;
        };
        let ticket = match self.typing_tickets.get(user_id).cloned() {
            Some(ticket) => ticket,
            None => {
                let fetched = match self.ilink.get_config(user_id, &outbound_token) {
                    Ok(Some(ticket)) => ticket,
                    Ok(None) => return,
                    Err(error) => {
                        eprintln!("获取 typing_ticket 失败：{error:#}");
                        self.blog("WARN", &format!("获取 typing_ticket 失败 peer={user_id}：{error:#}"));
                        return;
                    }
                };
                self.typing_tickets
                    .insert(user_id.to_string(), fetched.clone());
                fetched
            }
        };
        if let Err(error) = self.ilink.send_typing(user_id, &ticket, typing) {
            eprintln!("发送输入状态失败：{error:#}");
            self.typing_tickets.remove(user_id);
        }
    }

    /// 若 peer 设置了默认覆盖模型且与当前会话模型不一致，调用 `set_model` 应用；失败只记日志并返回提示。
    fn apply_preferred_model(
        &self,
        client: &JcodeClient,
        session_id: &str,
        peer_id: &str,
    ) -> Option<String> {
        let preferred = self.config_snapshot().resolve_peer_model(self.account_id_str(), peer_id);
        let preferred = preferred?;
        let current = client
            .get_runtime_info(session_id)
            .ok()
            .and_then(|info| info.model)
            .filter(|model| !model.trim().is_empty());
        if current.as_deref() == Some(preferred.as_str()) {
            return None;
        }
        match client.set_model(session_id, &preferred) {
            Ok(()) => {
                self.blog("INFO", &format!("应用默认覆盖模型 peer={peer_id} sid={session_id} model={preferred}"));
                None
            }
            Err(error) => {
                let note = format!("应用默认模型 {preferred} 失败：{error}（已记录日志，可用 /model 手动切换）");
                self.blog("ERROR", &format!("应用默认覆盖模型失败 peer={peer_id} sid={session_id} model={preferred}：{error}"));
                Some(note)
            }
        }
    }

    /// 在指定目录新建会话，持久化到该 peer，可选设置标题，并应用默认覆盖模型。
    /// 返回会话 ID 与给用户的兼容提示（标题/模型应用失败时）。
    fn create_and_persist_session(
        &mut self,
        peer_id: &str,
        working_dir: &Path,
        title: Option<&str>,
    ) -> Result<(String, Vec<String>)> {
        let working_dir_string = working_dir.to_string_lossy().to_string();
        let client = self.conn.client()?;
        let session = match client.create_session(Some(working_dir_string.clone())) {
            Ok(session) => session,
            Err(error) if is_disconnect_error(&error) => {
                self.conn.invalidate();
                let client = self.conn.client()?;
                client
                    .create_session(Some(working_dir_string.clone()))
                    .map_err(|retry_error| anyhow!("创建 Jcode 会话失败：{retry_error}"))?
            }
            Err(error) => return Err(anyhow!("创建 Jcode 会话失败：{error}")),
        };
        let session_id = session.session_id.clone();
        self.working_dir = working_dir.to_path_buf();
        self.persist_peer_session(peer_id, Some(session_id.clone()), Some(working_dir_string));
        self.set_prompt_session(Some(&session_id));
        let mut notes: Vec<String> = Vec::new();
        if let Some(title) = title.map(str::trim).filter(|t| !t.is_empty()) {
            match client.rename_session(&session_id, Some(title.to_string())) {
                Ok(()) => self.blog("INFO", &format!("设置会话标题 sid={session_id} title={title}")),
                Err(error) => {
                    let note = format!("标题设置失败（{title}）：{error}，会话已创建，ID 见上");
                    self.blog("ERROR", &format!("设置会话标题失败 sid={session_id}：{error}"));
                    notes.push(note);
                }
            }
        }
        if let Some(note) = self.apply_preferred_model(&client, &session_id, peer_id) {
            notes.push(note);
        }
        self.blog("INFO", &format!("新建会话 peer={peer_id} sid={session_id} dir={}", working_dir.display()));
        Ok((session_id, notes))
    }

    /// 确保该 peer 有一个可用会话：有记录先 attach 验证复用，失败或无记录则新建并持久化。
    fn ensure_peer_session(&mut self, peer_id: &str) -> Result<String> {
        let working_dir = self.peer_working_dir(peer_id);
        if let Some(saved_id) = self
            .config_snapshot()
            .resolve_peer_session(self.account_id_str(), peer_id)
            .filter(|id| !id.trim().is_empty())
        {
            let client = self.conn.client()?;
            match client.attach_session(&saved_id) {
                Ok(info) => {
                    // 与 handle_use 一致：attach 返回的目录必须真实存在，否则回退保留原目录。
                    let wd_string = info
                        .working_dir
                        .as_deref()
                        .map(str::trim)
                        .filter(|dir| !dir.is_empty() && Path::new(dir).is_dir())
                        .map(str::to_string)
                        .unwrap_or_else(|| working_dir.to_string_lossy().to_string());
                    self.working_dir = PathBuf::from(&wd_string);
                    self.persist_peer_session(peer_id, Some(info.session_id.clone()), Some(wd_string));
                    self.set_prompt_session(Some(&info.session_id));
                    if let Some(note) = self.apply_preferred_model(&client, &info.session_id, peer_id) {
                        self.blog("WARN", &note);
                    }
                    self.blog("INFO", &format!("复用会话 peer={peer_id} sid={}", info.session_id));
                    return Ok(info.session_id);
                }
                Err(error) => {
                    self.blog("WARN", &format!("attach 已保存会话失败，将新建会话 peer={peer_id} sid={saved_id}：{error}"));
                }
            }
        }
        let (session_id, notes) = self.create_and_persist_session(peer_id, &working_dir, None)?;
        for note in notes {
            self.blog("WARN", &note);
        }
        Ok(session_id)
    }

    fn run_prompt(
        &mut self,
        peer_id: &str,
        prompt: &str,
        images: Vec<(String, String)>,
    ) -> Result<TurnResult> {
        let mut retried_session = false;
        let mut retried_connection = false;
        loop {
            let session_id = self.ensure_peer_session(peer_id)?;
            self.set_prompt_session(Some(&session_id));
            let client = match self.conn.client() {
                Ok(client) => client,
                Err(error) => {
                    if !retried_connection {
                        retried_connection = true;
                        self.conn.invalidate();
                        continue;
                    }
                    return Err(error);
                }
            };
            self.blog("INFO", &format!("开始执行 jcode run peer={peer_id} sid={session_id}"));
            let started = Instant::now();
            let timeout = prompt_timeout();
            match run_turn_with_timeout(&client, &session_id, prompt, images.clone(), timeout) {
                Ok(turn) => {
                    let reply_chars = if !turn.final_text.trim().is_empty() {
                        turn.final_text.chars().count()
                    } else {
                        turn.text.chars().count()
                    };
                    self.blog("INFO", &format!("jcode run 完成 sid={session_id} elapsed_ms={} reply_chars={reply_chars}", started.elapsed().as_millis()));
                    return Ok(turn);
                }
                Err(TurnRunError::Timeout { timeout }) => {
                    let msg = format!("Jcode 执行超时（{} 秒未完成，已自动停止本轮），请稍后重试。", timeout.as_secs());
                    self.blog("ERROR", &format!("jcode run 超时 peer={peer_id} sid={session_id} timeout_secs={}：{msg}", timeout.as_secs()));
                    return Err(anyhow!(msg));
                }
                Err(TurnRunError::Sdk(error)) if is_invalid_session_error(&error) && !retried_session => {
                    retried_session = true;
                    self.blog("WARN", &format!("会话已失效或已关闭，将清除记录并新建会话重发 peer={peer_id} sid={session_id}：{error}"));
                    self.persist_peer_session(peer_id, None, Some(self.working_dir_string()));
                }
                Err(TurnRunError::Sdk(error)) if is_disconnect_error(&error) && !retried_connection => {
                    retried_connection = true;
                    self.conn.invalidate();
                }
                Err(TurnRunError::Sdk(error)) => return Err(anyhow!("Jcode 执行失败：{error}")),
            }
        }
    }
}

fn is_unknown_session(error: &jcode_sdk::Error) -> bool {
    error.kind == jcode_sdk::ErrorKind::Harness(jcode_sdk::api::ErrorCode::UnknownSession)
}

/// 失效会话判定（文本侧）：覆盖后端 `Closed`/不存在等非结构化错误文案。
fn invalid_session_text_matches(text: &str) -> bool {
    let lowered = text.to_ascii_lowercase();
    [
        "unknown session",
        "session not found",
        "invalid session",
        "session is closed",
        "session closed",
        "会话已关闭",
        "会话不存在",
    ]
    .iter()
    .any(|needle| lowered.contains(needle))
}

fn is_invalid_session_error(error: &jcode_sdk::Error) -> bool {
    is_unknown_session(error) || invalid_session_text_matches(&format!("{error}"))
}

/// 提示词超时解析：合法正整数（秒）生效，其余回退默认 600 秒。
fn prompt_timeout_from_env(value: Option<&str>) -> Duration {
    value
        .and_then(|text| text.trim().parse::<u64>().ok())
        .filter(|secs| *secs > 0)
        .map(Duration::from_secs)
        .unwrap_or_else(|| Duration::from_secs(DEFAULT_PROMPT_TIMEOUT_SECS))
}

fn prompt_timeout() -> Duration {
    prompt_timeout_from_env(std::env::var(PROMPT_TIMEOUT_ENV).ok().as_deref())
}

/// 微信无人值守场景必须自动批准工具权限：`RunOptions` 默认 `auto_approve=false`，
/// 而 sdk 对未批准的 `PermissionRequest` 不做任何应答（落入 `_ => {}`），
/// 一旦触发工具权限就会永久等待、锁死 `prompt_busy`，故桥接侧显式设为 `true`。
fn build_run_options(images: Vec<(String, String)>) -> RunOptions {
    RunOptions {
        images,
        auto_approve: true,
        ..Default::default()
    }
}

enum TurnRunError {
    Sdk(jcode_sdk::Error),
    Timeout { timeout: Duration },
}

/// 带整体超时的单轮执行：内部线程跑阻塞的 `client.run`，主侧 `recv_timeout` 到期后
/// 尽力 `cancel` 该会话并以超时错误返回，使外层工作线程必然收尾、`prompt_busy` 必然释放。
/// 超时后内部线程至多在本轮被取消后自行退出（通道已弃，结果丢弃），不会再写回任何状态。
fn run_turn_with_timeout(
    client: &JcodeClient,
    session_id: &str,
    prompt: &str,
    images: Vec<(String, String)>,
    timeout: Duration,
) -> std::result::Result<TurnResult, TurnRunError> {
    let (tx, rx) = mpsc::channel();
    let worker_client = client.clone();
    let sid = session_id.to_string();
    let prompt = prompt.to_string();
    thread::spawn(move || {
        let _ = tx.send(worker_client.run(&sid, &prompt, build_run_options(images)));
    });
    match rx.recv_timeout(timeout) {
        Ok(result) => result.map_err(TurnRunError::Sdk),
        Err(mpsc::RecvTimeoutError::Timeout) => {
            let _ = client.cancel(session_id);
            Err(TurnRunError::Timeout { timeout })
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => Err(TurnRunError::Sdk(jcode_sdk::Error::new(
            jcode_sdk::ErrorKind::Disconnected,
            "jcode run 工作线程异常退出，未返回结果",
        ))),
    }
}

fn is_disconnect_error(error: &jcode_sdk::Error) -> bool {
    matches!(
        error.kind,
        jcode_sdk::ErrorKind::ConnectFailed
            | jcode_sdk::ErrorKind::Disconnected
            | jcode_sdk::ErrorKind::Transport
    )
}

// ---------------------------------------------------------------------------
// status / logout
// ---------------------------------------------------------------------------

pub fn run_status() -> Result<()> {
    let dir = state::state_dir();
    let account = state::load_account(&dir)?;
    let config = state::load_config(&dir);
    let runtime = state::load_runtime(&dir);
    let pid_alive = runtime
        .as_ref()
        .and_then(|snapshot| snapshot.pid)
        .map(state::pid_alive)
        .unwrap_or(false);
    let degraded = runtime.as_ref().map(|snapshot| {
        snapshot.status == STATUS_DEGRADED
            || snapshot.health.as_deref() == Some(STATUS_DEGRADED)
    }).unwrap_or(false);
    let token_store = ContextTokenStore::load(&dir);
    let peers_json: Vec<Value> = config
        .peers
        .iter()
        .map(|(key, route)| {
            json!({
                "key": key,
                "session_id": route.active_session_id,
                "working_dir": route.working_dir,
                "model": route.preferred_model,
            })
        })
        .collect();

    let account_json = match &account {
        Some(account) => json!({
            "account_id": account.account_id,
            "user_id": account.user_id,
            "base_url": account.base_url,
            "has_token": !account.bot_token.trim().is_empty(),
            "token_valid": is_valid_bot_token(&account.bot_token),
        }),
        None => Value::Null,
    };
    let runtime_json = match &runtime {
        Some(snapshot) => json!({
            "status": snapshot.status,
            "health": snapshot.health,
            "degraded": snapshot.status == STATUS_DEGRADED || snapshot.health.as_deref() == Some(STATUS_DEGRADED),
            "pid": snapshot.pid,
            "pid_alive": pid_alive,
            "bound_user": snapshot.bound_user,
            "working_dir": snapshot.working_dir,
            "active_session_id": snapshot.active_session_id,
            "last_error": snapshot.last_error,
            "updated_at_ms": snapshot.updated_at_ms,
        }),
        None => json!({
            "status": STATUS_STOPPED,
            "pid": Value::Null,
            "pid_alive": false,
        }),
    };
    let summary = json!({
        "state_dir": dir.to_string_lossy(),
        "logged_in": account
            .as_ref()
            .map(|account| !account.bot_token.trim().is_empty())
            .unwrap_or(false),
        "account": account_json,
        "runtime": runtime_json,
        "config": {
            "allow_from": config.allow_from,
            "working_dir": config.working_dir,
            "active_session_id": config.active_session_id,
            "has_updates_cursor": !config.get_updates_buf.trim().is_empty(),
            "peers": peers_json,
            "context_token_count": token_store.len(),
        },
        "degraded": degraded,
        "log_path": state::bridge_log_path(&dir).to_string_lossy(),
    });
    println!("{}", serde_json::to_string_pretty(&summary)?);
    Ok(())
}

pub fn run_logout() -> Result<()> {
    let dir = state::state_dir();
    std::fs::create_dir_all(&dir)
        .with_context(|| format!("无法创建状态目录 {}", dir.display()))?;
    let runtime = state::load_runtime(&dir);
    let live_pid = runtime
        .as_ref()
        .and_then(|snapshot| snapshot.pid)
        .filter(|pid| *pid != std::process::id() && state::pid_alive(*pid));
    if live_pid.is_some() {
        state::request_stop(&dir)?;
        for _ in 0..30 {
            thread::sleep(Duration::from_millis(100));
            if live_pid.map(|pid| !state::pid_alive(pid)).unwrap_or(true) {
                break;
            }
        }
    }
    let account_file = state::account_path(&dir);
    match std::fs::remove_file(&account_file) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(anyhow!(error))
                .with_context(|| format!("删除 {} 失败", account_file.display()));
        }
    }
    let mut stopped = RuntimeState::new(STATUS_STOPPED);
    stopped.working_dir = state::load_config(&dir).working_dir;
    if let Err(error) = state::save_runtime(&dir, &stopped) {
        eprintln!("警告：写入运行状态失败：{error:#}");
    }
    let still_alive = live_pid.map(state::pid_alive).unwrap_or(false);
    if !still_alive {
        state::clear_stop_flag(&dir)?;
    }
    println!("已退出微信桥接登录。");
    Ok(())
}

// ---------------------------------------------------------------------------
// set-dir
// ---------------------------------------------------------------------------

/// 设置并持久化桥接工作目录；目录变化时清除当前会话，下一条消息在新目录新建会话。
pub fn run_set_dir(dir_arg: String) -> Result<()> {
    let trimmed = dir_arg.trim();
    if trimmed.is_empty() {
        bail!("缺少目录参数");
    }
    let path = PathBuf::from(trimmed);
    if !path.is_dir() {
        bail!("目录不存在或不是目录：{trimmed}");
    }
    let normalized = normalize_display_path(trimmed);
    let dir = state::state_dir();
    std::fs::create_dir_all(&dir)
        .with_context(|| format!("无法创建状态目录 {}", dir.display()))?;
    apply_working_dir_change(&dir, &normalized)?;
    println!(
        "{}",
        serde_json::to_string(&json!({ "ok": true, "working_dir": normalized }))?
    );
    Ok(())
}

/// 对外展示的干净路径：优先用规范化绝对路径，并去掉 Windows `\\?\` 前缀。
fn normalize_display_path(trimmed: &str) -> String {
    let raw = trimmed.trim();
    let candidate = std::fs::canonicalize(raw)
        .map(|path| path.to_string_lossy().to_string())
        .unwrap_or_else(|_| raw.to_string());
    strip_verbatim_prefix(&candidate)
}

fn strip_verbatim_prefix(value: &str) -> String {
    if let Some(rest) = value.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else if let Some(rest) = value.strip_prefix(r"\\?\") {
        rest.to_string()
    } else {
        value.to_string()
    }
}

/// 把目录写入 config.json（变化时清会话）与已有 runtime.json，返回是否变更。
fn apply_working_dir_change(dir: &Path, normalized: &str) -> Result<bool> {
    let mut config = state::load_config(dir);
    let changed = config.working_dir.as_deref() != Some(normalized);
    if changed {
        config.working_dir = Some(normalized.to_string());
        config.active_session_id = None;
        state::save_config(dir, &config)?;
    }
    if let Some(mut runtime) = state::load_runtime(dir) {
        let runtime_changed = runtime.working_dir.as_deref() != Some(normalized);
        runtime.working_dir = Some(normalized.to_string());
        if changed || runtime_changed {
            runtime.active_session_id = None;
        }
        state::save_runtime(dir, &runtime)?;
    }
    Ok(changed)
}

// ---------------------------------------------------------------------------
// OiiO 对接子命令：bind-session / set-model / set-auto-start
// ---------------------------------------------------------------------------

/// 目标 peer 兜底（与 OiiO 一致）：`allow_from.first()` -> `account.user_id` -> `runtime.bound_user`。
fn target_peer_id(
    config: &Config,
    account: Option<&Account>,
    runtime_bound_user: Option<&str>,
) -> Option<String> {
    let trimmed = |value: &str| {
        let value = value.trim();
        if value.is_empty() { None } else { Some(value.to_string()) }
    };
    if let Some(peer) = config.allow_from.first().and_then(|value| trimmed(value)) {
        return Some(peer);
    }
    if let Some(peer) = account.and_then(|account| trimmed(&account.user_id)) {
        return Some(peer);
    }
    runtime_bound_user.and_then(trimmed)
}

fn runtime_bound_user(dir: &Path) -> Option<String> {
    state::load_runtime(dir)
        .and_then(|runtime| runtime.bound_user)
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

/// 模型入参归一化：空或 `default`（忽略大小写）表示清除覆盖模型。
fn normalize_model_arg(model: &str) -> Option<String> {
    let trimmed = model.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("default") {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn bind_session_in_dir(
    dir: &Path,
    session_id: &str,
    working_dir: Option<&str>,
    model: Option<&str>,
) -> Result<()> {
    let sid = session_id.trim();
    if sid.is_empty() {
        bail!("bind-session 缺少 --session-id");
    }
    let account = state::load_account(dir)?;
    let mut config = state::load_config(dir);
    let bound_user = runtime_bound_user(dir);
    let peer_id = target_peer_id(&config, account.as_ref(), bound_user.as_deref());
    let account_id = account
        .as_ref()
        .map(|account| account.account_id.trim().to_string())
        .filter(|value| !value.is_empty());
    let working_dir_opt: Option<String> = working_dir
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    config.active_session_id = Some(sid.to_string());
    if let Some(working) = working_dir_opt.clone() {
        config.working_dir = Some(working);
    }
    let now_ms_i64 = state::now_ms() as i64;
    if let (Some(account_id), Some(peer_id)) = (account_id.clone(), peer_id.clone()) {
        config.set_peer_session(
            &account_id,
            &peer_id,
            Some(sid.to_string()),
            working_dir_opt.clone(),
            now_ms_i64,
        );
        if let Some(model_raw) = model {
            config.set_peer_model(
                &account_id,
                &peer_id,
                normalize_model_arg(model_raw),
                now_ms_i64,
            );
        }
    }
    state::save_config(dir, &config)?;
    if let Some(mut runtime) = state::load_runtime(dir) {
        runtime.active_session_id = Some(sid.to_string());
        if let Some(working) = working_dir_opt.clone() {
            runtime.working_dir = Some(working);
        }
        runtime.updated_at_ms = state::now_ms();
        state::save_runtime(dir, &runtime)?;
    }
    Ok(())
}

/// `bind-session --session-id <sid> [--working-dir <dir>] [--model <model>]`
pub fn run_bind_session(
    session_id: String,
    working_dir: Option<String>,
    model: Option<String>,
) -> Result<()> {
    let dir = state::state_dir();
    std::fs::create_dir_all(&dir)
        .with_context(|| format!("无法创建状态目录 {}", dir.display()))?;
    bind_session_in_dir(&dir, &session_id, working_dir.as_deref(), model.as_deref())?;
    println!(
        "{}",
        serde_json::to_string(&json!({ "ok": true, "active_session_id": session_id.trim() }))?
    );
    Ok(())
}

fn set_model_in_dir(dir: &Path, model: &str) -> Result<()> {
    let account = state::load_account(dir)?;
    let mut config = state::load_config(dir);
    let bound_user = runtime_bound_user(dir);
    let peer_id = target_peer_id(&config, account.as_ref(), bound_user.as_deref())
        .ok_or_else(|| anyhow!("缺少目标 peer（allow_from、account.user_id 与 runtime.bound_user 均为空）"))?;
    let account_id = account
        .as_ref()
        .map(|account| account.account_id.trim().to_string())
        .filter(|value| !value.is_empty())
        .ok_or_else(|| anyhow!("缺少 account_id，无法写入 peers"))?;
    config.set_peer_model(
        &account_id,
        &peer_id,
        normalize_model_arg(model),
        state::now_ms() as i64,
    );
    state::save_config(dir, &config)
}

/// `set-model --model <model>`
pub fn run_set_model(model: String) -> Result<()> {
    let dir = state::state_dir();
    std::fs::create_dir_all(&dir)
        .with_context(|| format!("无法创建状态目录 {}", dir.display()))?;
    set_model_in_dir(&dir, &model)?;
    println!(
        "{}",
        serde_json::to_string(&json!({ "ok": true, "model": normalize_model_arg(&model) }))?
    );
    Ok(())
}

fn set_auto_start_in_dir(dir: &Path, enabled: bool) -> Result<()> {
    let mut config = state::load_config(dir);
    config.auto_start = enabled;
    state::save_config(dir, &config)
}

/// `set-auto-start <true|false>`（参数解析在 main，落盘在此）。
pub fn run_set_auto_start(enabled: bool) -> Result<()> {
    let dir = state::state_dir();
    std::fs::create_dir_all(&dir)
        .with_context(|| format!("无法创建状态目录 {}", dir.display()))?;
    set_auto_start_in_dir(&dir, enabled)?;
    println!("{}", serde_json::to_string(&json!({ "ok": true, "auto_start": enabled }))?);
    Ok(())
}

// ---------------------------------------------------------------------------
// pure helpers
// ---------------------------------------------------------------------------

/// 严格白名单：仅单聊（`group_id` 为空）、`message_type == 1` 且在 `allow_from` 内的发送者放行。
pub fn is_message_allowed(
    allow_from: &[String],
    message_type: u32,
    group_id: &str,
    from_user_id: &str,
) -> bool {
    if message_type != MSG_TYPE_USER {
        return false;
    }
    if !group_id.trim().is_empty() {
        return false;
    }
    let from = from_user_id.trim();
    if from.is_empty() {
        return false;
    }
    allow_from.iter().any(|allowed| allowed.trim() == from)
}

/// 有界去重环：最多记住 `cap` 个键，超过后淘汰最旧记录。
pub struct DedupeRing {
    cap: usize,
    order: VecDeque<String>,
    set: HashSet<String>,
}

impl DedupeRing {
    pub fn new(cap: usize) -> Self {
        let cap = cap.max(1);
        Self {
            cap,
            order: VecDeque::with_capacity(cap),
            set: HashSet::with_capacity(cap),
        }
    }

    /// 键已存在时返回 `true`；否则记录并返回 `false`。
    pub fn seen_or_insert(&mut self, key: String) -> bool {
        if self.set.contains(&key) {
            return true;
        }
        if self.order.len() >= self.cap {
            if let Some(oldest) = self.order.pop_front() {
                self.set.remove(&oldest);
            }
        }
        self.order.push_back(key.clone());
        self.set.insert(key);
        false
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    Help,
    New(String),
    Sessions(String),
    Use(String),
    Models,
    Model(String),
    Work,
    Status,
    Stop,
    Cd(String),
    Send(String),
}

/// 解析内置斜杠命令；未知命令返回 `None`，按普通提示词交给 Jcode。
pub fn parse_command(text: &str) -> Option<Command> {
    let trimmed = text.trim();
    if !trimmed.starts_with('/') {
        return None;
    }
    let (name, arg) = match trimmed.find(char::is_whitespace) {
        Some(index) => (&trimmed[..index], trimmed[index..].trim()),
        None => (trimmed, ""),
    };
    match name {
        "/help" => Some(Command::Help),
        "/new" => Some(Command::New(arg.to_string())),
        "/sessions" | "/ls" => Some(Command::Sessions(arg.to_string())),
        "/use" | "/session" | "/attach" => Some(Command::Use(arg.to_string())),
        "/models" => Some(Command::Models),
        "/model" => Some(Command::Model(arg.to_string())),
        "/work" => Some(Command::Work),
        "/status" => Some(Command::Status),
        "/stop" => Some(Command::Stop),
        "/cd" => Some(Command::Cd(arg.to_string())),
        "/send" => Some(Command::Send(arg.to_string())),
        _ => None,
    }
}

/// 相对路径基于工作目录解析，绝对路径原样保留。
pub fn resolve_work_path(working_dir: &Path, raw: &str) -> PathBuf {
    let trimmed = raw.trim().trim_matches('"');
    let path = Path::new(trimmed);
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        working_dir.join(path)
    }
}

/// 出站文件沙箱：解析并规范化路径后，要求其位于工作目录之内，拦截目录穿越、
/// 符号链接逃逸、工作目录外绝对路径与敏感文件，并在读取前用 `metadata` 预检大小。
/// 返回规范化绝对路径；任何拒绝都给出中文友好提示，绝不先整文件读入内存。
pub fn resolve_and_validate_outbound_path(
    working_dir: &Path,
    raw: &str,
) -> std::result::Result<PathBuf, String> {
    let trimmed = raw.trim().trim_matches('"');
    if trimmed.is_empty() {
        return Err("文件路径为空，无法发送。".to_string());
    }
    let canonical_working_dir = std::fs::canonicalize(working_dir)
        .map_err(|error| format!("无法访问工作目录 {}：{error}", working_dir.display()))?;
    let resolved = resolve_work_path(working_dir, trimmed);
    // canonicalize 会解析 `..` 与符号链接；目标不存在时在此直接拒绝，不做猜测拼接。
    let canonical = std::fs::canonicalize(&resolved).map_err(|error| {
        format!("文件不存在或无法访问：{trimmed}（{error}）")
    })?;
    if !canonical.starts_with(&canonical_working_dir) {
        return Err(format!(
            "拒绝发送工作目录之外的文件（疑似路径穿越）：{trimmed}。出站文件必须位于工作目录之内。"
        ));
    }
    let metadata = std::fs::metadata(&canonical)
        .map_err(|error| format!("无法读取文件信息：{trimmed}（{error}）"))?;
    if !metadata.is_file() {
        return Err(format!("目标不是文件，无法发送：{trimmed}"));
    }
    let relative = canonical
        .strip_prefix(&canonical_working_dir)
        .map_err(|_| "拒绝发送工作目录之外的文件（疑似路径穿越）。".to_string())?;
    if is_sensitive_outbound_relative_path(relative) {
        return Err(format!(
            "拒绝发送敏感文件：{trimmed}。该文件疑似凭据或密钥，请改发其他文件。"
        ));
    }
    let size = metadata.len();
    if size > media::MAX_OUTBOUND_FILE_BYTES {
        return Err(format!(
            "文件过大，无法发送：{trimmed}（{} 字节，上限 {} 字节即约 {} MiB）。请压缩或拆分后再试。",
            size,
            media::MAX_OUTBOUND_FILE_BYTES,
            media::MAX_OUTBOUND_FILE_BYTES / (1024 * 1024)
        ));
    }
    Ok(canonical)
}

/// 敏感出站路径判定（不区分大小写检查相对路径的文件名与每一个路径段）。
fn is_sensitive_outbound_relative_path(relative: &Path) -> bool {
    let segments: Vec<String> = relative
        .components()
        .filter_map(|component| component.as_os_str().to_str())
        .map(|segment| segment.to_ascii_lowercase())
        .collect();
    if segments.is_empty() {
        return true;
    }
    // `.git/config` 以及 `.git` 目录下的 hooks 等内部文件一律不外发。
    if segments.iter().any(|segment| segment == ".git") {
        return true;
    }
    segments.iter().any(|segment| {
        segment == ".env"
            || segment.starts_with(".env.")
            || segment == "id_rsa"
            || segment.starts_with("id_rsa.")
            || segment == "id_ed25519"
            || segment.starts_with("id_ed25519.")
            || segment == "credentials.json"
            || segment == ".jcode"
            || segment == ".ssh"
            || segment.contains("secret")
            || segment.ends_with(".pem")
            || segment.ends_with(".key")
            || segment.ends_with(".p12")
            || segment.ends_with(".pfx")
    })
}

/// `get_updates` 拉取失败的指数退避：1s -> 2s -> 4s -> 8s -> 16s -> 封顶 30s，叠加毫秒抖动。
/// 生产轮询统一走 `ilink::poll_backoff_secs`，本函数仅供测试断言序列。
#[cfg(test)]
pub fn get_updates_backoff_delay(step: u32) -> Duration {
    let base_secs: u64 = if step >= 5 {
        30
    } else {
        1u64 << step.min(4)
    };
    let jitter_ms = state::now_ms() % 200;
    Duration::from_secs(base_secs) + Duration::from_millis(jitter_ms)
}

/// 从轮询请求错误文案判断是否频控（`ret=-2`/`errcode=-2`，忽略空白差异）。
pub fn poll_error_is_rate_limited(error_text: &str) -> bool {
    let compact: String = error_text
        .to_ascii_lowercase()
        .chars()
        .filter(|ch| !ch.is_whitespace())
        .collect();
    compact.contains("ret=-2") || compact.contains("errcode=-2")
}

/// 按字符数截断文本，超长时以 `…` 结尾；不超长原样返回，UTF-8 安全。
pub fn truncate_text(text: &str, max_chars: usize) -> String {
    let max_chars = max_chars.max(1);
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let keep = max_chars.saturating_sub(1);
    let mut out: String = text.chars().take(keep).collect();
    out.push('…');
    out
}

/// 把空白（含换行）压平成单个空格并截断，适合手机单行预览与日志。
pub fn flatten_preview(text: &str, max_chars: usize) -> String {
    let flattened: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    truncate_text(&flattened, max_chars)
}

/// 会话 ID 短显示：超过 14 字符展示前 12 字符加省略号（仍可作 `/use` 前缀）。
pub fn short_session_id(session_id: &str) -> String {
    let trimmed = session_id.trim();
    if trimmed.chars().count() <= 14 {
        trimmed.to_string()
    } else {
        truncate_text(trimmed, 13)
    }
}

/// `/sessions [数量]`：空或非法默认 10，合法值夹紧到 `[1, 20]`。
pub fn parse_sessions_limit(arg: &str) -> u32 {
    let trimmed = arg.trim();
    if trimmed.is_empty() {
        return 10;
    }
    match trimmed.parse::<usize>() {
        Ok(value) => (value.max(1)).min(20) as u32,
        Err(_) => 10,
    }
}

/// 按编号（1 起）、完整 ID 或唯一前缀解析 `/use` 目标会话。
pub fn resolve_session_ref<'a>(
    arg: &str,
    sessions: &'a [SessionInfo],
) -> std::result::Result<&'a SessionInfo, String> {
    let trimmed = arg.trim();
    if trimmed.is_empty() {
        return Err("用法：/use <编号|会话ID>，可先发 /sessions 查看编号。".to_string());
    }
    if sessions.is_empty() {
        return Err("暂无会话可切换，请先发送 /new 或直接发一句话创建会话。".to_string());
    }
    if let Ok(number) = trimmed.parse::<usize>() {
        if number == 0 || number > sessions.len() {
            return Err(format!(
                "编号 {number} 超出范围（共 {} 个会话），请先发 /sessions 查看编号。",
                sessions.len()
            ));
        }
        return Ok(&sessions[number - 1]);
    }
    if let Some(exact) = sessions.iter().find(|info| info.session_id == trimmed) {
        return Ok(exact);
    }
    let matches: Vec<&SessionInfo> = sessions
        .iter()
        .filter(|info| info.session_id.starts_with(trimmed))
        .collect();
    match matches.as_slice() {
        [only] => Ok(only),
        [] => Err(format!("未找到会话：{trimmed}，可先发 /sessions 查看编号。")),
        multiple => {
            let ids: Vec<String> = multiple
                .iter()
                .take(5)
                .map(|info| short_session_id(&info.session_id))
                .collect();
            Err(format!(
                "前缀「{trimmed}」对应多个会话：{}，请输入更长的前缀或直接用编号。",
                ids.join("、")
            ))
        }
    }
}

/// `/model` 参数的解析结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModelAction {
    View,
    Reset,
    Set(String),
}

/// 是否为清除默认覆盖模型的别名（`reset`/`clear`/`default`，不区分大小写）。
pub fn is_model_reset_arg(arg: &str) -> bool {
    matches!(
        arg.trim().to_ascii_lowercase().as_str(),
        "reset" | "clear" | "default"
    )
}

/// 解析 `/model` 参数：空查看、别名清除、编号查缓存、其余按模型名。
pub fn resolve_model_arg(arg: &str, cached_models: &[String]) -> Result<ModelAction, String> {
    let trimmed = arg.trim();
    if trimmed.is_empty() {
        return Ok(ModelAction::View);
    }
    if is_model_reset_arg(trimmed) {
        return Ok(ModelAction::Reset);
    }
    if let Ok(number) = trimmed.parse::<usize>() {
        if cached_models.is_empty() {
            return Err("请先发送 /models 查看模型编号，再用编号切换。".to_string());
        }
        if number == 0 || number > cached_models.len() {
            return Err(format!(
                "模型编号 {number} 超出范围（共 {} 个），请先发 /models 查看。",
                cached_models.len()
            ));
        }
        return Ok(ModelAction::Set(cached_models[number - 1].clone()));
    }
    Ok(ModelAction::Set(trimmed.to_string()))
}

/// 格式化 `/sessions` 列表：编号、当前选中 `*`、短 ID、标题与目录。
pub fn format_sessions_list(sessions: &[SessionInfo], current_session_id: Option<&str>) -> String {
    if sessions.is_empty() {
        return "暂无会话。可发送 /new 新建，或直接发一句话开始。".to_string();
    }
    let mut out = format!("最近会话（共{}个）：", sessions.len());
    for (index, info) in sessions.iter().enumerate() {
        let marker = if current_session_id == Some(info.session_id.as_str()) {
            "* "
        } else {
            ""
        };
        let title = info
            .title
            .as_deref()
            .map(str::trim)
            .filter(|title| !title.is_empty())
            .or_else(|| info.save_label.as_deref().map(str::trim).filter(|label| !label.is_empty()))
            .unwrap_or("（无标题）");
        out.push_str(&format!(
            "\n{}. {}{} {}",
            index + 1,
            marker,
            short_session_id(&info.session_id),
            truncate_text(&flatten_preview(title, 40), 40)
        ));
        if let Some(dir) = info.working_dir.as_deref().map(str::trim).filter(|dir| !dir.is_empty()) {
            out.push_str(&format!("\n   目录：{}", truncate_text(dir, 80)));
        }
    }
    out.push_str("\n发送 /use <编号> 切换会话。");
    out
}

/// 格式化 `/models` 列表：编号，并标出当前会话模型与持久化默认覆盖。
pub fn format_models_list(
    models: &[String],
    current_model: Option<&str>,
    preferred_model: Option<&str>,
) -> String {
    if models.is_empty() {
        return "暂无可用模型信息。".to_string();
    }
    let mut out = format!("可用模型（共{}个）：", models.len());
    for (index, model) in models.iter().enumerate() {
        let mut tags: Vec<&str> = Vec::new();
        if current_model == Some(model.as_str()) {
            tags.push("当前");
        }
        if preferred_model == Some(model.as_str()) {
            tags.push("默认覆盖");
        }
        let suffix = if tags.is_empty() {
            String::new()
        } else {
            format!("（{}）", tags.join("·"))
        };
        out.push_str(&format!("\n{}. {model}{suffix}", index + 1));
    }
    out.push_str("\n发送 /model <编号> 切换并保存为默认。");
    out
}

fn history_role_label(role: &str) -> String {
    let lower = role.trim().to_ascii_lowercase();
    if lower.contains("user") {
        "用户".to_string()
    } else if lower.contains("assistant") {
        "Jcode".to_string()
    } else if lower.contains("tool") {
        "工具结果".to_string()
    } else if lower.is_empty() {
        "消息".to_string()
    } else {
        role.trim().to_string()
    }
}

/// 格式化最近对话摘要：取最后 `limit` 条非空消息，单行预览并截断，适合手机阅读。
pub fn format_history_preview(
    messages: &[HistoryMessage],
    limit: usize,
    per_message_chars: usize,
) -> String {
    let limit = limit.max(1);
    let visible: Vec<&HistoryMessage> = messages
        .iter()
        .filter(|message| !message.content.trim().is_empty() || message.tool.is_some())
        .collect();
    if visible.is_empty() {
        return "（暂无对话记录）".to_string();
    }
    let start = visible.len().saturating_sub(limit);
    let lines: Vec<String> = visible[start..]
        .iter()
        .map(|message| {
            let body = if message.content.trim().is_empty() {
                "（工具调用）".to_string()
            } else {
                flatten_preview(&message.content, per_message_chars)
            };
            format!("{}：{}", history_role_label(&message.role), body)
        })
        .collect();
    lines.join("\n")
}

/// 桥接状态的中文标签（内部状态字符串保持 OiiO 兼容，仅展示层翻译）。
pub fn bridge_status_label(status: &str) -> String {
    match status {
        STATUS_RUNNING => "运行中".to_string(),
        STATUS_STARTING => "启动中".to_string(),
        STATUS_DEGRADED => "降级（轮询异常，正在重试）".to_string(),
        STATUS_EXPIRED => "登录已过期".to_string(),
        STATUS_STOPPED => "已停止".to_string(),
        STATUS_ERROR => "错误".to_string(),
        other => format!("未知（{other}）"),
    }
}

/// `/work` 一屏汇总文本（纯函数，方便单测）。
#[allow(clippy::too_many_arguments)]
pub fn build_work_summary(
    session_id: &str,
    title: Option<&str>,
    working_dir: &str,
    current_model: Option<&str>,
    preferred_model: Option<&str>,
    bridge_status: &str,
    session_status: Option<&str>,
    task_running: bool,
    history_preview: &str,
) -> String {
    let mut out = format!(
        "工作概览\n会话：{session_id}"
    );
    if let Some(title) = title.map(str::trim).filter(|title| !title.is_empty()) {
        out.push_str(&format!("\n标题：{}", flatten_preview(title, 60)));
    }
    out.push_str(&format!("\n目录：{working_dir}"));
    out.push_str(&format!("\n模型：{}", current_model.unwrap_or("未知")));
    out.push_str(&format!("\n默认覆盖：{}", preferred_model.unwrap_or("无")));
    out.push_str(&format!(
        "\n桥接：{}（{}）",
        bridge_status_label(bridge_status),
        bridge_status
    ));
    if let Some(status) = session_status.map(str::trim).filter(|status| !status.is_empty()) {
        out.push_str(&format!("\n会话状态：{status}"));
    }
    out.push_str(&format!(
        "\n任务进行中：{}",
        if task_running { "是" } else { "否" }
    ));
    out.push_str(&format!("\n最近对话：\n{history_preview}"));
    out
}

/// `/status` 详细状态文本（纯函数，方便单测）。
#[allow(clippy::too_many_arguments)]
pub fn build_bridge_status_text(
    bridge_status: &str,
    account_id: &str,
    peer_id: &str,
    session_id: Option<&str>,
    working_dir: &str,
    current_model: Option<&str>,
    preferred_model: Option<&str>,
    has_context_token: bool,
    health: Option<&str>,
    last_error: Option<&str>,
    pid: u32,
    log_path: &str,
) -> String {
    let health_label = match health.map(str::trim) {
        Some(h) if h == STATUS_DEGRADED || bridge_status == STATUS_DEGRADED => {
            format!("降级重试中（{STATUS_DEGRADED}）")
        }
        Some(h) if h == state::HEALTH_HEALTHY => format!("正常（{h}）"),
        Some(h) if !h.is_empty() => h.to_string(),
        _ => "未知".to_string(),
    };
    let mut out = format!(
        "桥接状态：{}（{}）\n账号：{}\npeer：{}\n当前会话：{}\n工作目录：{}",
        bridge_status_label(bridge_status),
        bridge_status,
        if account_id.trim().is_empty() { "未知" } else { account_id.trim() },
        peer_id,
        session_id.unwrap_or("未创建"),
        working_dir
    );
    out.push_str(&format!("\n健康状态：{health_label}"));
    out.push_str(&format!("\n当前模型：{}", current_model.unwrap_or("未知")));
    out.push_str(&format!("\n默认覆盖：{}", preferred_model.unwrap_or("无")));
    out.push_str(&format!(
        "\ncontext_token：{}",
        if has_context_token {
            "已持久化"
        } else {
            "未保存（请先给机器人发一条消息）"
        }
    ));
    if let Some(error) = last_error.map(str::trim).filter(|error| !error.is_empty()) {
        out.push_str(&format!("\n最近错误：{}", flatten_preview(error, 160)));
    }
    out.push_str(&format!("\nPID：{pid}\n日志：{log_path}"));
    out
}

/// 按字符数切分文本：优先在换行处断开，超长行在字符边界硬切，保证 UTF-8 安全。
pub fn split_chunks(text: &str, max_chars: usize) -> Vec<String> {
    let max_chars = max_chars.max(1);
    let mut chunks = Vec::new();
    let mut current = String::new();
    let mut current_chars = 0usize;

    for line in text.split_inclusive('\n') {
        let line_chars = line.chars().count();
        if current_chars + line_chars <= max_chars {
            current.push_str(line);
            current_chars += line_chars;
            continue;
        }
        if !current.is_empty() {
            if line_chars <= max_chars {
                chunks.push(std::mem::take(&mut current));
                current.push_str(line);
                current_chars = line_chars;
                continue;
            }
            chunks.push(std::mem::take(&mut current));
        }
        let mut buffer = String::new();
        let mut count = 0usize;
        for ch in line.chars() {
            buffer.push(ch);
            count += 1;
            if count == max_chars {
                chunks.push(std::mem::take(&mut buffer));
                count = 0;
            }
        }
        current = buffer;
        current_chars = count;
    }
    if !current.is_empty() {
        chunks.push(current);
    }
    chunks
}

/// 提取并移除回复中的 `[SEND_FILE:<path>]` 标记，返回清理后的文本与去重后的路径列表。
pub fn extract_send_file_markers(text: &str) -> (String, Vec<String>) {
    let mut cleaned = String::with_capacity(text.len());
    let mut paths: Vec<String> = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find(SEND_FILE_OPEN) {
        cleaned.push_str(&rest[..start]);
        let after_open = &rest[start + SEND_FILE_OPEN.len()..];
        match after_open.find(']') {
            Some(end) => {
                let raw_path = after_open[..end].trim();
                if !raw_path.is_empty() && !paths.iter().any(|existing| existing == raw_path) {
                    paths.push(raw_path.to_string());
                }
                rest = &after_open[end + 1..];
            }
            None => {
                cleaned.push_str(&rest[start..]);
                rest = "";
                break;
            }
        }
    }
    cleaned.push_str(rest);
    (cleaned, paths)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prompt_timeout_parses_valid_value_and_falls_back_to_default() {
        assert_eq!(prompt_timeout_from_env(Some("12")), Duration::from_secs(12));
        assert_eq!(prompt_timeout_from_env(Some(" 45 ")), Duration::from_secs(45));
        assert_eq!(prompt_timeout_from_env(None), Duration::from_secs(DEFAULT_PROMPT_TIMEOUT_SECS));
        assert_eq!(prompt_timeout_from_env(Some("")), Duration::from_secs(DEFAULT_PROMPT_TIMEOUT_SECS));
        assert_eq!(prompt_timeout_from_env(Some("0")), Duration::from_secs(DEFAULT_PROMPT_TIMEOUT_SECS));
        assert_eq!(prompt_timeout_from_env(Some("-5")), Duration::from_secs(DEFAULT_PROMPT_TIMEOUT_SECS));
        assert_eq!(prompt_timeout_from_env(Some("abc")), Duration::from_secs(DEFAULT_PROMPT_TIMEOUT_SECS));
    }

    #[test]
    fn invalid_session_text_matches_closed_and_unknown_only() {
        assert!(invalid_session_text_matches("session is closed"));
        assert!(invalid_session_text_matches("Session Closed by server"));
        assert!(invalid_session_text_matches("unknown session: ses_1"));
        assert!(invalid_session_text_matches("会话已关闭"));
        assert!(!invalid_session_text_matches("permission denied"));
        assert!(!invalid_session_text_matches("connection disconnected"));
    }

    #[test]
    fn build_run_options_auto_approves_for_unattended_bridge() {
        let options = build_run_options(vec![("image/png".to_string(), "AA==".to_string())]);
        assert!(options.auto_approve);
        assert_eq!(options.images.len(), 1);
        let empty_options = build_run_options(Vec::new());
        assert!(empty_options.auto_approve);
        assert!(empty_options.images.is_empty());
    }

    #[test]
    fn allowlist_allows_owner_private_message() {
        let allow = vec!["owner-1".to_string()];
        assert!(is_message_allowed(&allow, MSG_TYPE_USER, "", "owner-1"));
        assert!(is_message_allowed(&allow, MSG_TYPE_USER, "   ", " owner-1 "));
    }

    #[test]
    fn allowlist_rejects_stranger_bot_and_group() {
        let allow = vec!["owner-1".to_string()];
        assert!(!is_message_allowed(&allow, MSG_TYPE_USER, "", "stranger"));
        assert!(!is_message_allowed(&allow, MSG_TYPE_USER, "", ""));
        assert!(!is_message_allowed(&allow, 2, "", "owner-1"));
        assert!(!is_message_allowed(&allow, MSG_TYPE_USER, "group-9", "owner-1"));
        assert!(!is_message_allowed(&[], MSG_TYPE_USER, "", "owner-1"));
    }

    #[test]
    fn dedupe_ring_bounds_memory_and_detects_duplicates() {
        let mut ring = DedupeRing::new(2);
        assert!(!ring.seen_or_insert("a".into()));
        assert!(ring.seen_or_insert("a".into()));
        assert!(!ring.seen_or_insert("b".into()));
        assert!(!ring.seen_or_insert("c".into()));
        // 容量为 2，最早的 "a" 已被淘汰。
        assert!(!ring.seen_or_insert("a".into()));
        assert!(ring.seen_or_insert("c".into()));
        assert_eq!(ring.order.len(), ring.cap);
    }

    #[test]
    fn split_chunks_prefers_newline_boundaries() {
        let chunks = split_chunks("aaaa\nbbbb\ncccc", 6);
        assert_eq!(chunks, vec!["aaaa\n", "bbbb\n", "cccc"]);
    }

    #[test]
    fn split_chunks_respects_limit_and_keeps_text() {
        let text = format!("{}\n{}", "第一行\n".repeat(40), "超长行🚀".repeat(700));
        let chunks = split_chunks(&text, MAX_TEXT_CHUNK_CHARS);
        assert!(chunks.len() > 1);
        for chunk in &chunks {
            assert!(!chunk.is_empty());
            assert!(chunk.chars().count() <= MAX_TEXT_CHUNK_CHARS);
        }
        assert_eq!(chunks.concat(), text);
    }

    #[test]
    fn split_chunks_hard_splits_single_long_line_on_char_boundary() {
        let text = "一二三四五六七八九十".repeat(5);
        let chunks = split_chunks(&text, 7);
        assert_eq!(chunks.concat(), text);
        for chunk in &chunks {
            assert!(chunk.chars().count() <= 7);
            assert!(chunk.chars().count() > 0);
        }
        assert!(split_chunks("", 10).is_empty());
    }

    #[test]
    fn parse_command_recognizes_builtin_commands() {
        assert_eq!(parse_command("/help"), Some(Command::Help));
        assert_eq!(parse_command("/new"), Some(Command::New(String::new())));
        assert_eq!(
            parse_command("/new 我的项目"),
            Some(Command::New("我的项目".into()))
        );
        assert_eq!(
            parse_command("/sessions 5"),
            Some(Command::Sessions("5".into()))
        );
        assert_eq!(parse_command("/ls"), Some(Command::Sessions(String::new())));
        assert_eq!(
            parse_command("/use 2"),
            Some(Command::Use("2".into()))
        );
        assert_eq!(
            parse_command("/session ses_abc"),
            Some(Command::Use("ses_abc".into()))
        );
        assert_eq!(
            parse_command("/attach ses_abc"),
            Some(Command::Use("ses_abc".into()))
        );
        assert_eq!(parse_command("/models"), Some(Command::Models));
        assert_eq!(
            parse_command("/model 2"),
            Some(Command::Model("2".into()))
        );
        assert_eq!(parse_command("/model"), Some(Command::Model(String::new())));
        assert_eq!(parse_command("/work"), Some(Command::Work));
        assert_eq!(parse_command("  /stop  "), Some(Command::Stop));
        assert_eq!(parse_command("/status"), Some(Command::Status));
        assert_eq!(
            parse_command("/cd C:\\work dir\\proj"),
            Some(Command::Cd("C:\\work dir\\proj".into()))
        );
        assert_eq!(
            parse_command("/send photos/a.png"),
            Some(Command::Send("photos/a.png".into()))
        );
        assert_eq!(parse_command("/cd"), Some(Command::Cd(String::new())));
        assert_eq!(parse_command("/send"), Some(Command::Send(String::new())));
    }

    #[test]
    fn parse_command_ignores_plain_text_and_unknown_commands() {
        assert_eq!(parse_command("你好"), None);
        assert_eq!(parse_command("今天 /new 一下"), None);
        assert_eq!(parse_command("/unknown"), None);
        assert_eq!(parse_command(""), None);
    }

    #[test]
    fn extract_send_file_markers_removes_markers_and_dedupes() {
        let reply = "文件已生成\n[SEND_FILE:out/a.png]\n[SEND_FILE: out/b.pdf ]\n[SEND_FILE:out/a.png]\n完成";
        let (cleaned, paths) = extract_send_file_markers(reply);
        assert_eq!(paths, vec!["out/a.png".to_string(), "out/b.pdf".to_string()]);
        assert_eq!(cleaned, "文件已生成\n\n\n\n完成");
        let (cleaned, paths) = extract_send_file_markers("没有标记");
        assert_eq!(cleaned, "没有标记");
        assert!(paths.is_empty());
    }

    #[test]
    fn resolve_work_path_joins_relative_paths() {
        let base = Path::new("D:/work");
        assert_eq!(resolve_work_path(base, "a/b.txt"), Path::new("D:/work").join("a/b.txt"));
        assert_eq!(resolve_work_path(base, "\"a.png\""), Path::new("D:/work").join("a.png"));
        let absolute = std::env::temp_dir().join("x.txt");
        assert_eq!(
            resolve_work_path(base, &absolute.to_string_lossy()),
            absolute
        );
    }

    #[test]
    fn resolve_working_dir_preserves_saved_valid_dir_over_cli() {
        let saved_temp = tempfile::tempdir().unwrap();
        let cli_temp = tempfile::tempdir().unwrap();
        let saved = saved_temp.path().to_string_lossy().to_string();
        let cli = cli_temp.path().to_string_lossy().to_string();
        let mut config = Config {
            working_dir: Some(saved.clone()),
            ..Config::default()
        };
        let resolved = resolve_working_dir(Some(cli), &mut config).unwrap();
        assert_eq!(resolved, saved_temp.path());
        assert_eq!(config.working_dir.as_deref(), Some(saved.as_str()));
    }

    #[test]
    fn resolve_working_dir_falls_back_to_cli_when_saved_missing_or_empty() {
        let cli_temp = tempfile::tempdir().unwrap();
        let cli = cli_temp.path().to_string_lossy().to_string();
        for saved in [
            None,
            Some(String::new()),
            Some("   ".to_string()),
            Some(
                cli_temp
                    .path()
                    .join("does-not-exist")
                    .to_string_lossy()
                    .to_string(),
            ),
        ] {
            let mut config = Config {
                working_dir: saved,
                ..Config::default()
            };
            let resolved = resolve_working_dir(Some(cli.clone()), &mut config).unwrap();
            assert_eq!(resolved, cli_temp.path());
            assert_eq!(config.working_dir.as_deref(), Some(cli.as_str()));
        }
    }

    #[test]
    fn apply_working_dir_change_clears_session_when_dir_changes() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let mut config = Config {
            working_dir: Some("D:/old".to_string()),
            active_session_id: Some("ses_1".to_string()),
            ..Config::default()
        };
        state::save_config(dir, &config).unwrap();
        let mut runtime = RuntimeState::new(STATUS_RUNNING);
        runtime.working_dir = Some("D:/old".to_string());
        runtime.active_session_id = Some("ses_1".to_string());
        state::save_runtime(dir, &runtime).unwrap();

        assert!(apply_working_dir_change(dir, "D:/new").unwrap());

        config = state::load_config(dir);
        assert_eq!(config.working_dir.as_deref(), Some("D:/new"));
        assert_eq!(config.active_session_id, None);
        let runtime = state::load_runtime(dir).unwrap();
        assert_eq!(runtime.working_dir.as_deref(), Some("D:/new"));
        assert_eq!(runtime.active_session_id, None);
    }

    #[test]
    fn apply_working_dir_change_preserves_session_when_dir_unchanged() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let config = Config {
            working_dir: Some("D:/work".to_string()),
            active_session_id: Some("ses_1".to_string()),
            ..Config::default()
        };
        state::save_config(dir, &config).unwrap();
        let mut runtime = RuntimeState::new(STATUS_RUNNING);
        runtime.working_dir = Some("D:/work".to_string());
        runtime.active_session_id = Some("ses_1".to_string());
        state::save_runtime(dir, &runtime).unwrap();

        assert!(!apply_working_dir_change(dir, "D:/work").unwrap());

        assert_eq!(
            state::load_config(dir).active_session_id.as_deref(),
            Some("ses_1")
        );
        assert_eq!(
            state::load_runtime(dir).unwrap().active_session_id.as_deref(),
            Some("ses_1")
        );
    }

    #[test]
    fn strip_verbatim_prefix_removes_windows_prefix() {
        assert_eq!(strip_verbatim_prefix(r"\\?\C:\work"), r"C:\work");
        assert_eq!(
            strip_verbatim_prefix(r"\\?\UNC\server\share"),
            r"\\server\share"
        );
        assert_eq!(strip_verbatim_prefix(r"C:\work"), r"C:\work");
    }

    #[test]
    fn outbound_path_allows_file_inside_working_dir() {
        let root = tempfile::tempdir().unwrap();
        let work = root.path().join("work");
        std::fs::create_dir_all(work.join("out")).unwrap();
        let file = work.join("out").join("hello.txt");
        std::fs::write(&file, b"hello").unwrap();
        let resolved = resolve_and_validate_outbound_path(&work, "out/hello.txt").unwrap();
        assert_eq!(resolved, std::fs::canonicalize(&file).unwrap());
    }

    #[test]
    fn outbound_path_blocks_directory_traversal() {
        let root = tempfile::tempdir().unwrap();
        let work = root.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        std::fs::write(root.path().join("outside.txt"), b"secret").unwrap();
        let error = resolve_and_validate_outbound_path(&work, "../outside.txt").unwrap_err();
        assert!(error.contains("工作目录之外"), "{error}");
    }

    #[test]
    fn outbound_path_blocks_absolute_path_outside_working_dir() {
        let root = tempfile::tempdir().unwrap();
        let work = root.path().join("work");
        let other = root.path().join("other");
        std::fs::create_dir_all(&work).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        let outside = other.join("data.txt");
        std::fs::write(&outside, b"x").unwrap();
        let raw = outside.to_string_lossy().to_string();
        let error = resolve_and_validate_outbound_path(&work, &raw).unwrap_err();
        assert!(error.contains("工作目录之外"), "{error}");
    }

    #[test]
    fn outbound_path_blocks_sensitive_files() {
        let root = tempfile::tempdir().unwrap();
        let work = root.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        for name in [
            ".env",
            ".env.local",
            "id_rsa",
            "id_ed25519",
            "foo.key",
            "cert.pem",
            "key.p12",
            "key.pfx",
            "credentials.json",
            "my-secret.txt",
        ] {
            std::fs::write(work.join(name), b"x").unwrap();
            let error = resolve_and_validate_outbound_path(&work, name).unwrap_err();
            assert!(error.contains("敏感"), "{name} 应被拦截：{error}");
        }
        std::fs::create_dir_all(work.join(".jcode")).unwrap();
        std::fs::write(work.join(".jcode").join("config.json"), b"x").unwrap();
        assert!(resolve_and_validate_outbound_path(&work, ".jcode/config.json").is_err());
        std::fs::create_dir_all(work.join(".git")).unwrap();
        std::fs::write(work.join(".git").join("config"), b"x").unwrap();
        assert!(resolve_and_validate_outbound_path(&work, ".git/config").is_err());
    }

    #[test]
    fn outbound_path_rejects_oversized_file_by_metadata_precheck() {
        let root = tempfile::tempdir().unwrap();
        let work = root.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        let big = work.join("big.bin");
        std::fs::File::create(&big)
            .unwrap()
            .set_len(media::MAX_OUTBOUND_FILE_BYTES + 1)
            .unwrap();
        let error = resolve_and_validate_outbound_path(&work, "big.bin").unwrap_err();
        assert!(error.contains("过大"), "{error}");
    }

    #[test]
    fn outbound_path_missing_file_is_rejected() {
        let root = tempfile::tempdir().unwrap();
        let error = resolve_and_validate_outbound_path(root.path(), "nope.txt").unwrap_err();
        assert!(error.contains("文件不存在"), "{error}");
    }

    #[test]
    fn get_updates_backoff_grows_and_caps_at_thirty_seconds() {
        let expected = [1u64, 2, 4, 8, 16, 30, 30];
        for (step, base_secs) in expected.iter().enumerate() {
            let delay = get_updates_backoff_delay(step as u32);
            assert!(delay.as_secs() >= *base_secs, "step={step} delay={delay:?}");
            assert!(delay.as_secs() <= *base_secs + 1, "step={step} delay={delay:?}");
        }
    }

    #[test]
    fn transient_connect_error_covers_pipe_busy_and_disconnect() {
        let busy = jcode_sdk::Error::new(
            jcode_sdk::ErrorKind::ConnectFailed,
            "pipe busy (os error 231)",
        );
        assert!(is_transient_connect_error(&busy));
        let refused = jcode_sdk::Error::new(
            jcode_sdk::ErrorKind::Transport,
            "ConnectionRefused",
        );
        assert!(is_transient_connect_error(&refused));
        let protocol = jcode_sdk::Error::new(jcode_sdk::ErrorKind::Protocol, "malformed frame");
        assert!(!is_transient_connect_error(&protocol));
    }

    fn test_session(id: &str, title: Option<&str>) -> SessionInfo {
        let mut value = serde_json::json!({ "session_id": id, "status": "idle" });
        if let Some(title) = title {
            value["title"] = serde_json::Value::String(title.to_string());
        }
        serde_json::from_value(value).unwrap()
    }

    fn test_history(role: &str, content: &str) -> HistoryMessage {
        serde_json::from_value(serde_json::json!({ "role": role, "content": content })).unwrap()
    }

    #[test]
    fn parse_sessions_limit_defaults_and_clamps() {
        assert_eq!(parse_sessions_limit(""), 10);
        assert_eq!(parse_sessions_limit("abc"), 10);
        assert_eq!(parse_sessions_limit("0"), 1);
        assert_eq!(parse_sessions_limit("5"), 5);
        assert_eq!(parse_sessions_limit("99"), 20);
        assert_eq!(parse_sessions_limit(" 3 "), 3);
    }

    #[test]
    fn resolve_session_ref_by_number_exact_and_prefix() {
        let sessions = vec![
            test_session("ses_alpha_111", Some("甲")),
            test_session("ses_beta_222", Some("乙")),
            test_session("ses_alpha_333", None),
        ];
        assert_eq!(resolve_session_ref("1", &sessions).unwrap().session_id, "ses_alpha_111");
        assert_eq!(resolve_session_ref("3", &sessions).unwrap().session_id, "ses_alpha_333");
        assert_eq!(
            resolve_session_ref("ses_beta_222", &sessions).unwrap().session_id,
            "ses_beta_222"
        );
        assert_eq!(
            resolve_session_ref("ses_beta", &sessions).unwrap().session_id,
            "ses_beta_222"
        );
        // 前缀命中多个时应报错并提示用编号。
        let error = resolve_session_ref("ses_alpha", &sessions).unwrap_err();
        assert!(error.contains("多个会话"), "{error}");
        assert!(resolve_session_ref("0", &sessions).is_err());
        assert!(resolve_session_ref("9", &sessions).is_err());
        assert!(resolve_session_ref("不存在", &sessions).is_err());
        assert!(resolve_session_ref("", &sessions).is_err());
        assert!(resolve_session_ref("1", &[]).is_err());
    }

    #[test]
    fn resolve_session_ref_prefers_exact_over_prefix_ambiguity() {
        let sessions = vec![
            test_session("ses_ab", None),
            test_session("ses_abc", None),
        ];
        assert_eq!(resolve_session_ref("ses_ab", &sessions).unwrap().session_id, "ses_ab");
    }

    #[test]
    fn resolve_model_arg_view_reset_number_and_name() {
        let models = vec!["m-one".to_string(), "m-two".to_string()];
        assert_eq!(resolve_model_arg("", &models).unwrap(), ModelAction::View);
        assert_eq!(resolve_model_arg("reset", &models).unwrap(), ModelAction::Reset);
        assert_eq!(resolve_model_arg("CLEAR", &models).unwrap(), ModelAction::Reset);
        assert_eq!(resolve_model_arg(" Default ", &models).unwrap(), ModelAction::Reset);
        assert_eq!(
            resolve_model_arg("2", &models).unwrap(),
            ModelAction::Set("m-two".to_string())
        );
        assert_eq!(
            resolve_model_arg("some/other-model", &models).unwrap(),
            ModelAction::Set("some/other-model".to_string())
        );
        assert!(resolve_model_arg("0", &models).is_err());
        assert!(resolve_model_arg("3", &models).is_err());
        // 缓存为空时编号不可用，但重置与按名切换仍可用。
        assert!(resolve_model_arg("1", &[]).is_err());
        assert_eq!(resolve_model_arg("reset", &[]).unwrap(), ModelAction::Reset);
        assert!(is_model_reset_arg("reset"));
        assert!(!is_model_reset_arg("1"));
    }

    #[test]
    fn format_history_preview_truncates_and_keeps_last() {
        let messages = vec![
            test_history("user", "第一条很早的消息"),
            test_history("assistant", "回复\n换行内容"),
            test_history("user", &"长".repeat(500)),
            test_history("tool", "工具输出"),
            test_history("assistant", "   "),
        ];
        let preview = format_history_preview(&messages, 3, 20);
        assert!(!preview.contains("第一条"), "{preview}");
        assert!(preview.contains("Jcode：回复 换行内容"), "{preview}");
        assert!(preview.contains('…'), "{preview}");
        assert!(preview.contains("工具结果：工具输出"), "{preview}");
        assert_eq!(format_history_preview(&[], 3, 20), "（暂无对话记录）");
    }

    #[test]
    fn context_token_store_recovers_and_discards_stale() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = ContextTokenStore::load(dir.path());
        assert!(store.is_empty());
        assert_eq!(store.get("acct", "peer-phone"), None);
        // 状态变更回调应把退出的 peer token 清掉并落盘。
        store.set("acct", "peer-phone", "tok-old").unwrap();
        store.set("acct", "peer-pc", "tok-pc").unwrap();
        assert_eq!(store.len(), 2);
        let reloaded = ContextTokenStore::load(dir.path());
        assert_eq!(reloaded.get("acct", "peer-phone"), Some("tok-old".to_string()));
        // 令牌已轮换时旧令牌不被误删；匹配时才丢弃。
        let mut store = reloaded;
        assert!(!store.discard_if_matches("acct", "peer-phone", "tok-other").unwrap());
        assert!(store.discard_if_matches("acct", "peer-phone", "tok-old").unwrap());
        assert_eq!(store.get("acct", "peer-phone"), None);
        assert_eq!(store.get("acct", "peer-pc"), Some("tok-pc".to_string()));
        let reloaded = ContextTokenStore::load(dir.path());
        assert_eq!(reloaded.get("acct", "peer-phone"), None);
        assert_eq!(reloaded.len(), 1);
    }

    #[test]
    fn sessions_and_models_lists_mark_current() {
        let sessions = vec![
            test_session("ses_alpha_111", Some("甲会话")),
            test_session("ses_beta_222", None),
        ];
        let text = format_sessions_list(&sessions, Some("ses_beta_222"));
        assert!(text.contains("1. ses_alpha_111 甲会话"), "{text}");
        assert!(text.contains("2. * ses_beta_222 （无标题）"), "{text}");
        assert!(format_sessions_list(&[], None).contains("暂无会话"));

        let models = vec!["m-one".to_string(), "m-two".to_string()];
        let text = format_models_list(&models, Some("m-two"), Some("m-two"));
        assert!(text.contains("2. m-two（当前·默认覆盖）"), "{text}");
        assert!(format_models_list(&[], None, None).contains("暂无可用模型"));
    }

    #[test]
    fn bridge_status_texts_cover_degraded_and_missing_token() {
        assert_eq!(bridge_status_label(STATUS_RUNNING), "运行中");
        assert!(bridge_status_label(STATUS_DEGRADED).contains("降级"));
        assert_eq!(bridge_status_label(STATUS_EXPIRED), "登录已过期");
        // OiiO 兼容：status 保持 running，降级只体现在 health 子状态。
        let text = build_bridge_status_text(
            STATUS_RUNNING,
            "acct",
            "peer-1",
            None,
            "D:/work",
            None,
            None,
            false,
            Some(STATUS_DEGRADED),
            Some("轮询失败 ret=-2"),
            4242,
            "D:/logs/bridge.log",
        );
        assert!(text.contains("运行中"), "{text}");
        assert!(text.contains("（running）"), "{text}");
        assert!(text.contains("健康状态：降级重试中"), "{text}");
        assert!(text.contains("未创建"), "{text}");
        assert!(text.contains("未保存"), "{text}");
        assert!(text.contains("最近错误"), "{text}");
        let work = build_work_summary(
            "ses_1",
            Some("标题"),
            "D:/work",
            Some("m-one"),
            None,
            STATUS_RUNNING,
            Some("idle"),
            false,
            "用户：你好",
        );
        assert!(work.contains("工作概览"), "{work}");
        assert!(work.contains("任务进行中：否"), "{work}");
        assert!(work.contains("最近对话"), "{work}");
    }

    #[test]
    fn poll_rate_limit_and_preview_helpers() {
        assert!(poll_error_is_rate_limited("getUpdates failed: ret=-2"));
        assert!(poll_error_is_rate_limited("errcode = -2"));
        assert!(!poll_error_is_rate_limited("连接超时"));
        assert_eq!(truncate_text("你好世界", 10), "你好世界");
        assert_eq!(truncate_text("你好世界呀", 3), "你好…");
        assert_eq!(flatten_preview("a\n\n b\tc", 10), "a b c");
        assert_eq!(short_session_id("ses_short"), "ses_short");
        assert!(short_session_id("ses_1234567890abcdef").ends_with('…'));
    }

    fn test_account() -> Account {
        Account {
            bot_token: "test-token-123456".into(),
            account_id: "acct-1".into(),
            base_url: crate::ilink::FIXED_BASE_URL.to_string(),
            user_id: "owner-1".into(),
        }
    }

    #[test]
    fn serve_context_hot_syncs_external_config_and_update_config_preserves_it() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().to_path_buf();
        let account = test_account();
        state::save_account(&dir, &account).unwrap();
        let mut initial = Config::default();
        initial.allow_from = vec!["owner-1".into()];
        initial.active_session_id = Some("ses_old".into());
        initial.get_updates_buf = "cursor-memory".into();
        state::save_config(&dir, &initial).unwrap();
        let ilink = crate::ilink::IlinkClient::new(&account.base_url, &account.bot_token).unwrap();
        let ctx = ServeContext::new(dir.clone(), account.clone(), initial.clone(), dir.clone(), ilink);
        assert!(!ctx.sync_config_from_disk_if_changed());
        // 外部（OiiO）改写磁盘配置：新会话、新模型、关闭自启、试图回退游标。
        let mut external = state::load_config(&dir);
        external.set_peer_session("acct-1", "owner-1", Some("ses_external_longer".into()), Some("D:/external-work".into()), 100);
        external.set_peer_model("acct-1", "owner-1", Some("model-ext".into()), 101);
        external.auto_start = false;
        external.get_updates_buf = "cursor-disk-old".into();
        state::save_config(&dir, &external).unwrap();
        assert!(ctx.sync_config_from_disk_if_changed());
        let snapshot = ctx.config_snapshot();
        assert_eq!(snapshot.active_session_id.as_deref(), Some("ses_external_longer"));
        assert_eq!(snapshot.resolve_peer_session("acct-1", "owner-1").as_deref(), Some("ses_external_longer"));
        assert_eq!(snapshot.resolve_peer_model("acct-1", "owner-1").as_deref(), Some("model-ext"));
        assert!(!snapshot.auto_start);
        assert_eq!(snapshot.get_updates_buf, "cursor-memory");
        // 第二次外部改写后直接 update_config：不得用旧内存覆写外部字段。
        let mut external2 = state::load_config(&dir);
        external2.active_session_id = Some("ses_second_external".into());
        external2.set_peer_model("acct-1", "owner-1", None, 102);
        external2.auto_start = true;
        state::save_config(&dir, &external2).unwrap();
        let after = ctx.update_config(|config| config.get_updates_buf = "cursor-next".into());
        assert_eq!(after.active_session_id.as_deref(), Some("ses_second_external"));
        assert!(after.auto_start);
        assert_eq!(after.resolve_peer_model("acct-1", "owner-1"), None);
        assert_eq!(after.get_updates_buf, "cursor-next");
        let disk_after = state::load_config(&dir);
        assert_eq!(disk_after.active_session_id.as_deref(), Some("ses_second_external"));
        assert_eq!(disk_after.get_updates_buf, "cursor-next");
    }

    #[test]
    fn bind_set_model_set_auto_start_in_dir_persist() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().to_path_buf();
        let account = test_account();
        state::save_account(&dir, &account).unwrap();
        let mut config = Config::default();
        config.allow_from = vec!["owner-1".into()];
        config.working_dir = Some("D:/old-work".into());
        state::save_config(&dir, &config).unwrap();
        let mut runtime = RuntimeState::new(STATUS_RUNNING);
        runtime.active_session_id = Some("ses_before".into());
        runtime.working_dir = Some("D:/old-work".into());
        state::save_runtime(&dir, &runtime).unwrap();
        bind_session_in_dir(&dir, "ses_bind", Some("D:/bind-work"), Some("model-a")).unwrap();
        let saved = state::load_config(&dir);
        assert_eq!(saved.active_session_id.as_deref(), Some("ses_bind"));
        assert_eq!(saved.working_dir.as_deref(), Some("D:/bind-work"));
        assert_eq!(saved.resolve_peer_session("acct-1", "owner-1").as_deref(), Some("ses_bind"));
        assert_eq!(saved.resolve_peer_model("acct-1", "owner-1").as_deref(), Some("model-a"));
        let saved_runtime = state::load_runtime(&dir).unwrap();
        assert_eq!(saved_runtime.active_session_id.as_deref(), Some("ses_bind"));
        assert_eq!(saved_runtime.working_dir.as_deref(), Some("D:/bind-work"));
        // 未传 --model 时不动 preferred_model；传 default 清除。
        bind_session_in_dir(&dir, "ses_bind2", None, None).unwrap();
        assert_eq!(state::load_config(&dir).resolve_peer_model("acct-1", "owner-1").as_deref(), Some("model-a"));
        bind_session_in_dir(&dir, "ses_bind3", None, Some("default")).unwrap();
        assert_eq!(state::load_config(&dir).resolve_peer_model("acct-1", "owner-1"), None);
        // set-model: 设置与清除。
        set_model_in_dir(&dir, " model-b ").unwrap();
        assert_eq!(state::load_config(&dir).resolve_peer_model("acct-1", "owner-1").as_deref(), Some("model-b"));
        set_model_in_dir(&dir, "" ).unwrap();
        assert_eq!(state::load_config(&dir).resolve_peer_model("acct-1", "owner-1"), None);
        // set-auto-start 落盘。
        set_auto_start_in_dir(&dir, false).unwrap();
        assert!(!state::load_config(&dir).auto_start);
        set_auto_start_in_dir(&dir, true).unwrap();
        assert!(state::load_config(&dir).auto_start);
        assert_eq!(normalize_model_arg("DEFAULT"), None);
        assert_eq!(normalize_model_arg("  "), None);
    }

    #[test]
    fn bind_session_falls_back_to_account_user_id() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().to_path_buf();
        state::save_account(&dir, &test_account()).unwrap();
        state::save_config(&dir, &Config::default()).unwrap();
        bind_session_in_dir(&dir, "ses_fb", None, Some("model-fb")).unwrap();
        let saved = state::load_config(&dir);
        assert_eq!(saved.resolve_peer_session("acct-1", "owner-1").as_deref(), Some("ses_fb"));
        assert_eq!(saved.resolve_peer_model("acct-1", "owner-1").as_deref(), Some("model-fb"));
    }

    #[test]
    fn acquire_serve_lock_default_returns_already_running_without_touching_existing() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().to_path_buf();
        let first = state::InstanceLock::try_acquire(&dir).unwrap().expect("首例应持锁");
        let mut runtime = RuntimeState::new(STATUS_RUNNING);
        runtime.pid = Some(std::process::id());
        runtime.bound_user = Some("owner-1".into());
        state::save_runtime(&dir, &runtime).unwrap();
        let runtime_bytes_before = std::fs::read(state::runtime_path(&dir)).unwrap();
        let error = match acquire_serve_lock(&dir, false) {
            Ok(_) => panic!("锁冲突时默认应返回 AlreadyRunning"),
            Err(error) => error,
        };
        assert!(error.downcast_ref::<AlreadyRunning>().is_some(), "应为 AlreadyRunning(75): {error:#}");
        assert_eq!(crate::bridge::EXIT_ALREADY_RUNNING, 75);
        assert_eq!(std::fs::read(state::runtime_path(&dir)).unwrap(), runtime_bytes_before);
        assert!(state::InstanceLock::try_acquire(&dir).unwrap().is_none(), "存活实例锁应仍被持有");
        drop(first);
        let reacquired = acquire_serve_lock(&dir, false).unwrap();
        drop(reacquired);
    }

    #[test]
    fn prepare_serve_config_no_change_does_not_write_disk() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().to_path_buf();
        let work = dir.to_string_lossy().to_string();
        let mut external = Config::default();
        external.allow_from = vec!["owner-1".into()];
        external.working_dir = Some(work.clone());
        external.active_session_id = Some("ses_external_long".into());
        external.get_updates_buf = "cursor-external".into();
        external.auto_start = false;
        external.set_peer_model("acct-1", "owner-1", Some("model-ext".into()), 7);
        std::fs::write(state::config_path(&dir), serde_json::to_string(&external).unwrap()).unwrap();
        let bytes_before = std::fs::read(state::config_path(&dir)).unwrap();
        let (config, working_path) = load_and_prepare_serve_config(&dir, Some("D:/should-not-win".into())).unwrap();
        assert_eq!(working_path, PathBuf::from(&work));
        assert_eq!(config.active_session_id.as_deref(), Some("ses_external_long"));
        assert!(!config.auto_start);
        assert_eq!(config.get_updates_buf, "cursor-external");
        assert_eq!(config.resolve_peer_model("acct-1", "owner-1").as_deref(), Some("model-ext"));
        assert_eq!(std::fs::read(state::config_path(&dir)).unwrap(), bytes_before, "无变更不得写盘覆写");
    }

    #[test]
    fn prepare_serve_config_change_merges_latest_disk_before_write() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().to_path_buf();
        let work = dir.to_string_lossy().to_string();
        let mut disk = Config::default();
        disk.allow_from = vec!["owner-1".into()];
        disk.working_dir = Some("D:/definitely-not-exist-external".into());
        disk.active_session_id = Some("ses_disk_new".into());
        disk.get_updates_buf = "cursor-disk".into();
        disk.auto_start = false;
        disk.set_peer_model("acct-1", "owner-1", Some("model-disk".into()), 9);
        state::save_config(&dir, &disk).unwrap();
        let mut stale = Config::default();
        stale.allow_from = vec!["owner-1".into()];
        stale.working_dir = Some("D:/definitely-not-exist-stale".into());
        stale.active_session_id = Some("ses_stale".into());
        stale.get_updates_buf = "cursor-stale".into();
        stale.auto_start = true;
        let (merged, working_path) = prepare_serve_config(&dir, stale, Some(work.clone())).unwrap();
        assert_eq!(working_path, PathBuf::from(&work));
        assert_eq!(merged.working_dir.as_deref(), Some(work.as_str()));
        assert_eq!(merged.active_session_id.as_deref(), Some("ses_disk_new"));
        assert!(!merged.auto_start);
        assert_eq!(merged.get_updates_buf, "cursor-stale");
        assert_eq!(merged.resolve_peer_model("acct-1", "owner-1").as_deref(), Some("model-disk"));
        let saved = state::load_config(&dir);
        assert_eq!(saved.active_session_id.as_deref(), Some("ses_disk_new"));
        assert_eq!(saved.working_dir.as_deref(), Some(work.as_str()));
        assert_eq!(saved.resolve_peer_model("acct-1", "owner-1").as_deref(), Some("model-disk"));
    }

    #[test]
    fn target_peer_id_falls_back_to_runtime_bound_user() {
        let empty_config = Config::default();
        let empty_account = Account::default();
        assert_eq!(target_peer_id(&empty_config, Some(&empty_account), Some(" bound-1 ")).as_deref(), Some("bound-1"));
        let mut account = Account::default();
        account.user_id = "owner-acc".into();
        assert_eq!(target_peer_id(&empty_config, Some(&account), Some("bound-1")).as_deref(), Some("owner-acc"));
        let mut config = Config::default();
        config.allow_from = vec!["owner-allow".into()];
        assert_eq!(target_peer_id(&config, Some(&account), Some("bound-1")).as_deref(), Some("owner-allow"));
        assert_eq!(target_peer_id(&empty_config, None, Some("  ")), None);
    }

    #[test]
    fn bind_and_set_model_fall_back_to_runtime_bound_user() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().to_path_buf();
        let mut account = test_account();
        account.user_id = " ".into();
        state::save_account(&dir, &account).unwrap();
        state::save_config(&dir, &Config::default()).unwrap();
        let mut runtime = RuntimeState::new(STATUS_RUNNING);
        runtime.bound_user = Some("owner-bound".into());
        state::save_runtime(&dir, &runtime).unwrap();
        set_model_in_dir(&dir, "model-bound").unwrap();
        assert_eq!(state::load_config(&dir).resolve_peer_model("acct-1", "owner-bound").as_deref(), Some("model-bound"));
        bind_session_in_dir(&dir, "ses-bound", None, None).unwrap();
        let saved = state::load_config(&dir);
        assert_eq!(saved.resolve_peer_session("acct-1", "owner-bound").as_deref(), Some("ses-bound"));
        assert_eq!(saved.resolve_peer_model("acct-1", "owner-bound").as_deref(), Some("model-bound"));
    }
}
