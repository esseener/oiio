//! Shared desktop updater state. macOS registers Sparkle callbacks. Linux
//! source checkouts rebuild through the host. Packaged Linux, FreeBSD and
//! Windows builds update themselves through `jcode_desktop_updater`.

#[cfg(target_os = "linux")]
mod linux;
mod packaged;

use std::ffi::{CStr, c_char, c_void};
use std::sync::atomic::{AtomicPtr, Ordering};
use std::sync::{Mutex, OnceLock};

/// Tests run in parallel and render workspace headers whose width follows
/// this state. Each test thread gets its own copy so one test's update state
/// never changes another test's layout.
#[cfg(test)]
macro_rules! per_test_thread {
    ($ty:ty, $init:expr) => {{
        thread_local! {
            static CELL: &'static Mutex<$ty> = Box::leak(Box::new(Mutex::new($init)));
        }
        CELL.with(|cell| *cell)
    }};
}

/// Public release availability, independent of installer/download state.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub enum ReleaseStatus {
    #[default]
    Unknown,
    Checking,
    /// Running release is equal to or newer than the latest public release.
    Current {
        latest: String,
    },
    Newer {
        version: String,
    },
    Error {
        message: String,
    },
    /// A checkout build cannot claim to be a published release.
    Source,
}

fn release_state() -> &'static Mutex<ReleaseStatus> {
    #[cfg(test)]
    return per_test_thread!(ReleaseStatus, ReleaseStatus::Unknown);
    #[cfg(not(test))]
    {
        static STATE: OnceLock<Mutex<ReleaseStatus>> = OnceLock::new();
        STATE.get_or_init(|| Mutex::new(ReleaseStatus::Unknown))
    }
}

/// 只读发布状态的 TTL：终态结果超过此时长后自动过期，下次渲染检查时重查，
/// 打破“只查一次永不刷新”。Checking/Source 不过期。
pub const RELEASE_STATUS_TTL: std::time::Duration = std::time::Duration::from_secs(30 * 60);

fn release_checked_at() -> &'static Mutex<Option<std::time::Instant>> {
    #[cfg(test)]
    return per_test_thread!(Option<std::time::Instant>, None);
    #[cfg(not(test))]
    {
        static CHECKED_AT: OnceLock<Mutex<Option<std::time::Instant>>> = OnceLock::new();
        CHECKED_AT.get_or_init(|| Mutex::new(None))
    }
}

fn note_release_checked() {
    *release_checked_at()
        .lock()
        .unwrap_or_else(|error| error.into_inner()) = Some(std::time::Instant::now());
}

fn clear_release_checked_at() {
    *release_checked_at()
        .lock()
        .unwrap_or_else(|error| error.into_inner()) = None;
}

/// 上次终态检查完成时间（无则为 None）。
pub fn release_status_checked_at() -> Option<std::time::Instant> {
    *release_checked_at()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
}

/// 当前终态发布状态是否已超过 TTL、应重新检查。
pub fn release_status_is_stale() -> bool {
    if !matches!(
        release_status(),
        ReleaseStatus::Current { .. } | ReleaseStatus::Newer { .. } | ReleaseStatus::Error { .. }
    ) {
        return false;
    }
    release_status_checked_at().is_some_and(|at| at.elapsed() >= RELEASE_STATUS_TTL)
}

pub fn release_status() -> ReleaseStatus {
    release_state()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .clone()
}

fn store_release_status(next: ReleaseStatus) {
    *release_state()
        .lock()
        .unwrap_or_else(|error| error.into_inner()) = next;
    note_release_checked();
    note_change();
}

/// How long the result of a check the user asked for stays visible.
pub const CHECK_FEEDBACK: std::time::Duration = std::time::Duration::from_secs(6);

#[derive(Clone, Copy, Default)]
struct Feedback {
    /// When the user last clicked to check.
    requested: Option<std::time::Instant>,
    /// When the release or update state last changed.
    changed: Option<std::time::Instant>,
}

fn feedback() -> &'static Mutex<Feedback> {
    #[cfg(test)]
    return per_test_thread!(Feedback, Feedback::default());
    #[cfg(not(test))]
    {
        static FEEDBACK: Mutex<Feedback> = Mutex::new(Feedback {
            requested: None,
            changed: None,
        });
        &FEEDBACK
    }
}

fn note_change() {
    feedback()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .changed = Some(std::time::Instant::now());
}

/// Record that the user asked to check, so the UI shows its progress and result.
pub fn note_user_check() {
    let now = std::time::Instant::now();
    *feedback().lock().unwrap_or_else(|error| error.into_inner()) = Feedback {
        requested: Some(now),
        changed: Some(now),
    };
}

/// Whether a check the user asked for is still running or its result is
/// still fresh enough to show beside the version.
pub fn user_check_visible() -> bool {
    let Feedback { requested, changed } =
        *feedback().lock().unwrap_or_else(|error| error.into_inner());
    let Some(requested) = requested else {
        return false;
    };
    if release_status() == ReleaseStatus::Checking || current().is_busy() {
        return true;
    }
    let settled = changed.map_or(requested, |changed| changed.max(requested));
    settled.elapsed() < CHECK_FEEDBACK
}

/// oiio: `-cn.` builds are regular packaged OiiO releases (`0.8.3-cn.XX`)
/// published to `esseener/oiio`, so they check, download, verify, swap and
/// restart through the packaged updater like any other release. Only an
/// explicit opt-out env var makes a build non-updatable here; source
/// checkouts are handled separately via `is_source_build`/`source_build`.
fn updates_disabled_by_env() -> bool {
    std::env::var_os("OIIO_DISABLE_UPDATES").is_some()
        || std::env::var_os("JCODE_DESKTOP_DISABLE_UPDATES").is_some()
}

