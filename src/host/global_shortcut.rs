//! Process-lifetime global shortcuts, deliberately outside the reloadable UI.
//! macOS uses Carbon hotkey registration, not a keyboard monitor or event tap.
//! Windows uses RegisterHotKey, with key-up detected by global-hotkey 0.7's
//! GetAsyncKeyState poll. No low-level keyboard hook is installed.

use global_hotkey::{
    GlobalHotKeyEvent, HotKeyState,
    hotkey::{Code, HotKey, Modifiers},
};
use jcode_desktop_ui_core::config::{
    default_global_toggle_window_hotkey, effective_global_toggle_window_hotkey,
    format_global_hotkey_label_for, load_global_toggle_window_hotkey, parse_global_hotkey_spec,
};
use std::{
    cell::RefCell,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
    },
    time::{SystemTime, UNIX_EPOCH},
};

/// Minimum interval between consecutive `Activate` toggles to ignore auto-repeat bounce.
const ACTIVATE_DEBOUNCE_MS: u64 = 200;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShortcutEvent {
    Activate,
    VoicePress,
    VoiceRelease,
}

pub fn default_activation_hotkey_for(windows: bool) -> HotKey {
    if windows {
        HotKey::new(Some(Modifiers::CONTROL | Modifiers::ALT), Code::KeyO)
    } else {
        HotKey::new(Some(Modifiers::CONTROL | Modifiers::SUPER), Code::KeyI)
    }
}

fn activation_hotkey() -> HotKey {
    default_activation_hotkey_for(cfg!(target_os = "windows"))
}

/// macOS: Command+Shift+M. Windows: Ctrl+Shift+Space, because Win+Shift
/// chords are largely reserved by the shell and Ctrl+Shift+M is common in apps.
fn voice_hotkey() -> HotKey {
    voice_hotkey_for(cfg!(target_os = "windows"))
}

fn voice_hotkey_for(windows: bool) -> HotKey {
    if windows {
        HotKey::new(Some(Modifiers::CONTROL | Modifiers::SHIFT), Code::Space)
    } else {
        HotKey::new(Some(Modifiers::SUPER | Modifiers::SHIFT), Code::KeyM)
    }
}

pub fn voice_hotkey_label() -> &'static str {
    if cfg!(target_os = "windows") {
        "Ctrl+Shift+Space"
    } else {
        "Command+Shift+M"
    }
}

fn key_name_to_code(key: &str) -> Result<Code, String> {
    let code = match key {
        "a" => Code::KeyA,
        "b" => Code::KeyB,
        "c" => Code::KeyC,
        "d" => Code::KeyD,
        "e" => Code::KeyE,
        "f" => Code::KeyF,
        "g" => Code::KeyG,
        "h" => Code::KeyH,
        "i" => Code::KeyI,
        "j" => Code::KeyJ,
        "k" => Code::KeyK,
        "l" => Code::KeyL,
        "m" => Code::KeyM,
        "n" => Code::KeyN,
        "o" => Code::KeyO,
        "p" => Code::KeyP,
        "q" => Code::KeyQ,
        "r" => Code::KeyR,
        "s" => Code::KeyS,
        "t" => Code::KeyT,
        "u" => Code::KeyU,
        "v" => Code::KeyV,
        "w" => Code::KeyW,
        "x" => Code::KeyX,
        "y" => Code::KeyY,
        "z" => Code::KeyZ,
        "0" => Code::Digit0,
        "1" => Code::Digit1,
        "2" => Code::Digit2,
        "3" => Code::Digit3,
        "4" => Code::Digit4,
        "5" => Code::Digit5,
        "6" => Code::Digit6,
        "7" => Code::Digit7,
        "8" => Code::Digit8,
        "9" => Code::Digit9,
        "f1" => Code::F1,
        "f2" => Code::F2,
        "f3" => Code::F3,
        "f4" => Code::F4,
        "f5" => Code::F5,
        "f6" => Code::F6,
        "f7" => Code::F7,
        "f8" => Code::F8,
        "f9" => Code::F9,
        "f10" => Code::F10,
        "f11" => Code::F11,
        "f12" => Code::F12,
        "f13" => Code::F13,
        "f14" => Code::F14,
        "f15" => Code::F15,
        "f16" => Code::F16,
        "f17" => Code::F17,
        "f18" => Code::F18,
        "f19" => Code::F19,
        "f20" => Code::F20,
        "f21" => Code::F21,
        "f22" => Code::F22,
        "f23" => Code::F23,
        "f24" => Code::F24,
        "space" => Code::Space,
        "tab" => Code::Tab,
        "enter" => Code::Enter,
        "escape" => Code::Escape,
        "backspace" => Code::Backspace,
        "delete" => Code::Delete,
        "insert" => Code::Insert,
        "home" => Code::Home,
        "end" => Code::End,
        "pageup" => Code::PageUp,
        "pagedown" => Code::PageDown,
        "up" => Code::ArrowUp,
        "down" => Code::ArrowDown,
        "left" => Code::ArrowLeft,
        "right" => Code::ArrowRight,
        "-" => Code::Minus,
        "=" => Code::Equal,
        "[" => Code::BracketLeft,
        "]" => Code::BracketRight,
        "\\" => Code::Backslash,
        ";" => Code::Semicolon,
        "'" => Code::Quote,
        "," => Code::Comma,
        "." => Code::Period,
        "/" => Code::Slash,
        "`" => Code::Backquote,
        other => return Err(format!("不支持的按键：{other}")),
    };
    Ok(code)
}

