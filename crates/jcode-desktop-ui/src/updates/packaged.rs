//! Automatic updates for packaged Linux, FreeBSD and Windows builds.
//!
//! Mirrors what Sparkle does on macOS: check at launch and periodically,
//! download and install the new release in the background, then offer a
//! restart. Restarting relaunches every open window onto the new build with
//! its workspace restored. Quitting and reopening also runs the new build.
//!
//! 后台失败不再静默：保留温和的 `Failed` 状态（短可读原因、无刺眼红框），
//! 并按 15m -> 30m -> 1h 退避重试（限流至少 1h），成功后恢复 4h 轮询。
//! 后台运行中用户手动点击不会丢弃：置 `PENDING_MANUAL_REQUEST`，当前 run
//! 结束后以用户触发方式再跑一轮。
use std::{
    sync::{
        Mutex,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
    time::Duration,
};

use super::{ReleaseStatus, UpdateState, set, store_release_status};

/// How often a long-running Desktop looks for a new release.
const CHECK_INTERVAL: Duration = Duration::from_secs(4 * 60 * 60);
/// Let startup finish before touching the network.
const FIRST_CHECK_DELAY: Duration = Duration::from_secs(20);

static RUNNING: AtomicBool = AtomicBool::new(false);
/// 后台 run 进行中用户又点了检查/更新：当前 run 结束后以用户触发再跑。
static PENDING_MANUAL_REQUEST: AtomicBool = AtomicBool::new(false);
/// 连续失败次数（驱动 15m -> 30m -> 1h 退避）。
static FAILURE_STREAK: AtomicU32 = AtomicU32::new(0);
static SCHEDULED: AtomicBool = AtomicBool::new(false);
/// The installed build a restart should launch.
static RELAUNCH: Mutex<Option<std::path::PathBuf>> = Mutex::new(None);

pub(crate) fn supported() -> bool {
    !super::custom_build()
        && jcode_desktop_updater::Target::current().is_ok()
        && crate::update_entry::release_version().is_some()
}

/// 一次 packaged run 的结果，用于调度退避。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum RunOutcome {
    UpToDate,
    Installed,
    AlreadyReady,
    AlreadyRunning,
    Failed { rate_limited: bool },
}

/// 失败退避：15m -> 30m -> 1h；限流至少 1h。
pub(crate) fn backoff_delay_for_failure(streak: u32, rate_limited: bool) -> Duration {
    let base = match streak {
        0 | 1 => Duration::from_secs(15 * 60),
        2 => Duration::from_secs(30 * 60),
        _ => Duration::from_secs(60 * 60),
    };
    if rate_limited {
        base.max(Duration::from_secs(60 * 60))
    } else {
        base
    }
}

fn next_poll_delay(outcome: RunOutcome) -> Duration {
    match outcome {
        RunOutcome::Failed { rate_limited } => {
            let streak = FAILURE_STREAK.load(Ordering::Acquire);
            backoff_delay_for_failure(streak, rate_limited)
        }
        _ => CHECK_INTERVAL,
    }
}

/// 供 `updates::request_now` 在 AlreadyChecking 时保留用户点击。
pub(super) fn note_pending_manual_request() {
    PENDING_MANUAL_REQUEST.store(true, Ordering::Release);
}

pub(super) fn pending_manual_request() -> bool {
    PENDING_MANUAL_REQUEST.load(Ordering::Acquire)
}

fn take_pending_manual_request() -> bool {
    PENDING_MANUAL_REQUEST.swap(false, Ordering::AcqRel)
}

fn is_rate_limit_error(text: &str) -> bool {
    let text = text.to_ascii_lowercase();
    text.contains("rate limiting")
        || text.contains("rate limited")
        || text.contains("429")
        || text.contains("403")
        || text.contains("限流")
}