fn custom_build_for(_version: &str, disabled_by_env: bool) -> bool {
    disabled_by_env
}

pub(crate) fn custom_build() -> bool {
    custom_build_for(
        crate::update_entry::RELEASE_VERSION,
        updates_disabled_by_env(),
    )
}

/// Whether this process runs from a Cargo checkout rather than an install.
pub fn is_source_build() -> bool {
    static SOURCE: OnceLock<bool> = OnceLock::new();
    *SOURCE.get_or_init(source_build)
}

#[cfg(test)]
pub fn set_release_status(next: ReleaseStatus) {
    store_release_status(next);
}

/// Binary file names that count as a Cargo-checkout launch when found under
/// `target/<profile>/`. Packaged installs can also be staged under a
/// checkout, so this only matches the desktop binary itself, never helper
/// or test binaries. Windows is case-insensitive and the packaged desktop
/// may be renamed to `OiiO.exe`, so match both brand names caselessly.
pub(crate) fn is_source_binary_name(binary: &std::ffi::OsStr) -> bool {
    let name = binary.to_string_lossy();
    name.eq_ignore_ascii_case("jcode-desktop")
        || name.eq_ignore_ascii_case("jcode-desktop.exe")
        || name.eq_ignore_ascii_case("oiio")
        || name.eq_ignore_ascii_case("oiio.exe")
}

fn source_build() -> bool {
    let Ok(executable) = std::env::current_exe() else {
        return false;
    };
    let manifest = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let Some(checkout) = manifest.parent().and_then(std::path::Path::parent) else {
        return false;
    };
    #[cfg(target_os = "linux")]
    {
        linux::source_executable(&executable, checkout)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let Ok(relative) = executable.strip_prefix(checkout.join("target")) else {
            return false;
        };
        let components: Vec<_> = relative.iter().collect();
        checkout.join("Cargo.toml").is_file()
            && match components.as_slice() {
                [profile, binary] | [_, profile, binary] => {
                    (*profile == "debug" || *profile == "release")
                        && is_source_binary_name(*binary)
                }
                _ => false,
            }
    }
}

fn compare_release(running: &str, latest: semver::Version) -> anyhow::Result<ReleaseStatus> {
    let running = semver::Version::parse(running)?;
    // Build metadata does not affect SemVer precedence. `-cn.<num>` 通道由
    // updater 的 is_newer 门禁处理：同 base 稳定版不覆盖 cn 当前版本。
    Ok(if jcode_desktop_updater::is_newer(&latest, &running) {
        ReleaseStatus::Newer {
            version: latest.to_string(),
        }
    } else {
        ReleaseStatus::Current {
            latest: latest.to_string(),
        }
    })
}

fn fixture_release_status(value: &str) -> ReleaseStatus {
    match value {
        "current" => ReleaseStatus::Current {
            latest: crate::build_info::VERSION.into(),
        },
        "newer" => ReleaseStatus::Newer {
            version: "0.2.0-beta.1".into(),
        },
        "checking" => ReleaseStatus::Checking,
        "error" => ReleaseStatus::Error {
            message: crate::tr("Could not reach the release server").into(),
        },
        "source" => ReleaseStatus::Source,
        _ => ReleaseStatus::Unknown,
    }
}

/// Safe to call from every render. Only the first call starts a read-only worker.
/// This never invokes request_now, Sparkle, an installer, or a source rebuild.
/// UI rendering observes completion via release_status, with no host ABI changes.
pub fn ensure_release_check() {
    // TTL 过期：终态结果超过 30 分钟自动失效并重查，不再只查一次。
    if release_status_is_stale() {
        recheck_release();
    }
    let mut state = release_state()
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    if *state != ReleaseStatus::Unknown {
        return;
    }
    if crate::harness::screenshot_mode() {
        // Offline screenshots must never contact the network, except the
        // automatic-update acceptance test, which opts in to the live channel.
        if std::env::var_os("JCODE_DESKTOP_LIVE_UPDATE_TEST").is_some() && packaged::supported() {
            *state = ReleaseStatus::Checking;
            note_release_checked();
            drop(state);
            report_active();
            packaged::schedule();
            return;
        }
        *state = fixture_release_status(
            &std::env::var("JCODE_DESKTOP_SCREENSHOT_RELEASE_STATUS")
                .unwrap_or_else(|_| "source".into()),
        );
        note_release_checked();
        drop(state);
        // Preview the inline result of clicking the version pill.
        if std::env::var_os("JCODE_DESKTOP_SCREENSHOT_UPDATE_CLICKED").is_some() {
            note_user_check();
        }
        return;
    }
    if custom_build() {
        *state = ReleaseStatus::Current {
            latest: env!("JCODE_DESKTOP_VERSION").to_string(),
        };
        note_release_checked();
        return;
    }
    // Render tests run from Cargo test executables, not a packaged release.
    // Never let a unit test start external network work.
    if cfg!(test) || source_build() {
        *state = ReleaseStatus::Source;
        note_release_checked();
        return;
    }
    *state = ReleaseStatus::Checking;
    drop(state);
    note_release_checked();
    note_change();
    report_active();
    // Packaged builds without Sparkle download updates on their own, the same
    // way Sparkle does on macOS.
    if CHECK_NOW.load(Ordering::Acquire).is_null() && packaged::supported() {
        packaged::schedule();
    }
    spawn_release_check();
}

