#![deny(unsafe_code)]
//! [INPUT]: 依赖 bridge 模块的 login/serve/status/logout/set-dir 入口与 std 命令行参数。
//! [OUTPUT]: 提供 `jcode-weixin-bridge` 可执行文件的 CLI 入口与用法说明。
//! [POS]: 二进制入口；只解析命令行参数并分发给 bridge，不承载业务逻辑。
//! [PROTOCOL]: Update this header on change, then check CLAUDE.md

mod bridge;
mod ilink;
mod media;
mod state;

use std::path::Path;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;

const USAGE: &str = "\
用法：
  jcode-weixin-bridge login [--working-dir <dir>]   扫码登录微信（stdout 输出 NDJSON 事件）
  jcode-weixin-bridge serve [--working-dir <dir>] [--replace]   启动消息桥接服务（默认锁冲突退出码75，--replace才接管）
  jcode-weixin-bridge status                        查看登录与运行状态（JSON）
  jcode-weixin-bridge logout                        停止服务并清除登录凭据
  jcode-weixin-bridge set-dir <dir>                 设置工作目录（stdout 输出 JSON）
  jcode-weixin-bridge bind-session --session-id <sid> [--working-dir <dir>] [--model <model>]  绑定会话（OiiO 对接）
  jcode-weixin-bridge set-model --model <model>     设置默认覆盖模型（default/空=清除）
  jcode-weixin-bridge set-auto-start <true|false>   设置开机自启开关（兼容 --enabled）
  jcode-weixin-bridge help                          显示本帮助";

#[derive(Debug, PartialEq, Eq)]
enum Cli {
    Login { working_dir: Option<String> },
    Serve { working_dir: Option<String>, replace: bool },
    Status,
    Logout,
    SetDir { dir: String },
    BindSession { session_id: String, working_dir: Option<String>, model: Option<String> },
    SetModel { model: String },
    SetAutoStart { enabled: bool },
    Help,
}

fn parse_bool_token(raw: &str) -> Result<bool, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "true" | "1" => Ok(true),
        "false" | "0" => Ok(false),
        other => Err(format!("布尔参数无效：{other}（应为 true/false/1/0）")),
    }
}