/// 把底层失败归纳为温和、短句、可操作的原因（不回显路径堆栈）。
pub(crate) fn gentle_failure_reason(detail: &str) -> String {
    let lower = detail.to_ascii_lowercase();
    if lower.contains("not writable") || lower.contains("program files") {
        return "安装目录不可写（可能位于 Program Files 等系统目录），请将 OiiO 移到您有权限的文件夹后重试"
            .to_owned();
    }
    if is_rate_limit_error(detail) {
        return "更新服务器暂时限流，将稍后自动重试".to_owned();
    }
    if lower.contains("timed out")
        || lower.contains("timeout")
        || lower.contains("connect")
        || lower.contains("dns")
        || lower.contains("network")
        || lower.contains("offline")
    {
        return "网络暂时不可达或超时，将稍后自动重试".to_owned();
    }
    if lower.contains("sha-256") || lower.contains("sha256") {
        return "下载内容校验未通过，已跳过本次更新，将稍后重试".to_owned();
    }
    if lower.contains("unexpectedly stopped") || lower.contains("panic") {
        return "更新过程意外中断，将稍后自动重试".to_owned();
    }
    "更新暂时失败，将稍后自动重试".to_owned()
}

fn failure_message(failure: &jcode_desktop_updater::Failure) -> String {
    format!("OiiO 更新暂时失败：{}。可点击重试。", gentle_failure_reason(&format!("{failure:#}")))
}

/// Start the background update loop once per process.
pub(super) fn schedule() {
    if SCHEDULED.swap(true, Ordering::AcqRel) {
        return;
    }
    let _ = std::thread::Builder::new()
        .name("desktop-auto-update".into())
        .spawn(|| {
            let delay = if std::env::var_os("JCODE_DESKTOP_LIVE_UPDATE_TEST").is_some() {
                Duration::from_secs(1)
            } else {
                FIRST_CHECK_DELAY
            };
            std::thread::sleep(delay);
            if let Some(running) = crate::update_entry::release_version() {
                jcode_desktop_updater::cleanup_after_update(&running);
            }
            loop {
                let outcome = run(false);
                std::thread::sleep(next_poll_delay(outcome));
            }
        });
}

/// A user-requested check, as for `/update` or the version pill.
/// 后台正在跑时不会丢弃点击，而是标记 pending 后再以用户触发跑一轮。
pub(super) fn start() {
    let _ = std::thread::Builder::new()
        .name("desktop-update".into())
        .spawn(|| {
            let _ = run(true);
        });
}

fn run(requested: bool) -> RunOutcome {
    if RUNNING.swap(true, Ordering::AcqRel) {
        if requested {
            note_pending_manual_request();
        }
        return RunOutcome::AlreadyRunning;
    }
    let mut requested = requested;
    let outcome = loop {
        let outcome = run_once(requested);
        update_failure_streak(outcome);
        if take_pending_manual_request() {
            // 用户在本次 run 期间点击过：以用户触发方式再跑一轮，绝不丢弃。
            requested = true;
            continue;
        }
        break outcome;
    };
    RUNNING.store(false, Ordering::Release);
    outcome
}

fn update_failure_streak(outcome: RunOutcome) {
    match outcome {
        RunOutcome::Failed { .. } => {
            FAILURE_STREAK.fetch_add(1, Ordering::AcqRel);
        }
        RunOutcome::UpToDate | RunOutcome::Installed => {
            FAILURE_STREAK.store(0, Ordering::Release);
        }
        RunOutcome::AlreadyReady | RunOutcome::AlreadyRunning => {}
    }
}

fn install_writable_diagnosis() -> Option<String> {
    let executable = std::env::current_exe().ok()?;
    let dir = executable.parent()?;
    jcode_desktop_updater::install_dir_writable_diagnosis(dir)
}