/// A release check the user asked for. Unlike the automatic check this also
/// runs in source builds, so a checkout can see whether a newer release
/// exists. It never installs or rebuilds anything.
pub fn check_release_now() {
    {
        let mut state = release_state()
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if *state == ReleaseStatus::Checking {
            return;
        }
        if cfg!(test) {
            // Never touch the network from tests.
            *state = ReleaseStatus::Checking;
            note_release_checked();
            drop(state);
            note_change();
            return;
        }
        if crate::harness::screenshot_mode() {
            // Offline screenshots resolve to their fixture instead.
            *state = fixture_release_status(
                &std::env::var("JCODE_DESKTOP_SCREENSHOT_RELEASE_STATUS")
                    .unwrap_or_else(|_| "current".into()),
            );
            note_release_checked();
            drop(state);
            note_change();
            return;
        }
        if custom_build() {
            *state = ReleaseStatus::Current {
                latest: env!("JCODE_DESKTOP_VERSION").to_string(),
            };
            note_release_checked();
            drop(state);
            note_change();
            return;
        }
        *state = ReleaseStatus::Checking;
    }
    note_change();
    spawn_release_check();
}

fn spawn_release_check() {
    if let Err(error) = std::thread::Builder::new()
        .name("desktop-release-check".into())
        .spawn(|| {
            let result = std::panic::catch_unwind(|| {
                compare_release(
                    env!("JCODE_DESKTOP_VERSION"),
                    jcode_desktop_updater::latest()?,
                )
            })
            .unwrap_or_else(|_| {
                Err(anyhow::anyhow!(
                    crate::tr("Release checker unexpectedly stopped")
                ))
            });
            store_release_status(match result {
                Ok(status) => status,
                Err(error) => ReleaseStatus::Error {
                    message: format!("{error:#}"),
                },
            });
        })
    {
        store_release_status(ReleaseStatus::Error {
            message: if jcode_desktop_i18n::is_zh() {
                format!("无法启动版本检查程序：{error}")
            } else {
                format!("Could not start release checker: {error}")
            },
        });
    }
}

/// Anonymous fleet version telemetry for a packaged build: at most once per day
/// per version, honoring the user's telemetry opt-out. This is how we measure
/// whether a release actually reaches users.
fn report_active() {
    let _ = std::thread::Builder::new()
        .name("desktop-active".into())
        .spawn(|| {
            jcode_base::telemetry::record_desktop_active(crate::update_entry::RELEASE_VERSION)
        });
}

/// Forget the cached release result so the next render checks again.
/// An in-flight check is left alone.
pub fn recheck_release() {
    let mut state = release_state()
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    if *state != ReleaseStatus::Checking {
        *state = ReleaseStatus::Unknown;
        clear_release_checked_at();
    }
}

/// What the updater is doing right now, in the user's terms.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub enum UpdateState {
    /// Nothing to say: the app is current, or has not looked yet.
    #[default]
    Idle,
    /// A Linux request completed without forcibly restarting the user's work.
    Finished { message: String },
    /// A recoverable error. A subsequent `/update` retries the operation.
    Failed { message: String },
    /// A scheduled or user-requested check is in flight.
    Checking,
    /// A newer build exists and Sparkle is fetching it.
    Available { version: String },
    /// The download is staged; the next launch runs the new build.
    ReadyToRestart { version: String },
}

impl UpdateState {
    /// The chip's text. `None` means the chip should not paint at all, which
    /// keeps the quiet case genuinely quiet.
    pub fn label(&self) -> Option<String> {
        match self {
            Self::Idle => None,
            Self::Finished { .. } => Some(crate::tr("desktop update status · see result").into()),
            Self::Failed { .. } => {
                Some(crate::tr("desktop update failed · see /update result").into())
            }
            Self::Checking => Some(crate::tr("checking for updates").to_owned()),
            Self::Available { version } => Some(if jcode_desktop_i18n::is_zh() {
                if version == crate::tr("a new version") {
                    "正在下载新版本".to_owned()
                } else {
                    format!("正在下载 {version}")
                }
            } else {
                format!("downloading {version}")
            }),
            Self::ReadyToRestart { version } => Some(if jcode_desktop_i18n::is_zh() {
                format!("{version} 已就绪 · 重启")
            } else {
                format!("{version} ready · restart")
            }),
        }
    }

    /// Whether this state is still in motion. Finished work stops animating so
    /// a permanently pulsing chip never becomes background noise.
    pub fn is_busy(&self) -> bool {
        matches!(self, Self::Checking | Self::Available { .. })
    }

    /// Restarting is the only action the user can usefully take from the chip.
    pub fn is_actionable(&self) -> bool {
        matches!(self, Self::ReadyToRestart { .. })
    }
}

fn state() -> &'static Mutex<UpdateState> {
    #[cfg(test)]
    return per_test_thread!(UpdateState, UpdateState::Idle);
    #[cfg(not(test))]
    {
        static STATE: OnceLock<Mutex<UpdateState>> = OnceLock::new();
        STATE.get_or_init(|| Mutex::new(UpdateState::Idle))
    }
}

/// The updater's current state, for the render path.
pub fn current() -> UpdateState {
    state()
        .lock()
        .map(|state| state.clone())
        .unwrap_or_default()
}

/// Record a new state. Used by the Objective-C delegate and by tests.
pub fn set(next: UpdateState) {
    if let Ok(mut state) = state().lock() {
        *state = next;
    }
    note_change();
}