fn parse_args(args: &[String]) -> Result<Cli, String> {
    let Some(command) = args.first().map(String::as_str) else {
        return Err("缺少子命令".to_string());
    };
    let rest = &args[1..];
    match command {
        "login" | "serve" => {
            let mut working_dir: Option<String> = None;
            let mut replace = false;
            let mut index = 0usize;
            while index < rest.len() {
                let arg = rest[index].as_str();
                if arg == "--working-dir" {
                    let Some(value) = rest.get(index + 1) else {
                        return Err("--working-dir 缺少目录参数".to_string());
                    };
                    working_dir = Some(value.clone());
                    index += 2;
                    continue;
                }
                if arg == "--replace" {
                    if command != "serve" {
                        return Err("--replace 仅适用于 serve".to_string());
                    }
                    replace = true;
                    index += 1;
                    continue;
                }
                if let Some(value) = arg.strip_prefix("--working-dir=") {
                    working_dir = Some(value.to_string());
                    index += 1;
                    continue;
                }
                return Err(format!("未知参数：{arg}"));
            }
            if command == "login" {
                Ok(Cli::Login { working_dir })
            } else {
                Ok(Cli::Serve { working_dir, replace })
            }
        }
        "set-dir" => {
            if rest.is_empty() {
                return Err("set-dir 缺少目录参数".to_string());
            }
            if rest.len() > 1 {
                return Err(format!("set-dir 不接受额外参数：{}", rest.join(" ")));
            }
            Ok(Cli::SetDir {
                dir: rest[0].clone(),
            })
        }
        "bind-session" => {
            let mut session_id: Option<String> = None;
            let mut working_dir: Option<String> = None;
            let mut model: Option<String> = None;
            let mut index = 0usize;
            while index < rest.len() {
                let arg = rest[index].clone();
                let (name, inline_value) = match arg.split_once('=') {
                    Some((name, value)) if name.starts_with("--") => (name.to_string(), Some(value.to_string())),
                    _ => (arg.clone(), None),
                };
                let take_value = |index: &mut usize| -> Result<String, String> {
                    if let Some(value) = inline_value.clone() {
                        return Ok(value);
                    }
                    let Some(value) = rest.get(*index + 1) else {
                        return Err(format!("{name} 缺少参数"));
                    };
                    *index += 1;
                    Ok(value.clone())
                };
                match name.as_str() {
                    "--session-id" => session_id = Some(take_value(&mut index)?),
                    "--working-dir" => working_dir = Some(take_value(&mut index)?),
                    "--model" => model = Some(take_value(&mut index)?),
                    other => return Err(format!("bind-session 未知参数：{other}")),
                }
                index += 1;
            }
            let Some(session_id) = session_id else {
                return Err("bind-session 缺少 --session-id".to_string());
            };
            Ok(Cli::BindSession { session_id, working_dir, model })
        }
        "set-model" => {
            let mut model: Option<String> = None;
            let mut index = 0usize;
            while index < rest.len() {
                let arg = rest[index].clone();
                if arg == "--model" {
                    let Some(value) = rest.get(index + 1) else {
                        return Err("--model 缺少参数".to_string());
                    };
                    model = Some(value.clone());
                    index += 2;
                    continue;
                }
                if let Some(value) = arg.strip_prefix("--model=") {
                    model = Some(value.to_string());
                    index += 1;
                    continue;
                }
                return Err(format!("set-model 未知参数：{arg}"));
            }
            let Some(model) = model else {
                return Err("set-model 缺少 --model".to_string());
            };
            Ok(Cli::SetModel { model })
        }
        "set-auto-start" => {
            let mut enabled: Option<bool> = None;
            let mut index = 0usize;
            while index < rest.len() {
                let arg = rest[index].clone();
                if arg == "--enabled" {
                    match rest.get(index + 1) {
                        Some(next) if matches!(next.trim().to_ascii_lowercase().as_str(), "true" | "false" | "1" | "0") => {
                            enabled = Some(parse_bool_token(next)?);
                            index += 2;
                        }
                        _ => {
                            enabled = Some(true);
                            index += 1;
                        }
                    }
                    continue;
                }
                if let Some(value) = arg.strip_prefix("--enabled=") {
                    enabled = Some(parse_bool_token(value)?);
                    index += 1;
                    continue;
                }
                if arg.starts_with('-') {
                    return Err(format!("set-auto-start 未知参数：{arg}"));
                }
                if enabled.is_some() {
                    return Err(format!("set-auto-start 不接受额外参数：{arg}"));
                }
                enabled = Some(parse_bool_token(&arg)?);
                index += 1;
            }
            let Some(enabled) = enabled else {
                return Err("set-auto-start 缺少 true/false 参数".to_string());
            };
            Ok(Cli::SetAutoStart { enabled })
        }
        "status" | "logout" => {
            if !rest.is_empty() {
                return Err(format!("{command} 不接受额外参数：{}", rest.join(" ")));
            }
            if command == "status" {
                Ok(Cli::Status)
            } else {
                Ok(Cli::Logout)
            }
        }
        "help" | "--help" | "-h" => Ok(Cli::Help),
        other => Err(format!("未知子命令：{other}")),
    }
}

/// 主线程 ID：`main()` 入口记录，仅主线程 panic 才允许把 runtime.json 落为 stopped。
static MAIN_THREAD_ID: OnceLock<std::thread::ThreadId> = OnceLock::new();

fn is_main_thread() -> bool {
    MAIN_THREAD_ID
        .get()
        .map(|id| *id == std::thread::current().id())
        .unwrap_or(false)
}