fn run_once(requested: bool) -> RunOutcome {
    let Some(running) = crate::update_entry::release_version() else {
        return RunOutcome::AlreadyReady;
    };
    // A finished download stays offered until the user restarts.
    if matches!(super::current(), UpdateState::ReadyToRestart { .. }) && !requested {
        return RunOutcome::AlreadyReady;
    }
    // 启动/检查阶段显式诊断安装目录不可写，给出温和可操作的提示。
    if let Some(diagnosis) = install_writable_diagnosis() {
        let reason = gentle_failure_reason(&diagnosis);
        store_release_status(ReleaseStatus::Error { message: reason.clone() });
        set(UpdateState::Failed {
            message: format!("OiiO 更新暂时失败：{reason}。可点击重试。"),
        });
        return RunOutcome::Failed { rate_limited: false };
    }
    if requested {
        set(UpdateState::Checking);
    }
    let result = std::panic::catch_unwind(|| {
        jcode_desktop_updater::update(&running, &mut |progress| match progress {
            jcode_desktop_updater::Progress::Downloading { version } => {
                set(UpdateState::Available {
                    version: version.to_string(),
                })
            }
        })
    })
    .unwrap_or_else(|_| {
        Err(jcode_desktop_updater::Failure {
            stage: "panic",
            kind: None,
            error: anyhow::anyhow!("the updater unexpectedly stopped"),
        })
    });
    crate::update_entry::report(crate::update_entry::RELEASE_VERSION, &result);
    match result {
        Ok(jcode_desktop_updater::Outcome::UpToDate { version }) => {
            store_release_status(ReleaseStatus::Current {
                latest: version.to_string(),
            });
            if requested {
                set(UpdateState::Finished {
                    message: format!("OiiO {version} is up to date."),
                });
            } else {
                set(UpdateState::Idle);
            }
            RunOutcome::UpToDate
        }
        Ok(jcode_desktop_updater::Outcome::Installed {
            version, relaunch, ..
        }) => {
            *RELAUNCH.lock().unwrap_or_else(|error| error.into_inner()) = Some(relaunch);
            store_release_status(ReleaseStatus::Current {
                latest: version.to_string(),
            });
            set(UpdateState::ReadyToRestart {
                version: version.to_string(),
            });
            RunOutcome::Installed
        }
        Err(failure) => {
            let detail = format!("{failure:#}");
            let rate_limited = is_rate_limit_error(&detail);
            let reason = gentle_failure_reason(&detail);
            eprintln!(
                "background desktop update failed at {}: {failure}",
                failure.stage
            );
            store_release_status(ReleaseStatus::Error {
                message: reason.clone(),
            });
            // 后台失败不再静默置回 Idle：保留温和的 Failed 状态与原因。
            set(UpdateState::Failed {
                message: format!("OiiO 更新暂时失败：{reason}。可点击重试。"),
            });
            RunOutcome::Failed { rate_limited }
        }
    }
}

/// Relaunch every window onto the installed update. Returns whether a restart
/// was started.
pub(super) fn install_now() -> bool {
    let Some(executable) = RELAUNCH
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .clone()
    else {
        return false;
    };
    match crate::restart_spawn::spawn_worker_with(false, Some(&executable)) {
        Ok(()) => true,
        Err(error) => {
            set(UpdateState::Failed {
                message: format!(
                    "Could not restart into the update ({error}). Quit and reopen OiiO to use it."
                ),
            });
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failure_backoff_escalates_and_rate_limits_wait_at_least_one_hour() {
        assert_eq!(backoff_delay_for_failure(0, false), Duration::from_secs(15 * 60));
        assert_eq!(backoff_delay_for_failure(1, false), Duration::from_secs(15 * 60));
        assert_eq!(backoff_delay_for_failure(2, false), Duration::from_secs(30 * 60));
        assert_eq!(backoff_delay_for_failure(3, false), Duration::from_secs(60 * 60));
        assert_eq!(backoff_delay_for_failure(9, false), Duration::from_secs(60 * 60));
        assert_eq!(backoff_delay_for_failure(1, true), Duration::from_secs(60 * 60));
        assert_eq!(backoff_delay_for_failure(2, true), Duration::from_secs(60 * 60));
    }

    #[test]
    fn pending_manual_request_is_remembered_and_consumed_once() {
        let _ = take_pending_manual_request();
        assert!(!pending_manual_request());
        note_pending_manual_request();
        assert!(pending_manual_request());
        assert!(take_pending_manual_request());
        assert!(!pending_manual_request());
        assert!(!take_pending_manual_request());
    }

    #[test]
    fn failure_reasons_are_gentle_and_classified() {
        assert!(gentle_failure_reason("HTTP 429 rate limited").contains("限流"));
        assert!(gentle_failure_reason("connection timed out").contains("网络"));
        assert!(gentle_failure_reason("folder is not writable under Program Files").contains("Program Files"));
        assert!(gentle_failure_reason("SHA-256 mismatch").contains("校验"));
        assert_eq!(gentle_failure_reason("something odd"), "更新暂时失败，将稍后自动重试");
        // failure_message 复述同一温和原因而非堆栈细节
        let failure = jcode_desktop_updater::Failure {
            stage: "check",
            kind: None,
            error: anyhow::anyhow!("request timed out after 25s"),
        };
        assert!(failure_message(&failure).contains("网络"));
        assert!(failure_message(&failure).contains("重试"));
    }
}