/// Numeric mirror of [`UpdateState`], shared with `updater_bootstrap.m`.
/// Keep these values in sync with the `JcodeUpdate*` constants there.
pub const STATE_IDLE: u32 = 0;
pub const STATE_CHECKING: u32 = 1;
pub const STATE_AVAILABLE: u32 = 2;
pub const STATE_READY: u32 = 3;

/// Called by the macOS updater bootstrap whenever Sparkle changes state.
///
/// # Safety
/// `version` must be null or a valid NUL-terminated C string that stays valid
/// for the duration of the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn jcode_update_report(state: u32, version: *const c_char) {
    let version = if version.is_null() {
        String::new()
    } else {
        // SAFETY: the caller passes a non-null, NUL-terminated version string valid for this call, checked above for null.
        unsafe { CStr::from_ptr(version) }
            .to_string_lossy()
            .into_owned()
    };
    set(from_parts(state, version));
}

/// Translate the C-level report into the typed state. Split out so a test can
/// exercise the mapping without constructing C strings.
pub(crate) fn from_parts(state: u32, version: String) -> UpdateState {
    let version = if version.trim().is_empty() {
        crate::tr("a new version").to_owned()
    } else {
        version
    };
    match state {
        STATE_CHECKING => UpdateState::Checking,
        STATE_AVAILABLE => UpdateState::Available { version },
        STATE_READY => UpdateState::ReadyToRestart { version },
        _ => UpdateState::Idle,
    }
}

/// Entry point registered by the platform layer to relaunch into the staged
/// update. Stored as a raw pointer so this crate never links against Sparkle.
static CHECK_NOW: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());
static INSTALL_NOW: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());

/// Result of asking the platform updater to act now.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum UpdateRequest {
    Checking,
    AlreadyChecking,
    Downloading,
    Restarting,
    Unavailable,
}

/// Called by the macOS updater bootstrap once Sparkle is live.
///
/// # Safety
/// Both arguments must be valid `extern "C" fn()` pointers that stay valid for
/// the lifetime of the process.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn jcode_update_register_actions(
    check_now: extern "C" fn(),
    install_now: extern "C" fn(),
) {
    CHECK_NOW.store(check_now as *mut c_void, Ordering::Release);
    INSTALL_NOW.store(install_now as *mut c_void, Ordering::Release);
}

fn call_action(action: &AtomicPtr<c_void>) -> bool {
    let pointer = action.load(Ordering::Acquire);
    if pointer.is_null() {
        return false;
    }
    // Safety: only `jcode_update_register_actions` stores these pointers, and
    // it requires `extern "C" fn()` values valid for the process lifetime.
    let action: extern "C" fn() = unsafe { std::mem::transmute(pointer) };
    action();
    true
}

/// Check for an update, continue an active download, or install a staged build.
/// This is the single entry point used by `/update`.
pub fn request_now() -> UpdateRequest {
    // Claim the request before calling the platform. Callbacks may complete
    // synchronously, so setting Checking afterwards loses their final result.
    let previous = {
        let mut state = state().lock().unwrap_or_else(|error| error.into_inner());
        match &*state {
            UpdateState::Checking => {
                // 后台/手动检查进行中又收到点击：标记 pending，不丢弃用户点击。
                #[cfg(not(test))]
                if packaged::supported() {
                    packaged::note_pending_manual_request();
                }
                return UpdateRequest::AlreadyChecking;
            }
            UpdateState::Available { .. } => return UpdateRequest::Downloading,
            UpdateState::ReadyToRestart { .. } => {
                drop(state);
                return if install_now() {
                    UpdateRequest::Restarting
                } else {
                    UpdateRequest::Unavailable
                };
            }
            _ => std::mem::replace(&mut *state, UpdateState::Checking),
        }
    };
    if call_action(&CHECK_NOW) {
        return UpdateRequest::Checking;
    }
    #[cfg(all(target_os = "linux", not(test)))]
    if linux::is_source_checkout() {
        let _ = previous;
        linux::start();
        return UpdateRequest::Checking;
    }
    #[cfg(not(test))]
    if packaged::supported() {
        let _ = previous;
        packaged::start();
        return UpdateRequest::Checking;
    }
    set(previous);
    UpdateRequest::Unavailable
}

/// Ask the platform updater to install the staged build and relaunch.
/// Returns whether an installer was actually available to call.
pub fn install_now() -> bool {
    call_action(&INSTALL_NOW) || (!cfg!(test) && packaged::install_now())
}

// ---------------------------------------------------------------------------
// Jcode 内核独立更新（第二通道；绝不调用上游 `jcode update`）
// ---------------------------------------------------------------------------

/// 内核更新状态（与 OiiO 桌面更新 `UpdateState` 独立）。
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub enum KernelUpdateStatus {
    #[default]
    Idle,
    Checking,
    UpToDate,
    Available,
    Downloading,
    Applied,
    ReadyToRestart,
    Failed(String),
}

/// 内核本地/远端版本快照，供设置页渲染第二组版本与按钮。
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct KernelUpdateSnapshot {
    pub local_version: String,
    pub local_commit: String,
    pub remote_version: String,
    pub remote_commit: String,
    pub remote_tag_name: String,
    pub status: KernelUpdateStatus,
}

struct KernelShared {
    snapshot: KernelUpdateSnapshot,
    local_detected: bool,
    detecting_local: bool,
    checking: bool,
    downloading: bool,
}

impl Default for KernelShared {
    fn default() -> Self {
        Self {
            snapshot: KernelUpdateSnapshot::default(),
            local_detected: false,
            detecting_local: false,
            checking: false,
            downloading: false,
        }
    }
}