/// Parse a hotkey spec string (e.g. `"ctrl-alt-o"`, `"ctrl-cmd-i"`, `"f9"`)
/// into a native `global_hotkey::hotkey::HotKey`.
pub fn parse_hotkey(spec: &str) -> Result<HotKey, String> {
    let parsed = parse_global_hotkey_spec(spec).map_err(|err| match err {
        "empty" => "快捷键不能为空".to_owned(),
        "modifier_required" => {
            "非功能键至少需要配合 Ctrl、Alt 或 Win/Cmd 修饰键使用".to_owned()
        }
        "escape" => "不能单独绑定 Escape 键".to_owned(),
        "missing_key" => "缺少主键，请按下组合键".to_owned(),
        "multiple_keys" => "一次只能绑定一个主键".to_owned(),
        "unsupported_modifier" => "包含不支持的修饰键".to_owned(),
        _ => format!("无法识别的快捷键格式：{spec}"),
    })?;
    let mut mods = Modifiers::empty();
    if parsed.ctrl {
        mods |= Modifiers::CONTROL;
    }
    if parsed.alt {
        mods |= Modifiers::ALT;
    }
    if parsed.shift {
        mods |= Modifiers::SHIFT;
    }
    if parsed.super_key {
        mods |= Modifiers::SUPER;
    }
    let code = key_name_to_code(&parsed.key)?;
    let modifiers = (!mods.is_empty()).then_some(mods);
    Ok(HotKey::new(modifiers, code))
}

struct ShortcutState {
    activation_pending: AtomicBool,
    voice_pressed: AtomicBool,
    activate_enabled: AtomicBool,
    activate_hotkey_id: AtomicU32,
    activate_suspended: AtomicBool,
    last_activate_ms: AtomicU64,
}

impl Default for ShortcutState {
    fn default() -> Self {
        Self {
            activation_pending: AtomicBool::new(false),
            voice_pressed: AtomicBool::new(false),
            activate_enabled: AtomicBool::new(true),
            activate_hotkey_id: AtomicU32::new(activation_hotkey().id()),
            activate_suspended: AtomicBool::new(false),
            last_activate_ms: AtomicU64::new(0),
        }
    }
}

impl ShortcutState {
    fn set_activate_hotkey(&self, hotkey: Option<HotKey>) {
        match hotkey {
            Some(hk) => {
                self.activate_hotkey_id.store(hk.id(), Ordering::Release);
                self.activate_enabled.store(true, Ordering::Release);
            }
            None => {
                self.activate_enabled.store(false, Ordering::Release);
            }
        }
    }

