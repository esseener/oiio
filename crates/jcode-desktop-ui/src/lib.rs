//! OiiO: a spatial, niri-inspired canvas of Jcode sessions, powered by the Jcode core.

mod ack;
mod applet_host;
mod applet_runtime;
mod applet_surface;
mod applet_view;
mod application_menu;
pub(crate) mod ask_card;
mod build_info;
mod bundled_applets;
mod changelog;
mod clipboard_image;
mod commands;
mod diff_block;
mod diff_review_content;
mod diff_view;
mod effort;
mod example_prompts;
mod fps_counter;
mod html_preview;
mod inline_image;
mod input;
mod live_profile;
mod markdown;
mod markdown_inline_code;
pub mod memory;
mod native_mermaid;
#[cfg(test)]
mod native_mermaid_integration_tests;
mod panel;
mod pdf_viewer;
mod performance;
mod persisted_history;
mod preview_control;
pub mod preview_state;
mod publish;
mod restart_spawn;
mod resume_content_search;
mod sound_events;
mod sounds;
mod taskbar;
mod terminal;
#[cfg(test)]
mod test_input;
mod tool_icon;
mod ui_actions;
pub mod update_entry;
mod update_notes;
mod updates;
mod window_caption;
mod window_shortcuts;
mod workspace;

// The GPUI-free harness bridge and its transports live in their own crate so
// edits there do not recompile this one. Re-exported under their old paths.
pub(crate) use jcode_desktop_harness::{
    accounts, harness, managed_cloud, platform, remote_targets,
};
// GPUI-free models (diff previews, learning coach, Todoist, PDF rendering).
pub use jcode_desktop_model::todoist;
pub(crate) use jcode_desktop_model::{
    diff, diff_model, friendly_error, learning, pdf_render, platform_dirs,
};
// The shared UI foundation every view uses, in its own crate so feature view
// crates can depend on it without the whole UI.
pub(crate) use jcode_desktop_ui_core::{
    animation_clock, config, image_cache, prompt_background, pulse_text, render_stats, scrollbar,
    text_selection, theme, transition, ui_scale, wallpaper,
};
// Feature leaves with no Panel/Workspace involvement, in their own crates.
pub use jcode_desktop_accounts_ui::login_input;
// Zero-allocation translation helpers for UI view modules.
pub(crate) use jcode_desktop_i18n::{tr, tr_owned, tr_str};
#[cfg(target_os = "linux")]
pub(crate) use jcode_desktop_voice::global_voice_input;
pub(crate) use jcode_desktop_voice::{global_voice_overlay, global_voice_session};

use gpui::{App, Window};

/// Advertise this generation's display version through the harness crate,
/// which has no access to the UI build script's metadata.
pub(crate) fn init_harness() {
    jcode_desktop_harness::set_client_version(build_info::VERSION);
}

pub const APP_ID: &str = "oiio.desktop";

/// Full-color OiiO brand mark decoded from the bundled transparent PNG.
/// `gpui::svg()` renders through an alpha mask tinted by text color, which
/// would erase the gold material; image sources keep the original colors.
pub(crate) fn app_logo_source() -> gpui::ImageSource {
    static LOGO: std::sync::OnceLock<std::sync::Arc<gpui::Image>> =
        std::sync::OnceLock::new();
    let image = LOGO.get_or_init(|| {
        crate::image_cache::encoded(
            gpui::ImageFormat::Png,
            include_bytes!("../../../assets/app-icon/icon-256.png").to_vec(),
        )
    });
    crate::image_cache::source(image.clone())
}

/// `jcode-desktop --restart-all-worker`: the detached process behind
/// `/restart-all`. Returns `None` for every other launch.
pub fn run_restart_worker_if_requested() -> Option<i32> {
    let args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    if !args
        .iter()
        .any(|arg| arg == workspace::restart::WORKER_FLAG)
    {
        return None;
    }
    init_harness();
    Some(workspace::restart::run_worker(args))
}

/// The linked Desktop build, available without initializing GPUI or a window.
pub fn build_version() -> String {
    format!("{} ({})", build_info::version(), build_info::revision())
}

use workspace::{Quit, Workspace};