fn kernel_shared() -> &'static Mutex<KernelShared> {
    #[cfg(test)]
    return per_test_thread!(KernelShared, KernelShared::default());
    #[cfg(not(test))]
    {
        static SHARED: OnceLock<Mutex<KernelShared>> = OnceLock::new();
        SHARED.get_or_init(|| Mutex::new(KernelShared::default()))
    }
}

fn with_kernel_shared<T>(f: impl FnOnce(&mut KernelShared) -> T) -> T {
    let mut shared = kernel_shared()
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    f(&mut shared)
}

/// 当前内核更新快照（本地版本/commit、远端版本/commit/tag 与状态）。
pub fn kernel_update_snapshot() -> KernelUpdateSnapshot {
    with_kernel_shared(|shared| shared.snapshot.clone())
}

/// 内核探测/检查/下载是否正在进行（UI 可据此禁用按钮）。
pub fn kernel_update_busy() -> bool {
    with_kernel_shared(|s| s.detecting_local || s.checking || s.downloading)
}

fn set_kernel_local(local: &jcode_desktop_updater::LocalKernelVersion) {
    with_kernel_shared(|shared| {
        shared.local_detected = true;
        if !local.version.is_empty() {
            shared.snapshot.local_version = local.version.clone();
        }
        if !local.commit.is_empty() {
            shared.snapshot.local_commit = local.commit.clone();
        }
    });
}

fn set_kernel_remote(remote: &jcode_desktop_updater::KernelReleaseInfo) {
    with_kernel_shared(|shared| {
        shared.snapshot.remote_version = remote.version.clone();
        shared.snapshot.remote_commit = remote.commit.clone();
        shared.snapshot.remote_tag_name = remote.tag_name.clone();
    });
}

fn finish_kernel(status: KernelUpdateStatus) {
    with_kernel_shared(|shared| {
        shared.detecting_local = false;
        shared.checking = false;
        shared.downloading = false;
        shared.snapshot.status = status;
    });
}

/// 内核失败的温和短句原因（限流/网络/不可写/校验等分类）。
pub fn gentle_kernel_failure_message(detail: &str) -> String {
    packaged::gentle_failure_reason(detail)
}

fn spawn_kernel_worker(name: &str, work: impl FnOnce() + Send + 'static) {
    if let Err(error) = std::thread::Builder::new().name(name.into()).spawn(work) {
        finish_kernel(KernelUpdateStatus::Failed(format!(
            "无法启动内核更新程序：{error}"
        )));
    }
}

/// 首次需要时在后台探测本地内核版本（清单优先，其次 `jcode --version`）。
/// `notify` 在调用线程同步回调一次以便调用方（UI）安排重绘；后台线程
/// 完成后仅更新快照，渲染路径读取 `kernel_update_snapshot()`。
pub fn ensure_local_kernel_detected(notify: &mut dyn FnMut()) {
    let should_spawn = with_kernel_shared(|shared| {
        if shared.local_detected || shared.detecting_local {
            return false;
        }
        shared.detecting_local = true;
        if shared.snapshot.status == KernelUpdateStatus::Idle {
            shared.snapshot.status = KernelUpdateStatus::Checking;
        }
        true
    });
    if !should_spawn {
        return;
    }
    notify();
    spawn_kernel_worker("desktop-kernel-detect", || {
        if let Some(local) = jcode_desktop_updater::detect_local_kernel_version() {
            set_kernel_local(&local);
        }
        with_kernel_shared(|shared| {
            shared.detecting_local = false;
            shared.local_detected = true;
            if shared.snapshot.status == KernelUpdateStatus::Checking
                && !shared.checking
                && !shared.downloading
            {
                shared.snapshot.status = KernelUpdateStatus::Idle;
            }
        });
    });
}

/// 只检查远端内核元数据并填充快照（不下载）：状态 `Checking` ->
/// `Available` / `UpToDate` / `Failed(原因)`。
pub fn check_kernel_update_now(notify: &mut dyn FnMut()) {
    let should_spawn = with_kernel_shared(|shared| {
        if shared.checking || shared.downloading {
            return false;
        }
        shared.checking = true;
        shared.snapshot.status = KernelUpdateStatus::Checking;
        true
    });
    if !should_spawn {
        return;
    }
    notify();
    spawn_kernel_worker("desktop-kernel-check", || {
        let local = jcode_desktop_updater::detect_local_kernel_version()
            .unwrap_or_default();
        set_kernel_local(&local);
        match jcode_desktop_updater::fetch_latest_kernel() {
            Ok(remote) => {
                let available = jcode_desktop_updater::is_kernel_update_available(&local, &remote);
                set_kernel_remote(&remote);
                finish_kernel(if available {
                    KernelUpdateStatus::Available
                } else {
                    KernelUpdateStatus::UpToDate
                });
            }
            Err(error) => finish_kernel(KernelUpdateStatus::Failed(
                gentle_kernel_failure_message(&format!("{error:#}")),
            )),
        }
    });
}