    fn matches_activate(&self, id: u32) -> bool {
        self.activate_enabled.load(Ordering::Acquire)
            && !self.activate_suspended.load(Ordering::Relaxed)
            && self.activate_hotkey_id.load(Ordering::Acquire) == id
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn shortcut_event(event: GlobalHotKeyEvent, state: &ShortcutState) -> Option<ShortcutEvent> {
    if event.id == voice_hotkey().id() {
        Some(match event.state {
            HotKeyState::Pressed => ShortcutEvent::VoicePress,
            HotKeyState::Released => ShortcutEvent::VoiceRelease,
        })
    } else if state.matches_activate(event.id) && event.state == HotKeyState::Pressed {
        Some(ShortcutEvent::Activate)
    } else {
        None
    }
}

fn forward_shortcut_at(
    event: GlobalHotKeyEvent,
    sender: &async_channel::Sender<ShortcutEvent>,
    state: &ShortcutState,
    timestamp_ms: u64,
) {
    let Some(event) = shortcut_event(event, state) else {
        return;
    };
    // Carbon delivers key-up separately. Emit one edge per physical hold,
    // ignoring both auto-repeat presses and duplicate/unmatched releases.
    match event {
        ShortcutEvent::VoicePress if state.voice_pressed.swap(true, Ordering::Relaxed) => return,
        ShortcutEvent::VoiceRelease if !state.voice_pressed.swap(false, Ordering::Relaxed) => {
            return;
        }
        _ => {}
    }
    if event == ShortcutEvent::Activate {
        let last = state.last_activate_ms.load(Ordering::Relaxed);
        if last != 0 && timestamp_ms.saturating_sub(last) < ACTIVATE_DEBOUNCE_MS {
            return;
        }
        // Coalesce redundant toggles, but preserve ordered voice hold edges.
        if state.activation_pending.swap(true, Ordering::Relaxed) {
            return;
        }
        state.last_activate_ms.store(timestamp_ms, Ordering::Relaxed);
    }
    // An unbounded channel never blocks the native event loop and prevents an
    // activation waiting in the queue from swallowing a voice command.
    if sender.try_send(event).is_err() && event == ShortcutEvent::Activate {
        state.activation_pending.store(false, Ordering::Relaxed);
    }
}

fn forward_shortcut(
    event: GlobalHotKeyEvent,
    sender: &async_channel::Sender<ShortcutEvent>,
    state: &ShortcutState,
) {
    forward_shortcut_at(event, sender, state, now_ms());
}

struct ControllerInner {
    manager: global_hotkey::GlobalHotKeyManager,
    current_activate: Option<HotKey>,
    state: Arc<ShortcutState>,
}

impl ControllerInner {
    fn update_toggle_window_hotkey(&mut self, spec: Option<&str>) -> Result<(), String> {
        let target_spec = effective_global_toggle_window_hotkey(spec);
        let target_hotkey = match target_spec.as_deref() {
            Some(chord) => Some(parse_hotkey(chord)?),
            None => None,
        };

        if self.current_activate.map(|h| h.id()) == target_hotkey.map(|h| h.id()) {
            self.state.set_activate_hotkey(target_hotkey);
            return Ok(());
        }

        let previous = self.current_activate.take();
        if let Some(old_hk) = previous {
            let _ = self.manager.unregister(old_hk);
            self.state.set_activate_hotkey(None);
        }

        match target_hotkey {
            Some(new_hk) => match self.manager.register(new_hk) {
                Ok(()) => {
                    self.current_activate = Some(new_hk);
                    self.state.set_activate_hotkey(Some(new_hk));
                    let label = target_spec
                        .as_deref()
                        .map(|s| format_global_hotkey_label_for(s, cfg!(target_os = "macos")))
                        .unwrap_or_default();
                    eprintln!("registered global {label} toggle-window shortcut");
                    Ok(())
                }
                Err(error) => {
                    // Best-effort rollback to keep previously registered hotkey working.
                    let rollback_failed = if let Some(old_hk) = previous {
                        if self.manager.register(old_hk).is_ok() {
                            self.current_activate = Some(old_hk);
                            self.state.set_activate_hotkey(Some(old_hk));
                            false
                        } else {
                            true
                        }
                    } else {
                        false
                    };
                    let label = target_spec
                        .as_deref()
                        .map(|s| format_global_hotkey_label_for(s, cfg!(target_os = "macos")))
                        .unwrap_or_default();
                    if rollback_failed {
                        Err(format!(
                            "无法注册全局热键 {label}（{error}），且原热键恢复失败，当前全局热键已失效"
                        ))
                    } else {
                        Err(format!(
                            "无法注册全局热键 {label}（可能已被其他程序占用）：{error}"
                        ))
                    }
                }
            },
            None => {
                self.current_activate = None;
                self.state.set_activate_hotkey(None);
                eprintln!("global toggle-window shortcut disabled");
                Ok(())
            }
        }
    }

    fn set_toggle_window_hotkey_suspended(&self, suspended: bool) {
        self.state
            .activate_suspended
            .store(suspended, Ordering::Relaxed);
    }
}

// Compile the integration in Linux unit tests too, without registering it.
#[cfg_attr(not(any(target_os = "macos", target_os = "windows")), allow(dead_code))]
pub fn install(
    cx: &mut gpui::App,
    mut dispatch: impl FnMut(ShortcutEvent, &mut gpui::App) -> anyhow::Result<()> + 'static,
) -> anyhow::Result<()> {
    use anyhow::Context;
    use global_hotkey::GlobalHotKeyManager;

    // Creation, registration, and destruction all stay on GPUI's main thread.
    struct Registration {
        _controller: Rc<RefCell<ControllerInner>>,
    }
    impl gpui::Global for Registration {}

    let manager = GlobalHotKeyManager::new().context("initialize native hotkey manager")?;
    let (sender, receiver) = async_channel::unbounded();
    let state = Arc::new(ShortcutState::default());
    // global-hotkey 0.7's handler is a OnceCell. Install once, before any event.
    GlobalHotKeyEvent::set_event_handler(Some({
        let state = state.clone();
        move |event| forward_shortcut(event, &sender, &state)
    }));

    let mut inner = ControllerInner {
        manager,
        current_activate: None,
        state: state.clone(),
    };

    // Register the configured (or platform-default) global toggle-window shortcut
    // on both macOS and Windows. Conflicts at startup are logged without blocking
    // the app or the voice shortcut; users can rebind it live from Settings.
    let initial_spec = load_global_toggle_window_hotkey();
    if cfg!(any(target_os = "macos", target_os = "windows")) {
        if let Err(error) = inner.update_toggle_window_hotkey(initial_spec.as_deref()) {
            eprintln!(
                "could not register initial global toggle-window shortcut (default {}): {error}",
                default_global_toggle_window_hotkey()
            );
        }
    }

    // Carbon/RegisterHotKey consume registered hotkeys, so the matching in-app
    // key binding does not also start voice when this registration succeeds.
    // A voice shortcut conflict must not disable the established app shortcut.
    let label = voice_hotkey_label();
    if let Err(error) = inner.manager.register(voice_hotkey()) {
        eprintln!(
            "could not register global {label} voice shortcut (another app may already own it): {error:#}"
        );
    } else {
        eprintln!("registered global {label} voice shortcut");
    }

    let controller = Rc::new(RefCell::new(inner));
    cx.set_global(Registration {
        _controller: controller.clone(),
    });
    cx.set_global(jcode_desktop_ui::GlobalHotkeyHostBridge {
        update_toggle_window_hotkey: {
            let controller = controller.clone();
            Rc::new(move |spec| controller.borrow_mut().update_toggle_window_hotkey(spec))
        },
        set_toggle_window_hotkey_suspended: {
            let controller = controller.clone();
            Rc::new(move |suspended| {
                controller
                    .borrow()
                    .set_toggle_window_hotkey_suspended(suspended);
            })
        },
    });

    cx.spawn(async move |cx| {
        while let Ok(event) = receiver.recv().await {
            if event == ShortcutEvent::Activate {
                state.activation_pending.store(false, Ordering::Relaxed);
            }
            // Defer out of the native callback before updating GPUI windows.
            if let Err(error) = cx.update(|cx| dispatch(event, cx)) {
                eprintln!("global {event:?} shortcut failed: {error:#}");
            }
        }
    })
    .detach();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_shortcuts_match_platform_conventions() {
        let mac_activate = default_activation_hotkey_for(false);
        assert_eq!(mac_activate.key, Code::KeyI);
        assert_eq!(mac_activate.mods, Modifiers::CONTROL | Modifiers::SUPER);

        let win_activate = default_activation_hotkey_for(true);
        assert_eq!(win_activate.key, Code::KeyO);
        assert_eq!(win_activate.mods, Modifiers::CONTROL | Modifiers::ALT);
        assert_ne!(win_activate.id(), voice_hotkey_for(true).id());
    }

    #[test]
    fn parse_hotkey_supports_modifiers_keys_and_rejects_bare_keys() {
        let hk = parse_hotkey("ctrl-alt-o").unwrap();
        assert_eq!(hk.key, Code::KeyO);
        assert_eq!(hk.mods, Modifiers::CONTROL | Modifiers::ALT);

        let hk = parse_hotkey("cmd+shift+space").unwrap();
        assert_eq!(hk.key, Code::Space);
        assert_eq!(hk.mods, Modifiers::SUPER | Modifiers::SHIFT);

        let hk = parse_hotkey("f9").unwrap();
        assert_eq!(hk.key, Code::F9);
        assert_eq!(hk.mods, Modifiers::empty());

        let hk = parse_hotkey("ctrl-win-arrowup").unwrap();
        assert_eq!(hk.key, Code::ArrowUp);
        assert_eq!(hk.mods, Modifiers::CONTROL | Modifiers::SUPER);

        assert!(parse_hotkey("a").is_err());
        assert!(parse_hotkey("shift-a").is_err());
        assert!(parse_hotkey("space").is_err());
        assert!(parse_hotkey("").is_err());
    }

    #[test]
    fn voice_shortcut_is_command_shift_m_without_control_or_option() {
        let hotkey = voice_hotkey_for(false);
        assert_eq!(hotkey.key, Code::KeyM);
        assert_eq!(hotkey.mods, Modifiers::SUPER | Modifiers::SHIFT);
        assert_ne!(hotkey.id(), default_activation_hotkey_for(false).id());
    }

    #[test]
    fn windows_voice_shortcut_is_ctrl_shift_space_without_win_or_alt() {
        let hotkey = voice_hotkey_for(true);
        assert_eq!(hotkey.key, Code::Space);
        assert_eq!(hotkey.mods, Modifiers::CONTROL | Modifiers::SHIFT);
        assert_ne!(hotkey.id(), default_activation_hotkey_for(true).id());
        assert_ne!(hotkey.id(), voice_hotkey_for(false).id());
    }

    #[test]
    fn only_matching_presses_activate_and_pending_activations_coalesce_and_debounce() {
        let (sender, receiver) = async_channel::unbounded();
        let state = ShortcutState::default();
        let activate = activation_hotkey();
        let press = GlobalHotKeyEvent {
            id: activate.id(),
            state: HotKeyState::Pressed,
        };
        for hotkey in [activate, voice_hotkey()] {
            forward_shortcut_at(
                GlobalHotKeyEvent {
                    id: hotkey.id(),
                    state: HotKeyState::Released,
                },
                &sender,
                &state,
                1000,
            );
        }
        forward_shortcut_at(
            GlobalHotKeyEvent {
                id: HotKey::new(None, Code::KeyA).id(),
                ..press
            },
            &sender,
            &state,
            1000,
        );
        assert!(receiver.try_recv().is_err());

        // Suspended during recording ignores activation.
        state.activate_suspended.store(true, Ordering::Relaxed);
        forward_shortcut_at(press, &sender, &state, 1000);
        assert!(receiver.try_recv().is_err());
        state.activate_suspended.store(false, Ordering::Relaxed);

        forward_shortcut_at(press, &sender, &state, 1000);
        forward_shortcut_at(press, &sender, &state, 1050);
        assert_eq!(receiver.try_recv(), Ok(ShortcutEvent::Activate));
        state.activation_pending.store(false, Ordering::Relaxed);
        // Within debounce window -> dropped.
        forward_shortcut_at(press, &sender, &state, 1150);
        assert!(receiver.try_recv().is_err());
        // After debounce window -> accepted.
        forward_shortcut_at(press, &sender, &state, 1250);
        assert_eq!(receiver.try_recv(), Ok(ShortcutEvent::Activate));
        state.activation_pending.store(false, Ordering::Relaxed);
        drop(receiver);
        forward_shortcut_at(press, &sender, &state, 2000);
        assert!(!state.activation_pending.load(Ordering::Relaxed));
    }

    #[test]
    fn disabled_activate_hotkey_never_emits_activate() {
        let (sender, receiver) = async_channel::unbounded();
        let state = ShortcutState::default();
        state.set_activate_hotkey(None);
        forward_shortcut_at(
            GlobalHotKeyEvent {
                id: activation_hotkey().id(),
                state: HotKeyState::Pressed,
            },
            &sender,
            &state,
            1000,
        );
        assert!(receiver.try_recv().is_err());
    }

    #[test]
    fn voice_edges_are_not_dropped_or_coalesced_with_pending_activation() {
        let (sender, receiver) = async_channel::unbounded();
        let state = ShortcutState::default();
        for (idx, hotkey) in [
            activation_hotkey(),
            voice_hotkey(),
            voice_hotkey(),
            activation_hotkey(),
        ]
        .into_iter()
        .enumerate()
        {
            let ts = 1000 + (idx as u64) * 10;
            forward_shortcut_at(
                GlobalHotKeyEvent {
                    id: hotkey.id(),
                    state: HotKeyState::Pressed,
                },
                &sender,
                &state,
                ts,
            );
            forward_shortcut_at(
                GlobalHotKeyEvent {
                    id: hotkey.id(),
                    state: HotKeyState::Released,
                },
                &sender,
                &state,
                ts + 5,
            );
        }
        assert_eq!(receiver.try_recv(), Ok(ShortcutEvent::Activate));
        assert_eq!(receiver.try_recv(), Ok(ShortcutEvent::VoicePress));
        assert_eq!(receiver.try_recv(), Ok(ShortcutEvent::VoiceRelease));
        assert_eq!(receiver.try_recv(), Ok(ShortcutEvent::VoicePress));
        assert_eq!(receiver.try_recv(), Ok(ShortcutEvent::VoiceRelease));
        assert!(receiver.try_recv().is_err());
    }

    #[test]
    fn held_voice_chord_emits_one_press_and_one_release() {
        let (sender, receiver) = async_channel::unbounded();
        let state = ShortcutState::default();
        let press = GlobalHotKeyEvent {
            id: voice_hotkey().id(),
            state: HotKeyState::Pressed,
        };
        forward_shortcut_at(press, &sender, &state, 1000);
        assert_eq!(receiver.try_recv(), Ok(ShortcutEvent::VoicePress));
        for _ in 0..3 {
            forward_shortcut_at(press, &sender, &state, 1050);
        }
        forward_shortcut_at(
            GlobalHotKeyEvent {
                id: activation_hotkey().id(),
                state: HotKeyState::Released,
            },
            &sender,
            &state,
            1100,
        );
        forward_shortcut_at(press, &sender, &state, 1150);
        assert!(receiver.try_recv().is_err());
        forward_shortcut_at(
            GlobalHotKeyEvent {
                state: HotKeyState::Released,
                ..press
            },
            &sender,
            &state,
            1200,
        );
        assert_eq!(receiver.try_recv(), Ok(ShortcutEvent::VoiceRelease));
        for _ in 0..3 {
            forward_shortcut_at(
                GlobalHotKeyEvent {
                    state: HotKeyState::Released,
                    ..press
                },
                &sender,
                &state,
                1250,
            );
        }
        assert!(receiver.try_recv().is_err());
        forward_shortcut_at(press, &sender, &state, 1300);
        assert_eq!(receiver.try_recv(), Ok(ShortcutEvent::VoicePress));
        assert!(receiver.try_recv().is_err());
    }
}