// GPUI appends bindings to an app-global vector. Opening another window must
// not append the same bindings again. A newly loaded UI image still gets to
// register its updated bindings in the existing host.
#[derive(Default)]
struct BindingInstallation {
    workspace: usize,
    composer: usize,
}
impl gpui::Global for BindingInstallation {}
fn install_bindings(cx: &mut App, workspace: bool) -> bool {
    static GENERATION: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);
    let generation = std::ptr::addr_of!(GENERATION) as usize;
    let installed = cx.default_global::<BindingInstallation>();
    let slot = if workspace {
        &mut installed.workspace
    } else {
        &mut installed.composer
    };
    std::mem::replace(slot, generation) != generation
}

#[cfg(test)]
#[gpui::test]
fn opening_more_windows_does_not_grow_the_app_keymap(cx: &mut gpui::TestAppContext) {
    cx.update(|cx| {
        bind_workspace_keys(cx);
        input::bind_keys(cx);
        application_menu::init(cx);
        let count = cx.key_bindings().borrow().bindings().len();
        assert!(count > 0);
        for _ in 0..32 {
            bind_workspace_keys(cx);
            input::bind_keys(cx);
            application_menu::init(cx);
        }
        assert_eq!(cx.key_bindings().borrow().bindings().len(), count);
    });
}

/// The workspace keymap. Extracted so tests can dispatch through exactly the
/// bindings the user presses, rather than a second copy that could drift.
///
/// Window shortcuts are installed from the single source of truth in
/// `window_shortcuts` (honoring `[desktop.keybindings]` overrides). Terminal
/// and panel-local bindings are not window shortcuts and stay untouched.
pub fn bind_workspace_keys(cx: &mut App) {
    if !install_bindings(cx, true) {
        return;
    }
    let config = config::load_keybindings();
    window_shortcuts::install_window_shortcuts(cx, &config);
    terminal::bind_keys(cx);
    panel::shortcuts::bind_keys(cx);
}

/// Re-assert sub-context component keys after window shortcut (re)binding so
/// their binding index always outranks global window bindings. Never clears
/// the whole keymap (host Ctrl+R/F6 bindings in main.rs must survive).
pub(crate) fn reassert_component_keys(cx: &mut App) {
    terminal::bind_keys(cx);
    panel::shortcuts::bind_keys(cx);
    input::bind_component_keys(cx);
}

/// Host-installed callbacks for live-updating and suspending the global
/// show/hide window shortcut without restarting the app.
pub struct GlobalHotkeyHostBridge {
    /// Apply a new global toggle-window hotkey spec (`None` = platform default,
    /// `Some("")` = explicitly disabled, `Some("ctrl-alt-o")` = custom chord).
    /// Returns `Ok(())` on success or a human-readable error message on failure.
    pub update_toggle_window_hotkey: std::rc::Rc<dyn Fn(Option<&str>) -> Result<(), String>>,
    /// Temporarily suspend or resume reacting to the global toggle-window hotkey
    /// (used while recording a new shortcut in Settings).
    pub set_toggle_window_hotkey_suspended: std::rc::Rc<dyn Fn(bool)>,
}

impl gpui::Global for GlobalHotkeyHostBridge {}

/// Ask the host to live-update the global show/hide window hotkey.
/// Returns `Ok(())` in tests or environments where no host bridge is installed.
pub fn update_global_toggle_window_hotkey(
    cx: &gpui::App,
    spec: Option<&str>,
) -> Result<(), String> {
    match cx.try_global::<GlobalHotkeyHostBridge>() {
        Some(bridge) => (bridge.update_toggle_window_hotkey)(spec),
        None => Ok(()),
    }
}

/// Temporarily suspend or resume the global show/hide window hotkey while
/// recording a new binding.
pub fn set_global_toggle_window_hotkey_suspended(cx: &gpui::App, suspended: bool) {
    if let Some(bridge) = cx.try_global::<GlobalHotkeyHostBridge>() {
        (bridge.set_toggle_window_hotkey_suspended)(suspended);
    }
}

/// Re-apply window shortcuts from the persisted config without touching
/// host bindings (Ctrl+R/F6) or non-window bindings. Called after the user
/// edits a shortcut in Settings so the change takes effect immediately.
pub fn rebind_workspace_keys(cx: &mut App) {
    window_shortcuts::rebind_workspace_keys(cx);
}

use jcode_desktop_api::{
    ACTIVATE_FAILED, ACTIVATE_OK, ACTIVATE_STATE_INCOMPATIBLE, HostApi, HostHandle, PluginApi,
    STATE_SCHEMA_VERSION,
};
use std::{
    ffi::c_void,
    panic::{AssertUnwindSafe, catch_unwind},
};