/// 检查并（有新版时）下载、校验、应用内核更新：状态 `Downloading` ->
/// `Applied`（原地替换）/ `ReadyToRestart`（被锁暂存，重启后切换）/
/// `UpToDate` / `Failed(原因)`。
pub fn check_and_apply_kernel_update(notify: &mut dyn FnMut()) {
    let should_spawn = with_kernel_shared(|shared| {
        if shared.checking || shared.downloading || shared.detecting_local {
            return false;
        }
        shared.checking = true;
        shared.downloading = true;
        shared.snapshot.status = KernelUpdateStatus::Downloading;
        true
    });
    if !should_spawn {
        return;
    }
    notify();
    spawn_kernel_worker("desktop-kernel-update", || {
        let local = jcode_desktop_updater::detect_local_kernel_version()
            .unwrap_or_default();
        set_kernel_local(&local);
        let remote = match jcode_desktop_updater::fetch_latest_kernel() {
            Ok(remote) => remote,
            Err(error) => {
                finish_kernel(KernelUpdateStatus::Failed(
                    gentle_kernel_failure_message(&format!("{error:#}")),
                ));
                return;
            }
        };
        set_kernel_remote(&remote);
        if !jcode_desktop_updater::is_kernel_update_available(&local, &remote) {
            finish_kernel(KernelUpdateStatus::UpToDate);
            return;
        }
        match jcode_desktop_updater::download_and_apply_kernel_update() {
            Ok(jcode_desktop_updater::KernelApplyOutcome::UpToDate) => {
                finish_kernel(KernelUpdateStatus::UpToDate);
            }
            Ok(jcode_desktop_updater::KernelApplyOutcome::Applied {
                version,
                commit,
            }) => {
                with_kernel_shared(|shared| {
                    if !version.is_empty() {
                        shared.snapshot.remote_version = version;
                    }
                    if !commit.is_empty() {
                        shared.snapshot.remote_commit = commit;
                    }
                });
                if let Some(fresh) = jcode_desktop_updater::detect_local_kernel_version() {
                    set_kernel_local(&fresh);
                }
                finish_kernel(KernelUpdateStatus::Applied);
            }
            Ok(jcode_desktop_updater::KernelApplyOutcome::StagedForRestart {
                version,
                commit,
                ..
            }) => {
                with_kernel_shared(|shared| {
                    if !version.is_empty() {
                        shared.snapshot.remote_version = version;
                    }
                    if !commit.is_empty() {
                        shared.snapshot.remote_commit = commit;
                    }
                });
                finish_kernel(KernelUpdateStatus::ReadyToRestart);
            }
            Err(error) => finish_kernel(KernelUpdateStatus::Failed(
                gentle_kernel_failure_message(&format!("{error:#}")),
            )),
        }
    });
}

#[cfg(test)]
pub(crate) fn clear_test_actions() {
    CHECK_NOW.store(std::ptr::null_mut(), Ordering::Release);
    INSTALL_NOW.store(std::ptr::null_mut(), Ordering::Release);
    set(UpdateState::Idle);
    *feedback().lock().unwrap_or_else(|error| error.into_inner()) = Feedback::default();
}