/// panic 后的 runtime 更新：仅主线程且 runtime.pid 匹配当前进程（write_exit_failure 内校验）时才落 STATUS_STOPPED；
/// 工作线程 panic 只记录日志（由钩子负责），不改写 runtime.json。
fn write_panic_exit_failure(dir: &Path, message: &str) {
    if !is_main_thread() {
        return;
    }
    write_exit_failure(dir, message);
}

/// 进程退出兜底：把错误写入 `bridge.log`，并把 `runtime.json` 落为已停止（保留目录/会话等兼容字段）。
/// 仅当 runtime 的 PID 匹配当前进程时才覆写，避免未持锁实例冲掉存活实例的状态。
fn write_exit_failure(dir: &Path, message: &str) {
    let _ = state::append_bridge_log(dir, "ERROR", &format!("服务退出：{message}"));
    let my_pid = std::process::id();
    let Some(mut runtime) = state::load_runtime(dir) else {
        return;
    };
    if runtime.pid != Some(my_pid) {
        let _ = state::append_bridge_log(
            dir,
            "WARN",
            &format!(
                "runtime.pid={:?} 与当前 pid={my_pid} 不匹配，跳过覆写 runtime.json",
                runtime.pid
            ),
        );
        return;
    }
    runtime.status = state::STATUS_STOPPED.to_string();
    runtime.health = None;
    runtime.last_error = Some(message.to_string());
    runtime.pid = None;
    if let Err(error) = state::save_runtime(dir, &runtime) {
        eprintln!("警告：写入运行状态失败：{error:#}");
    }
}

static PANIC_HOOK_ACTIVE: AtomicBool = AtomicBool::new(false);

/// 安装 panic 钩子：先执行原钩子，再把panic 写入 `bridge.log`，避免主循环静默崩溃无记录。
/// 用原子标志防重入：钩子内的文件操作若再次 panic，不再递归调用钩子逻辑。
fn install_panic_hook() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        previous(info);
        if PANIC_HOOK_ACTIVE.swap(true, Ordering::SeqCst) {
            return;
        }
        let message = if let Some(text) = info.payload().downcast_ref::<&str>() {
            (*text).to_string()
        } else if let Some(text) = info.payload().downcast_ref::<String>() {
            text.clone()
        } else {
            "未知 panic".to_string()
        };
        let location = info
            .location()
            .map(|loc| format!("（{}:{}:{}）", loc.file(), loc.line(), loc.column()))
            .unwrap_or_default();
        let dir = state::state_dir();
        let thread_name = std::thread::current().name().unwrap_or("<unnamed>").to_string();
        let _ = state::append_bridge_log(
            &dir,
            "ERROR",
            &format!("进程 panic（线程 {thread_name}）：{message}{location}"),
        );
        // 仅当当前为记录的主线程时才落 STATUS_STOPPED（且 PID 须匹配），工作线程 panic 不改写 runtime.json。
        write_panic_exit_failure(&dir, &format!("进程 panic（线程 {thread_name}）：{message}{location}"));
        PANIC_HOOK_ACTIVE.store(false, Ordering::SeqCst);
    }));
}

fn is_already_running(error: &anyhow::Error) -> bool {
    error.downcast_ref::<bridge::AlreadyRunning>().is_some()
}