unsafe extern "C-unwind" fn activate(
    window: *mut c_void,
    app: *mut c_void,
    host: *const HostApi,
    snapshot: *const u8,
    snapshot_len: usize,
    snapshot_schema: u32,
) -> i32 {
    if window.is_null()
        || app.is_null()
        || host.is_null()
        || (snapshot_len != 0 && snapshot.is_null())
    {
        return ACTIVATE_FAILED;
    }
    if snapshot_schema != 0 && snapshot_schema != STATE_SCHEMA_VERSION {
        return ACTIVATE_STATE_INCOMPATIBLE;
    }
    // SAFETY: the host passes a pointer to its HostApi table that stays valid for this call, as required by the plugin ABI.
    let Some(host) = (unsafe { HostHandle::new(host) }) else {
        return ACTIVATE_FAILED;
    };
    // GPUI is statically linked into both host and plugin. Without joining the
    // host's TLS context, plugin elements accumulate in an uncleared fallback
    // arena instead of the App arena reclaimed after the complete frame.
    // The versioned API is checked before this point, and the host retains all
    // generations so allocation destructors and these accessors stay callable.
    // SAFETY: the caller upholds ElementArenaContext::install requirements (same GPUI build, UI thread), as documented on this function.
    unsafe { host.install_element_arena_context() };
    init_harness();
    let mut restored_path = None;
    let snapshot = if snapshot_len == 0 {
        // A `/restart-all` relaunch names its own saved window state.
        let restart = {
            // SAFETY: the host passes exclusive pointers to its live Window and App for the duration of this callback, per the plugin ABI.
            let window = unsafe { &*window.cast::<Window>() };
            // SAFETY: the host passes exclusive pointers to its live Window and App for the duration of this callback, per the plugin ABI.
            let app = unsafe { &*app.cast::<App>() };
            workspace::restart::read_restore_state(window, app)
        };
        restart
            .map(|(snapshot, path)| {
                restored_path = Some(path);
                snapshot
            })
            .or_else(workspace::recovery::load)
    } else {
        // SAFETY: the caller passes a pointer/length pair describing a readable buffer that stays alive for this call (ABI contract; null only with length 0 is handled by the caller).
        let bytes = unsafe { std::slice::from_raw_parts(snapshot, snapshot_len) };
        match workspace::WorkspaceSnapshot::decode(bytes) {
            Ok(snapshot) => Some(snapshot),
            Err(error) => {
                eprintln!("refusing invalid workspace snapshot: {error:#}");
                return ACTIVATE_FAILED;
            }
        }
    };

    let restored_workspace = snapshot.is_some();
    let activated = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: the host passes exclusive pointers to its live Window and App for the duration of this callback, per the plugin ABI.
        let window = unsafe { &mut *window.cast::<Window>() };
        // SAFETY: the host passes exclusive pointers to its live Window and App for the duration of this callback, per the plugin ABI.
        let app = unsafe { &mut *app.cast::<App>() };
        // App globals survive hot reload. Reapply the saved sound preference so
        // a persisted mute cannot be overridden by the previous UI generation.
        sounds::set_enabled(config::get().sounds.enabled, app);
        // Retrofit already-running hosts on reload. New hosts set the ID in
        // WindowOptions before mapping. Updating WM_CLASS during initial X11
        // setup can disrupt the first paint, so defer until the next frame.
        window.on_next_frame(|window, _| window.set_app_id(APP_ID));
        bind_workspace_keys(app);
        app.on_action(|_: &Quit, cx| {
            // A shared single-panel host owns other people's windows. Quit
            // closes this one; the process exits after its last window.
            if jcode_desktop_api::WindowLaunches::shared(cx) {
                if let Some(window) = cx.active_window() {
                    cx.defer(move |cx| {
                        let _ = window.update(cx, |_, window, _| window.remove_window());
                    });
                    return;
                }
            }
            cx.quit()
        });
        let workspace =
            window.replace_root(app, |window, cx| Workspace::new(window, cx, host, snapshot));
        workspace.update(app, |workspace, cx| {
            workspace.restore_focus(window, cx);
            let fixture = harness::screenshot_mode();
            let changelog_enabled = jcode_desktop_api::LaunchMode::from_args(std::env::args_os())
                != jcode_desktop_api::LaunchMode::SinglePanel
                && (!fixture || std::env::var_os("JCODE_DESKTOP_SCREENSHOT_CHANGELOG").is_some());
            // Keep fresh desktop startups focused on a clean conversation instead
            // of splitting half the screen with an English changelog. Users can
            // open the changelog anytime from Settings or `/changelog`.
            let automatic_notes = cfg!(test) || fixture;
            if changelog_enabled && automatic_notes && changelog::should_open(snapshot_len != 0) {
                if restored_workspace {
                    // Restoring from disk or a hot reload must never move the user. Offer the notes
                    // beside the restored layout instead of jumping to them.
                    workspace.open_changelog_in_background(cx);
                } else {
                    workspace.open_changelog(&workspace::OpenChangelog, window, cx);
                }
            }
        });
        // Workspace construction installs composer bindings. Native Edit menu
        // key equivalents must be generated from that complete keymap.
        application_menu::init(app);
        workspace::recovery::install(&workspace, window, app);
        workspace::restart::install(&workspace, window, app);
        workspace::applets::install(&workspace, window, app);
        // The host activates explicit launches/reopens. A background startup
        // rebuild must not steal OS focus if the user switched applications.
    }));
    if activated.is_ok() {
        if let Some(path) = restored_path {
            if let Err(error) = std::fs::remove_file(&path) {
                eprintln!(
                    "could not consume restored workspace {}: {error}",
                    path.display()
                );
            }
        }
        ACTIVATE_OK
    } else {
        ACTIVATE_FAILED
    }
}