#[cfg(test)]
pub(crate) fn test_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::new(());
    LOCK.lock().unwrap_or_else(|error| error.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn release_comparison_respects_numeric_beta_and_stable_precedence() {
        for (running, latest, newer) in [
            ("0.1.0-beta.9", "0.1.0-beta.10", true),
            ("0.1.0-beta.10", "0.1.0-beta.9", false),
            ("0.1.0-beta.10", "0.1.0-beta.10", false),
            ("0.1.0-beta.99", "0.1.0", true),
            ("0.1.0", "0.1.0-beta.99", false),
            ("0.1.0+local", "0.1.0", false),
            ("0.2.0", "0.1.0", false),
            ("0.3.0-dev.9", "0.3.0-dev.10", true),
            ("0.3.0-dev.10", "0.3.0", true),
            ("0.3.0-dev.10", "0.2.1", false),
            // oiio `-cn.` releases order numerically within the prerelease.
            ("0.8.3-cn.24", "0.8.3-cn.25", true),
            ("0.8.3-cn.25", "0.8.3-cn.24", false),
            ("0.8.3-cn.25", "0.8.3-cn.25", false),
            ("0.8.3-cn.25", "0.8.3-cn.100", true),
            ("0.8.3-cn.100", "0.8.3-cn.25", false),
            ("0.8.3-cn.100", "0.8.4-cn.1", true),
            ("0.8.4-cn.1", "0.8.3-cn.100", false),
            ("0.8.3-cn.24", "0.8.3", false),
            ("0.8.3", "0.8.3-cn.24", false),
        ] {
            let status = compare_release(running, semver::Version::parse(latest).unwrap()).unwrap();
            assert_eq!(
                matches!(status, ReleaseStatus::Newer { .. }),
                newer,
                "{running} versus {latest}"
            );
        }
        assert!(compare_release("not a version", semver::Version::new(1, 0, 0)).is_err());
    }

    #[test]
    fn cn_builds_are_updatable_unless_updates_are_explicitly_disabled() {
        // Packaged OiiO `-cn.` releases must not be short-circuited out of
        // release checks or the packaged self-updater.
        for version in ["0.8.3-cn.24", "0.8.3-cn.25", "0.8.3-cn.100", "0.8.4-cn.1"] {
            assert!(
                !custom_build_for(version, false),
                "{version} without a disable env var must stay updatable"
            );
            assert!(
                custom_build_for(version, true),
                "{version} with a disable env var must be non-updatable"
            );
        }
        assert!(!custom_build_for("0.8.3", false));
        assert!(custom_build_for("0.8.3", true));
    }

    #[test]
    fn source_binary_names_cover_oiio_and_jcode_desktop_case_insensitively() {
        for name in [
            "jcode-desktop",
            "jcode-desktop.exe",
            "JCODE-DESKTOP.EXE",
            "oiio",
            "oiio.exe",
            "OiiO.exe",
            "OIIO",
        ] {
            assert!(
                is_source_binary_name(std::ffi::OsStr::new(name)),
                "{name} launched from target/ must read as a source build"
            );
        }
        for name in ["jcode-desktop-ui", "oiio-desktop", "other.exe", "", "oiio.exe.bak"] {
            assert!(
                !is_source_binary_name(std::ffi::OsStr::new(name)),
                "{name} must not read as a source desktop binary"
            );
        }
    }

    #[test]
    fn release_status_is_independent_and_render_checks_do_not_repeat_or_install() {
        let _guard = test_lock();
        static CALLED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        extern "C" fn unexpected() {
            CALLED.store(true, Ordering::Release);
        }
        // SAFETY: the arguments are valid extern "C" callbacks or a NUL-terminated string (or null) that outlive the call, as the export requires.
        unsafe { jcode_update_register_actions(unexpected, unexpected) };
        set(UpdateState::Idle);
        for status in [
            ReleaseStatus::Checking,
            ReleaseStatus::Current {
                latest: "0.1.0".into(),
            },
            ReleaseStatus::Newer {
                version: "0.2.0".into(),
            },
            ReleaseStatus::Error {
                message: "offline".into(),
            },
            ReleaseStatus::Source,
        ] {
            set_release_status(status.clone());
            ensure_release_check();
            ensure_release_check();
            assert_eq!(release_status(), status);
            assert_eq!(current(), UpdateState::Idle);
        }
        assert!(
            !CALLED.load(Ordering::Acquire),
            "release check invoked an updater action"
        );
        clear_test_actions();
        set_release_status(ReleaseStatus::Unknown);
    }

    #[test]
    fn offline_release_fixtures_cover_all_visible_states() {
        assert!(matches!(
            fixture_release_status("current"),
            ReleaseStatus::Current { .. }
        ));
        assert!(matches!(
            fixture_release_status("newer"),
            ReleaseStatus::Newer { .. }
        ));
        assert!(matches!(
            fixture_release_status("error"),
            ReleaseStatus::Error { .. }
        ));
        assert_eq!(fixture_release_status("checking"), ReleaseStatus::Checking);
        assert_eq!(fixture_release_status("source"), ReleaseStatus::Source);
    }

    #[test]
    fn synchronous_check_completion_is_not_overwritten() {
        let _guard = test_lock();
        extern "C" fn complete() {
            set(UpdateState::Finished {
                message: "Already current".into(),
            });
        }
        // SAFETY: the arguments are valid extern "C" callbacks or a NUL-terminated string (or null) that outlive the call, as the export requires.
        unsafe { jcode_update_register_actions(complete, complete) };
        set(UpdateState::Idle);
        assert_eq!(request_now(), UpdateRequest::Checking);
        assert!(matches!(current(), UpdateState::Finished { .. }));
        CHECK_NOW.store(std::ptr::null_mut(), Ordering::Release);
        INSTALL_NOW.store(std::ptr::null_mut(), Ordering::Release);
        set(UpdateState::Idle);
    }

    #[test]
    fn terminal_linux_states_are_visible_and_not_actionable() {
        for state in [
            UpdateState::Finished {
                message: "Restart when ready".into(),
            },
            UpdateState::Failed {
                message: "Network unavailable".into(),
            },
        ] {
            assert!(state.label().is_some());
            assert!(!state.is_busy());
            assert!(!state.is_actionable());
        }
    }

    #[test]
    fn a_quiet_updater_paints_nothing() {
        assert_eq!(UpdateState::Idle.label(), None);
        assert!(!UpdateState::Idle.is_busy());
        assert!(!UpdateState::Idle.is_actionable());
    }

    #[test]
    fn each_working_state_explains_itself_and_animates() {
        let checking = UpdateState::Checking;
        assert_eq!(checking.label().as_deref(), Some("checking for updates"));
        assert!(checking.is_busy());

        let available = UpdateState::Available {
            version: "0.1.0-beta.15".to_owned(),
        };
        assert_eq!(
            available.label().as_deref(),
            Some("downloading 0.1.0-beta.15")
        );
        assert!(available.is_busy());
        assert!(!available.is_actionable());
    }

    #[test]
    fn a_staged_update_stops_animating_and_offers_the_restart() {
        let ready = UpdateState::ReadyToRestart {
            version: "0.1.0-beta.15".to_owned(),
        };
        assert_eq!(
            ready.label().as_deref(),
            Some("0.1.0-beta.15 ready · restart")
        );
        assert!(!ready.is_busy(), "a finished download should stop pulsing");
        assert!(ready.is_actionable());
    }

    #[test]
    fn the_c_report_maps_onto_the_typed_state() {
        assert_eq!(from_parts(STATE_IDLE, String::new()), UpdateState::Idle);
        assert_eq!(
            from_parts(STATE_CHECKING, String::new()),
            UpdateState::Checking
        );
        assert_eq!(
            from_parts(STATE_AVAILABLE, "0.1.0-beta.15".to_owned()),
            UpdateState::Available {
                version: "0.1.0-beta.15".to_owned()
            }
        );
        assert_eq!(
            from_parts(STATE_READY, "0.1.0-beta.15".to_owned()),
            UpdateState::ReadyToRestart {
                version: "0.1.0-beta.15".to_owned()
            }
        );
    }

    #[test]
    fn a_version_less_report_still_reads_as_a_sentence() {
        // Sparkle can omit a display version string. The chip must not render
        // "downloading " with a dangling space.
        assert_eq!(
            from_parts(STATE_AVAILABLE, "   ".to_owned())
                .label()
                .as_deref(),
            Some("downloading a new version")
        );
    }

    #[test]
    fn reporting_through_the_c_abi_updates_what_the_ui_reads() {
        let _guard = test_lock();
        let version = std::ffi::CString::new("0.1.0-beta.15").unwrap();
        // SAFETY: the arguments are valid extern "C" callbacks or a NUL-terminated string (or null) that outlive the call, as the export requires.
        unsafe { jcode_update_report(STATE_READY, version.as_ptr()) };
        assert_eq!(
            current(),
            UpdateState::ReadyToRestart {
                version: "0.1.0-beta.15".to_owned()
            }
        );
        // SAFETY: the arguments are valid extern "C" callbacks or a NUL-terminated string (or null) that outlive the call, as the export requires.
        unsafe { jcode_update_report(STATE_IDLE, std::ptr::null()) };
        assert_eq!(current(), UpdateState::Idle);
    }

    #[test]
    fn a_registered_installer_is_invoked_and_reported() {
        let _guard = test_lock();
        // Source builds and tests have no Sparkle framework, so the chip must
        // report "nothing to run" rather than crashing. Once the platform
        // registers an entry point, clicking must actually reach it.
        static CALLED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        extern "C" fn install() {
            CALLED.store(true, Ordering::Release);
        }

        assert!(
            INSTALL_NOW.load(Ordering::Acquire).is_null(),
            "no updater should be registered in a source build"
        );
        assert!(!install_now(), "an unregistered installer cannot run");

        // SAFETY: the arguments are valid extern "C" callbacks or a NUL-terminated string (or null) that outlive the call, as the export requires.
        unsafe { jcode_update_register_actions(install, install) };
        assert!(install_now(), "a registered installer should run");
        assert!(CALLED.load(Ordering::Acquire));

        INSTALL_NOW.store(std::ptr::null_mut(), Ordering::Release);
        CHECK_NOW.store(std::ptr::null_mut(), Ordering::Release);
    }

    #[test]
    fn update_request_checks_when_idle_and_installs_when_ready() {
        let _guard = test_lock();
        static CALLS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        extern "C" fn action() {
            CALLS.fetch_add(1, Ordering::AcqRel);
        }

        // SAFETY: the arguments are valid extern "C" callbacks or a NUL-terminated string (or null) that outlive the call, as the export requires.
        unsafe { jcode_update_register_actions(action, action) };
        set(UpdateState::Idle);
        assert_eq!(request_now(), UpdateRequest::Checking);
        assert_eq!(current(), UpdateState::Checking);
        assert_eq!(request_now(), UpdateRequest::AlreadyChecking);

        set(UpdateState::ReadyToRestart {
            version: "0.1.0-beta.16".to_owned(),
        });
        assert_eq!(request_now(), UpdateRequest::Restarting);
        assert_eq!(CALLS.load(Ordering::Acquire), 2);

        INSTALL_NOW.store(std::ptr::null_mut(), Ordering::Release);
        CHECK_NOW.store(std::ptr::null_mut(), Ordering::Release);
        set(UpdateState::Idle);
    }

    #[test]
    fn release_status_ttl_expires_terminal_results_and_rechecks() {
        let _guard = test_lock();
        set_release_status(ReleaseStatus::Current {
            latest: "9.9.9".into(),
        });
        assert!(!release_status_is_stale());
        let backdated = std::time::Instant::now()
            .checked_sub(RELEASE_STATUS_TTL + std::time::Duration::from_secs(60));
        let Some(backdated) = backdated else {
            return;
        };
        *release_checked_at()
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(backdated);
        assert!(release_status_is_stale());
        // 过期后 ensure 应触发重查（测试构建重置为 Source）。
        ensure_release_check();
        assert_eq!(release_status(), ReleaseStatus::Source);
        set_release_status(ReleaseStatus::Unknown);
    }

    #[test]
    fn kernel_snapshot_defaults_fill_and_failure_is_gentle() {
        let _guard = test_lock();
        let snapshot = kernel_update_snapshot();
        assert_eq!(snapshot.status, KernelUpdateStatus::Idle);
        assert!(snapshot.local_version.is_empty());
        assert!(snapshot.remote_tag_name.is_empty());
        let mut notified = 0u32;
        ensure_local_kernel_detected(&mut || notified += 1);
        assert_eq!(notified, 1);
        // 探测中/已探测时不重复启动、不重复通知。
        ensure_local_kernel_detected(&mut || notified += 1);
        assert_eq!(notified, 1);
        set_kernel_remote(&jcode_desktop_updater::KernelReleaseInfo {
            tag_name: "desktop-v0.8.3-cn.28".into(),
            oiio_version: "0.8.3-cn.28".into(),
            version: "0.8.3".into(),
            commit: "abc1234".into(),
            protocol_version: "1".into(),
            asset_name: "jcode-kernel-windows-x86_64-0.8.3-cn.28.zip".into(),
            download_url: "https://example.invalid/jcode.zip".into(),
            sha256: "0".repeat(64),
            size: 1,
        });
        let snapshot = kernel_update_snapshot();
        assert_eq!(snapshot.remote_tag_name, "desktop-v0.8.3-cn.28");
        assert_eq!(snapshot.remote_commit, "abc1234");
        finish_kernel(KernelUpdateStatus::Failed(
            gentle_kernel_failure_message("HTTP 429 rate limited"),
        ));
        match kernel_update_snapshot().status {
            KernelUpdateStatus::Failed(message) => assert!(message.contains("限流")),
            other => panic!("expected Failed, got {other:?}"),
        }
        // 清理本测试线程内核态，避免影响同线程后续用例。
        *kernel_shared()
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = KernelShared::default();
        set(UpdateState::Idle);
    }
}