fn main() -> ExitCode {
    let _ = MAIN_THREAD_ID.set(std::thread::current().id());
    install_panic_hook();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let cli = match parse_args(&args) {
        Ok(cli) => cli,
        Err(message) => {
            eprintln!("错误：{message}\n\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    let is_serve = matches!(cli, Cli::Serve { .. });
    let result = match cli {
        Cli::Login { working_dir } => bridge::run_login(working_dir),
        Cli::Serve { working_dir, replace } => bridge::run_serve(working_dir, replace),
        Cli::Status => bridge::run_status(),
        Cli::Logout => bridge::run_logout(),
        Cli::SetDir { dir } => bridge::run_set_dir(dir),
        Cli::BindSession { session_id, working_dir, model } => bridge::run_bind_session(session_id, working_dir, model),
        Cli::SetModel { model } => bridge::run_set_model(model),
        Cli::SetAutoStart { enabled } => bridge::run_set_auto_start(enabled),
        Cli::Help => {
            println!("{USAGE}");
            Ok(())
        }
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("错误：{error:#}");
            if is_already_running(&error) {
                // 已有存活实例在跑：返回专用码 75 让守护脚本直接退出，且不触碰存活实例的 runtime。
                return ExitCode::from(bridge::EXIT_ALREADY_RUNNING);
            }
            if is_serve {
                let dir = state::state_dir();
                write_exit_failure(&dir, &format!("{error:#}"));
            }
            ExitCode::from(1)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(parts: &[&str]) -> Vec<String> {
        parts.iter().map(|part| (*part).to_string()).collect()
    }

    #[test]
    fn already_running_maps_to_dedicated_exit_code() {
        assert_eq!(bridge::EXIT_ALREADY_RUNNING, 75);
        let running: anyhow::Error = bridge::AlreadyRunning.into();
        assert!(is_already_running(&running));
        let other = anyhow::Error::msg("普通错误");
        assert!(!is_already_running(&other));
    }

    #[test]
    fn parse_args_parses_set_dir() {
        assert_eq!(
            parse_args(&args(&["set-dir", "D:/work/project"])),
            Ok(Cli::SetDir {
                dir: "D:/work/project".to_string()
            })
        );
    }

    #[test]
    fn parse_args_rejects_set_dir_without_directory() {
        assert!(parse_args(&args(&["set-dir"])).is_err());
    }

    #[test]
    fn parse_args_rejects_set_dir_with_extra_arguments() {
        assert!(parse_args(&args(&["set-dir", "D:/a", "D:/b"])).is_err());
    }

    #[test]
    fn parse_args_parses_serve_replace_flag() {
        assert_eq!(parse_args(&args(&["serve"])), Ok(Cli::Serve { working_dir: None, replace: false }));
        assert_eq!(parse_args(&args(&["serve", "--replace"])), Ok(Cli::Serve { working_dir: None, replace: true }));
        assert_eq!(
            parse_args(&args(&["serve", "--working-dir", "D:/w", "--replace"])),
            Ok(Cli::Serve { working_dir: Some("D:/w".into()), replace: true })
        );
        assert!(parse_args(&args(&["login", "--replace"])).is_err());
    }

    #[test]
    fn parse_args_parses_bind_session_variants() {
        assert_eq!(
            parse_args(&args(&["bind-session", "--session-id", "ses_1", "--working-dir", "D:/w", "--model", "m1"])),
            Ok(Cli::BindSession { session_id: "ses_1".into(), working_dir: Some("D:/w".into()), model: Some("m1".into()) })
        );
        assert_eq!(
            parse_args(&args(&["bind-session", "--session-id=ses_2", "--model=default"])),
            Ok(Cli::BindSession { session_id: "ses_2".into(), working_dir: None, model: Some("default".into()) })
        );
        assert_eq!(
            parse_args(&args(&["bind-session", "--session-id", "ses_3", "--model", ""])),
            Ok(Cli::BindSession { session_id: "ses_3".into(), working_dir: None, model: Some(String::new()) })
        );
        assert!(parse_args(&args(&["bind-session"])).is_err());
        assert!(parse_args(&args(&["bind-session", "--session-id"])).is_err());
        assert!(parse_args(&args(&["bind-session", "--session-id", "s", "--unknown", "x"])).is_err());
    }

    #[test]
    fn parse_args_parses_set_model_and_set_auto_start() {
        assert_eq!(parse_args(&args(&["set-model", "--model", "m-x"])), Ok(Cli::SetModel { model: "m-x".into() }));
        assert_eq!(parse_args(&args(&["set-model", "--model="])), Ok(Cli::SetModel { model: String::new() }));
        assert!(parse_args(&args(&["set-model"])).is_err());
        assert_eq!(parse_args(&args(&["set-auto-start", "true"])), Ok(Cli::SetAutoStart { enabled: true }));
        assert_eq!(parse_args(&args(&["set-auto-start", "false"])), Ok(Cli::SetAutoStart { enabled: false }));
        assert_eq!(parse_args(&args(&["set-auto-start", "1"])), Ok(Cli::SetAutoStart { enabled: true }));
        assert_eq!(parse_args(&args(&["set-auto-start", "0"])), Ok(Cli::SetAutoStart { enabled: false }));
        assert_eq!(parse_args(&args(&["set-auto-start", "--enabled", "false"])), Ok(Cli::SetAutoStart { enabled: false }));
        assert_eq!(parse_args(&args(&["set-auto-start", "--enabled=true"])), Ok(Cli::SetAutoStart { enabled: true }));
        assert_eq!(parse_args(&args(&["set-auto-start", "--enabled"])), Ok(Cli::SetAutoStart { enabled: true }));
        assert!(parse_args(&args(&["set-auto-start"])).is_err());
        assert!(parse_args(&args(&["set-auto-start", "maybe"])).is_err());
    }

    #[test]
    fn write_exit_failure_records_stopped_runtime_and_log() {
        let dir = tempfile::tempdir().unwrap();
        let mut runtime = state::RuntimeState::new(state::STATUS_RUNNING);
        runtime.pid = Some(std::process::id());
        runtime.working_dir = Some("D:/work".to_string());
        runtime.active_session_id = Some("ses_1".to_string());
        state::save_runtime(dir.path(), &runtime).unwrap();

        write_exit_failure(dir.path(), "测试退出原因");

        let saved = state::load_runtime(dir.path()).unwrap();
        assert_eq!(saved.status, state::STATUS_STOPPED);
        assert_eq!(saved.last_error.as_deref(), Some("测试退出原因"));
        assert_eq!(saved.working_dir.as_deref(), Some("D:/work"));
        assert_eq!(saved.active_session_id.as_deref(), Some("ses_1"));
        let log = std::fs::read_to_string(state::bridge_log_path(dir.path())).unwrap();
        assert!(log.contains("测试退出原因"), "{log}");
    }

    #[test]
    fn write_exit_failure_preserves_runtime_when_pid_mismatches() {
        let dir = tempfile::tempdir().unwrap();
        let mut runtime = state::RuntimeState::new(state::STATUS_RUNNING);
        runtime.pid = Some(u32::MAX - 1);
        state::save_runtime(dir.path(), &runtime).unwrap();

        write_exit_failure(dir.path(), "不应覆写");

        let saved = state::load_runtime(dir.path()).unwrap();
        assert_eq!(saved.status, state::STATUS_RUNNING);
        assert_eq!(saved.pid, Some(u32::MAX - 1));
        assert_ne!(saved.last_error.as_deref(), Some("不应覆写"));
    }

    #[test]
    fn panic_on_worker_thread_does_not_mark_runtime_stopped() {
        let dir = tempfile::tempdir().unwrap();
        let mut runtime = state::RuntimeState::new(state::STATUS_RUNNING);
        runtime.pid = Some(std::process::id());
        runtime.health = Some(state::STATUS_DEGRADED.to_string());
        state::save_runtime(dir.path(), &runtime).unwrap();

        let path = dir.path().to_path_buf();
        let worker = std::thread::Builder::new()
            .name("prompt-worker-test".to_string())
            .spawn(move || write_panic_exit_failure(&path, "工作线程 panic"))
            .unwrap();
        worker.join().unwrap();

        let saved = state::load_runtime(dir.path()).unwrap();
        assert_eq!(saved.status, state::STATUS_RUNNING);
        assert_eq!(saved.pid, Some(std::process::id()));
        assert_eq!(saved.health.as_deref(), Some(state::STATUS_DEGRADED));
    }
}