unsafe extern "C-unwind" fn snapshot(
    window: *mut c_void,
    app: *mut c_void,
    host: *const HostApi,
) -> i32 {
    if window.is_null() || app.is_null() || host.is_null() {
        return ACTIVATE_FAILED;
    }
    // SAFETY: the host passes a pointer to its HostApi table that stays valid for this call, as required by the plugin ABI.
    let Some(host) = (unsafe { HostHandle::new(host) }) else {
        return ACTIVATE_FAILED;
    };
    let captured = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: the host passes exclusive pointers to its live Window and App for the duration of this callback, per the plugin ABI.
        let window = unsafe { &mut *window.cast::<Window>() };
        // SAFETY: the host passes exclusive pointers to its live Window and App for the duration of this callback, per the plugin ABI.
        let app = unsafe { &mut *app.cast::<App>() };
        let Some(Some(workspace)) = window.root::<Workspace>() else {
            return false;
        };
        match workspace
            .read(app)
            .snapshot_for_reload(window, app)
            .and_then(|snapshot| snapshot.encode())
        {
            Ok(bytes) => host.store_snapshot(&bytes, STATE_SCHEMA_VERSION),
            Err(error) => {
                eprintln!("workspace snapshot failed: {error:#}");
                false
            }
        }
    }));
    if matches!(captured, Ok(true)) {
        ACTIVATE_OK
    } else {
        ACTIVATE_FAILED
    }
}

pub fn plugin_api() -> PluginApi {
    PluginApi::new(activate, snapshot)
}

#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn jcode_desktop_ui_plugin() -> PluginApi {
    plugin_api()
}

#[cfg(test)]
pub(crate) struct DisplayScaleTestGuard {
    _lock: std::sync::MutexGuard<'static, ()>,
    prev_scale: f32,
    prev_collapse: bool,
}

#[cfg(test)]
impl DisplayScaleTestGuard {
    pub(crate) fn lock() -> Self {
        static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let lock = LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let prev_scale = crate::config::text_scale();
        let prev_collapse = crate::config::display().collapse_process;
        crate::ui_scale::reset_wheel_accumulator();
        crate::ui_scale::clear_zoom_hud();
        Self {
            _lock: lock,
            prev_scale,
            prev_collapse,
        }
    }
}

#[cfg(test)]
impl Drop for DisplayScaleTestGuard {
    fn drop(&mut self) {
        if crate::config::display().collapse_process != self.prev_collapse {
            let _ = crate::config::set_display(
                "collapse_process",
                if self.prev_collapse { "on" } else { "off" },
            );
        }
        crate::config::set_text_scale_memory(self.prev_scale);
        crate::ui_scale::reset_wheel_accumulator();
        crate::ui_scale::clear_zoom_hud();
    }
}
