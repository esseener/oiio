//! 窗口快捷键的单一真源：全部可定制窗口快捷键清单、键位规范化与合法性
//! 校验、冲突检测，以及基于 GPUI `Unbind` 的安全热重绑。
//!
//! 热重绑不清空 keymap：先为旧生效绑定追加 `Unbind` 条目（按
//! `keymap.rs::binding_is_unbound` 精确匹配键位串与动作名），再追加新绑定。
//! 后追加的条目在同深度下优先，因此新绑定立即生效、旧绑定被抑制；宿主
//! 绑定（Ctrl+R / F6）与输入、终端等非窗口绑定不在名单内，完整无损。

use gpui::{App, KeyBinding};
use std::collections::{BTreeMap, HashSet};
use std::sync::OnceLock;

use crate::config::KeybindingsConfig;
use crate::workspace as ws;

/// 快捷键分类（设置弹窗的筛选维度）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum ShortcutCategory {
    Session,
    Window,
    View,
    Tools,
}

impl ShortcutCategory {
    /// 英文展示键（经 `tr` 本地化）。
    pub(crate) fn label_key(self) -> &'static str {
        match self {
            Self::Session => "Sessions & tabs",
            Self::Window => "Window & navigation",
            Self::View => "View & interface",
            Self::Tools => "Tools & helpers",
        }
    }

    pub(crate) const ALL: [Self; 4] = [Self::Session, Self::Window, Self::View, Self::Tools];
}

/// 一个可定制窗口快捷键的规格。`name`/`description` 是英文词典键，
/// 渲染时经 `crate::tr` 本地化。
pub(crate) struct WindowShortcutSpec {
    pub(crate) id: &'static str,
    pub(crate) category: ShortcutCategory,
    /// `action_for` 中构造该动作的分支键（与 `id` 同名便于维护时一一对应）。
    pub(crate) name: &'static str,
    pub(crate) description: &'static str,
    /// 全平台默认键位串（GPUI keystroke 语法）。
    pub(crate) defaults: &'static [&'static str],
    /// 仅非 macOS 的附加默认键位。
    pub(crate) defaults_not_mac: &'static [&'static str],
    /// 仅 macOS 的附加默认键位（cmd 等价于 platform 修饰键）。
    pub(crate) defaults_mac: &'static [&'static str],
    /// 绑定的上下文谓词（如语音/Jarvis 仅在 ChatPanel 内生效）。
    pub(crate) context: Option<&'static str>,
}

macro_rules! spec {
    ($id:expr, $cat:expr, $name:expr, $desc:expr, $defaults:expr) => {
        WindowShortcutSpec {
            id: $id,
            category: $cat,
            name: $name,
            description: $desc,
            defaults: $defaults,
            defaults_not_mac: &[],
            defaults_mac: &[],
            context: None,
        }
    };
    ($id:expr, $cat:expr, $name:expr, $desc:expr, $defaults:expr, not_mac: $not_mac:expr) => {
        WindowShortcutSpec {
            id: $id,
            category: $cat,
            name: $name,
            description: $desc,
            defaults: $defaults,
            defaults_not_mac: $not_mac,
            defaults_mac: &[],
            context: None,
        }
    };
    ($id:expr, $cat:expr, $name:expr, $desc:expr, $defaults:expr, mac: $mac:expr) => {
        WindowShortcutSpec {
            id: $id,
            category: $cat,
            name: $name,
            description: $desc,
            defaults: $defaults,
            defaults_not_mac: &[],
            defaults_mac: $mac,
            context: None,
        }
    };
    ($id:expr, $cat:expr, $name:expr, $desc:expr, $defaults:expr, not_mac: $not_mac:expr, mac: $mac:expr) => {
        WindowShortcutSpec {
            id: $id,
            category: $cat,
            name: $name,
            description: $desc,
            defaults: $defaults,
            defaults_not_mac: $not_mac,
            defaults_mac: $mac,
            context: None,
        }
    };
    ($id:expr, $cat:expr, $name:expr, $desc:expr, $defaults:expr, ctx: $ctx:expr) => {
        WindowShortcutSpec {
            id: $id,
            category: $cat,
            name: $name,
            description: $desc,
            defaults: $defaults,
            defaults_not_mac: &[],
            defaults_mac: &[],
            context: Some($ctx),
        }
    };
}

use ShortcutCategory::{Session, Tools, View, Window};

/// 全部可定制窗口快捷键。每个动作恰好出现一次；默认键位逐项对应
/// `lib.rs::bind_workspace_keys` 与各面板 `bind_keys` 的现行绑定。
pub(crate) const WINDOW_SHORTCUTS: &[WindowShortcutSpec] = &[
    // —— 会话与标签 ——
    spec!("new-session", Session, "New session", "Create a new session panel", &["super-n", "ctrl-shift-n", "ctrl-t"], not_mac: &["super-'"], mac: &["cmd-n", "cmd-'"]),
    spec!("new-session-pinned", Session, "New session in pinned folder", "Create a session in the pinned favorite folder", &["ctrl-alt-enter"], not_mac: &["super-enter", "super-;"], mac: &["cmd-enter", "cmd-;"]),
    spec!("fork-session", Session, "Fork session", "Fork the focused session", &["super-space"], mac: &["cmd-space"]),
    spec!("new-terminal", Session, "New terminal", "Open a terminal panel", &["super-t"], mac: &["cmd-t"]),
    spec!("close-panel", Session, "Close panel", "Close the focused panel", &["super-q", "ctrl-shift-w"], mac: &["cmd-w", "cmd-q"]),
    spec!("rename-session", Session, "Rename panel", "Rename the focused session", &["f2"]),
    spec!("focus-previous-panel", Session, "Switch to previous panel", "Focus the previously focused panel", &["super-tab"]),
    spec!("quit-app", Session, "Quit app", "Close this window / quit oiio", &["super-shift-q"], mac: &["cmd-shift-q"]),
    // —— 窗口与导航 ——
    spec!("focus-left", Window, "Focus left panel", "Move focus to the left panel (next/previous column)", &["super-h", "super-left", "ctrl-shift-tab", "ctrl-pageup"], not_mac: &["alt-h", "ctrl-alt-left"], mac: &["cmd-left"]),
    spec!("focus-right", Window, "Focus right panel", "Move focus to the right panel (next panel)", &["super-l", "super-right", "ctrl-tab", "ctrl-pagedown"], not_mac: &["alt-l", "ctrl-alt-right"], mac: &["cmd-right"]),
    spec!("focus-down", Window, "Focus panel below", "Move focus to the strip below", &["super-j", "super-down", "ctrl-alt-down"], not_mac: &["alt-j"], mac: &["cmd-down"]),
    spec!("focus-up", Window, "Focus panel above", "Move focus to the strip above", &["super-k", "super-up", "ctrl-alt-up"], not_mac: &["alt-k"], mac: &["cmd-up"]),
    spec!("focus-first-panel", Window, "Focus first panel", "Jump to the first panel in the strip", &["super-home", "super-u"]),
    spec!("focus-last-panel", Window, "Focus last panel", "Jump to the last panel in the strip", &["super-end", "super-p"]),
    spec!("move-panel-left", Window, "Move panel left", "Reorder the focused panel one step left", &["super-shift-h"], mac: &["cmd-shift-left"]),
    spec!("move-panel-right", Window, "Move panel right", "Reorder the focused panel one step right", &["super-shift-l"], mac: &["cmd-shift-right"]),
    spec!("move-panel-up", Window, "Move panel up", "Move the focused panel to the strip above", &["super-shift-k"], mac: &["cmd-shift-up"]),
    spec!("move-panel-down", Window, "Move panel down", "Move the focused panel to the strip below", &["super-shift-j"], mac: &["cmd-shift-down"]),
    spec!("move-panel-to-first", Window, "Move panel to first", "Reorder the focused panel to the start", &["super-shift-home"]),
    spec!("move-panel-to-last", Window, "Move panel to last", "Reorder the focused panel to the end", &["super-shift-end"]),
    spec!("toggle-sidebar", Window, "Toggle sidebar", "Show or hide the sidebar", &["ctrl-shift-e", "ctrl-b", "super-b"], mac: &["cmd-b"]),
    spec!("open-settings", Window, "Open settings", "Open the settings panel", &[], not_mac: &["ctrl-,"], mac: &["cmd-,"]),
    spec!("toggle-overview", Window, "Toggle overview", "Zoom out to see all panels", &["super-shift-tab", "super-o"], mac: &["cmd-o"]),
    spec!("cycle-width", Window, "Cycle panel width", "Switch the focused panel width preset", &["super-r"]),
    spec!("maximize-width", Window, "Toggle full width", "Maximize or restore the focused panel", &["super-f"]),
    spec!("width-preset-1", Window, "Panel width 25%", "Set the focused panel to 25% width", &["super-1"]),
    spec!("width-preset-2", Window, "Panel width 50%", "Set the focused panel to 50% width", &["super-2"]),
    spec!("width-preset-3", Window, "Panel width 75%", "Set the focused panel to 75% width", &["super-3"]),
    spec!("width-preset-4", Window, "Panel width 100%", "Set the focused panel to full width", &["super-4"]),
    // —— 视图与界面 ——
    spec!("zoom-in", View, "Zoom text in", "Increase the interface text scale", &["ctrl-=", "ctrl-+"], mac: &["cmd-=", "cmd-+"]),
    spec!("zoom-out", View, "Zoom text out", "Decrease the interface text scale", &["ctrl--"], mac: &["cmd--"]),
    spec!("reset-zoom", View, "Reset text zoom", "Restore the default text scale", &["ctrl-0"], mac: &["cmd-0"]),
    spec!("cycle-theme", View, "Switch theme", "Cycle to the next color theme", &["super-shift-t"], mac: &["cmd-shift-t"]),
    spec!("toggle-wallpaper", View, "Toggle wallpaper", "Turn the wallpaper on or off", &["alt-shift-w"]),
    spec!("prev-wallpaper", View, "Previous wallpaper", "Switch to the previous wallpaper", &["alt-shift-left"]),
    spec!("next-wallpaper", View, "Next wallpaper", "Switch to the next wallpaper", &["alt-shift-right"]),
    spec!("toggle-hints", View, "Shortcut hints", "Show the shortcut hints overlay (help)", &["super-/", "f1"], mac: &["cmd-/"]),
    spec!("toggle-showcase", View, "Showcase pressed shortcuts", "Presenter mode that displays keys as pressed", &["super-shift-s"]),
    // —— 工具与辅助 ——
    spec!("toggle-voice", Tools, "Voice input", "Start or stop voice dictation in the composer", &["ctrl-shift-v"], ctx: "ChatPanel"),
    spec!("toggle-jarvis", Tools, "Jarvis assistant", "Hands-free conversation with the assistant", &["ctrl-shift-j"], ctx: "ChatPanel"),
    spec!("open-orchestration", Tools, "Multi-agent orchestration", "Open the orchestration dashboard", &["super-shift-a"], mac: &["cmd-shift-a"]),
    spec!("new-help-session", Tools, "Help session", "Ask Jcode about the app in a new session", &["super-shift-/"]),
    spec!("open-folder", Tools, "Quick open folder", "Pick a folder and start a session there", &["ctrl-o"], mac: &["cmd-shift-o"]),
    spec!("open-gmail", Tools, "Open mail", "Open the Gmail applet panel", &["super-shift-g"], mac: &["cmd-shift-g"]),
    spec!("open-todoist", Tools, "Open tasks", "Open the Todoist tasks panel", &["super-shift-d"], mac: &["cmd-shift-d"]),
    spec!("open-resume", Tools, "Resume session picker", "Open the session resume picker", &["alt-r"]),
    spec!("toggle-onboarding-simulator", Tools, "Onboarding simulator", "Toggle the onboarding simulator (development aid)", &["alt-9"]),
];

pub(crate) fn spec_by_id(id: &str) -> Option<&'static WindowShortcutSpec> {
    WINDOW_SHORTCUTS.iter().find(|spec| spec.id == id)
}

/// 当前平台的默认键位（已规范化、去重）。
pub(crate) fn default_keystrokes(spec: &WindowShortcutSpec) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let push = |raw: &str, out: &mut Vec<String>| {
        if let Some(normalized) = normalize_keystroke_str(raw) {
            if !out.contains(&normalized) {
                out.push(normalized);
            }
        }
    };
    for raw in spec.defaults {
        push(raw, &mut out);
    }
    let extra: &[&str] = if cfg!(target_os = "macos") {
        spec.defaults_mac
    } else {
        spec.defaults_not_mac
    };
    for raw in extra {
        push(raw, &mut out);
    }
    out
}

/// 某项当前生效的键位列表：用户覆盖优先，`none`/`unbound` 表示禁用，
/// 空/`default`/缺失/非法值回退默认。
pub(crate) fn effective_keystrokes(spec: &WindowShortcutSpec, config: &KeybindingsConfig) -> Vec<String> {
    match config.raw_override(spec.id) {
        None => default_keystrokes(spec),
        Some(value) if value.is_empty() || value.eq_ignore_ascii_case("default") => {
            default_keystrokes(spec)
        }
        Some(value) if value.eq_ignore_ascii_case("none") || value.eq_ignore_ascii_case("unbound") => {
            Vec::new()
        }
        Some(value) => match normalize_keystroke_str(value) {
            Some(normalized) if validate_keystroke_str(value).is_ok() => vec![normalized],
            _ => default_keystrokes(spec),
        },
    }
}

/// 全部项生效键位表（id -> 键位列表），供冲突检测与录制守卫使用。
pub(crate) fn effective_map(config: &KeybindingsConfig) -> BTreeMap<&'static str, Vec<String>> {
    WINDOW_SHORTCUTS
        .iter()
        .map(|spec| (spec.id, effective_keystrokes(spec, config)))
        .collect()
}

// —— 键位规范化、校验与展示 ——

fn canonical_from_parts(control: bool, alt: bool, shift: bool, platform: bool, function: bool, key: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    if control {
        parts.push("ctrl");
    }
    if alt {
        parts.push("alt");
    }
    if shift {
        parts.push("shift");
    }
    if platform {
        parts.push(if cfg!(target_os = "macos") { "cmd" } else { "super" });
    }
    if function {
        parts.push("fn");
    }
    parts.push(key);
    parts.join("-")
}

/// 把键位串规范化为可直接交给 `KeyBinding::new` 的标准形式；无法解析返回 None。
pub(crate) fn normalize_keystroke_str(source: &str) -> Option<String> {
    let parsed = gpui::Keystroke::parse(source.trim()).ok()?;
    Some(canonical_from_parts(
        parsed.modifiers.control,
        parsed.modifiers.alt,
        parsed.modifiers.shift,
        parsed.modifiers.platform,
        parsed.modifiers.function,
        &parsed.key,
    ))
}

/// 把录制到的 `Keystroke` 转成标准键位串。
pub(crate) fn keystroke_to_string(keystroke: &gpui::Keystroke) -> String {
    canonical_from_parts(
        keystroke.modifiers.control,
        keystroke.modifiers.alt,
        keystroke.modifiers.shift,
        keystroke.modifiers.platform,
        keystroke.modifiers.function,
        &keystroke.key.to_ascii_lowercase(),
    )
}

fn is_function_key(key: &str) -> Option<u32> {
    let number = key.strip_prefix('f')?.parse::<u32>().ok()?;
    (1..=24).contains(&number).then_some(number)
}

const RESERVED_KEYS: &[&str] = &[
    "escape", "esc", "control", "ctrl", "alt", "shift", "super", "cmd", "platform", "fn",
    "function", "meta", "dead",
];

/// 校验已解析的键位是否可作为窗口快捷键：功能键 F1-F12 可裸用；其余键
/// 必须带 ctrl/alt/platform 修饰。无修饰的普通字符、空格、回车、退格、
/// 方向键与 Esc 一律拒绝，避免误改破坏输入与弹窗退出。
/// 宿主保留键（`src/main.rs` 在 `app.run` 中无条件绑定，全平台一致，
/// macOS 无额外保留键）：Ctrl+R / Ctrl+Shift+R 重建并重载 UI、F6 回滚 UI。
/// 用户不得把窗口快捷键绑到这些键上，否则会与宿主热键冲突。
pub(crate) fn is_host_reserved_keystroke(
    control: bool,
    alt: bool,
    shift: bool,
    platform: bool,
    function: bool,
    key: &str,
) -> bool {
    let key = key.to_ascii_lowercase();
    (key == "r" && control && !alt && !platform && !function)
        || (key == "f6" && !control && !alt && !shift && !platform && !function)
}

pub(crate) fn validate_parsed(control: bool, alt: bool, shift: bool, platform: bool, function: bool, key: &str) -> Result<(), &'static str> {
    let key = key.to_ascii_lowercase();
    let key = key.as_str();
    if key.is_empty() || RESERVED_KEYS.contains(&key) {
        return Err("invalid");
    }
    if is_host_reserved_keystroke(control, alt, shift, platform, function, key) {
        return Err("reserved_host");
    }
    if key == "escape" {
        return Err("escape");
    }
    if let Some(number) = is_function_key(key) {
        if number <= 12 || control || alt || platform || shift || function {
            return Ok(());
        }
        return Err("invalid");
    }
    if control || alt || platform {
        return Ok(());
    }
    Err("modifier_required")
}

/// 校验键位串；Ok(()) 表示合法。
pub(crate) fn validate_keystroke_str(source: &str) -> Result<(), &'static str> {
    let parsed = gpui::Keystroke::parse(source.trim()).map_err(|_| "unparseable")?;
    validate_parsed(
        parsed.modifiers.control,
        parsed.modifiers.alt,
        parsed.modifiers.shift,
        parsed.modifiers.platform,
        parsed.modifiers.function,
        &parsed.key,
    )
}

/// 校验录制事件得到的键位。
pub(crate) fn validate_recorded(keystroke: &gpui::Keystroke) -> Result<(), &'static str> {
    validate_parsed(
        keystroke.modifiers.control,
        keystroke.modifiers.alt,
        keystroke.modifiers.shift,
        keystroke.modifiers.platform,
        keystroke.modifiers.function,
        &keystroke.key,
    )
}

fn display_key_name(key: &str) -> String {
    let key = key.to_ascii_lowercase();
    match key.as_str() {
        "pageup" => "PageUp".into(),
        "pagedown" => "PageDown".into(),
        "home" => "Home".into(),
        "end" => "End".into(),
        "left" => "Left".into(),
        "right" => "Right".into(),
        "up" => "Up".into(),
        "down" => "Down".into(),
        "space" => "Space".into(),
        "tab" => "Tab".into(),
        "enter" => "Enter".into(),
        "backspace" => "Backspace".into(),
        "escape" => "Esc".into(),
        single if single.chars().count() == 1 => {
            single.to_ascii_uppercase()
        }
        other => {
            let mut chars = other.chars();
            match chars.next() {
                Some(first) => first.to_ascii_uppercase().to_string() + chars.as_str(),
                None => String::new(),
            }
        }
    }
}

/// 把键位串格式化为易读标签。`mac_symbols` 为 true 时使用 ⌃⌥⇧⌘ 符号。
pub(crate) fn format_keystroke_label(source: &str, mac_symbols: bool) -> String {
    let Some(parsed) = gpui::Keystroke::parse(source.trim()).ok() else {
        return source.to_owned();
    };
    let key = display_key_name(&parsed.key);
    if mac_symbols {
        let mut out = String::new();
        if parsed.modifiers.control {
            out.push('⌃');
        }
        if parsed.modifiers.alt {
            out.push('⌥');
        }
        if parsed.modifiers.shift {
            out.push('⇧');
        }
        if parsed.modifiers.platform {
            out.push('⌘');
        }
        out.push_str(&key);
        out
    } else {
        let mut parts: Vec<String> = Vec::new();
        if parsed.modifiers.control {
            parts.push("Ctrl".into());
        }
        if parsed.modifiers.alt {
            parts.push("Alt".into());
        }
        if parsed.modifiers.shift {
            parts.push("Shift".into());
        }
        if parsed.modifiers.platform {
            parts.push("Win".into());
        }
        parts.push(key);
        parts.join(" + ")
    }
}

/// 当前平台的默认展示风格：macOS 用符号，其余用文字组合。
pub(crate) fn format_keystroke_label_default(source: &str) -> String {
    format_keystroke_label(source, cfg!(target_os = "macos"))
}

/// 检测 `normalized` 是否被其它项的生效键位占用，返回冲突规格。
pub(crate) fn find_conflict<'a>(
    effective: &BTreeMap<&'static str, Vec<String>>,
    self_id: &str,
    normalized: &str,
) -> Option<&'static WindowShortcutSpec> {
    for spec in WINDOW_SHORTCUTS {
        if spec.id == self_id {
            continue;
        }
        if effective
            .get(spec.id)
            .is_some_and(|keys| keys.iter().any(|key| key == normalized))
        {
            return Some(spec);
        }
    }
    None
}

// —— 动作构造与安装 / 热重绑 ——

/// 构造规格对应的 GPUI 动作（与 `lib.rs` 原绑定逐项一致）。
pub(crate) fn action_for(id: &str) -> Option<Box<dyn gpui::Action>> {
    use crate::ui_actions as ua;
    let boxed: Box<dyn gpui::Action> = match id {
        "new-session" => Box::new(ws::NewPanel),
        "new-session-pinned" => Box::new(ws::NewPanelInPinnedDirectory),
        "fork-session" => Box::new(ws::ForkPanel),
        "new-terminal" => Box::new(ws::NewTerminal),
        "close-panel" => Box::new(ua::ClosePanel),
        "rename-session" => Box::new(ws::RenameSession),
        "focus-previous-panel" => Box::new(ws::FocusPrevious),
        "quit-app" => Box::new(ws::Quit),
        "focus-left" => Box::new(ws::FocusLeft),
        "focus-right" => Box::new(ws::FocusRight),
        "focus-down" => Box::new(ws::FocusDown),
        "focus-up" => Box::new(ws::FocusUp),
        "focus-first-panel" => Box::new(ws::FocusFirst),
        "focus-last-panel" => Box::new(ws::FocusLast),
        "move-panel-left" => Box::new(ws::MovePanelLeft),
        "move-panel-right" => Box::new(ws::MovePanelRight),
        "move-panel-up" => Box::new(ws::MovePanelUp),
        "move-panel-down" => Box::new(ws::MovePanelDown),
        "move-panel-to-first" => Box::new(ws::MovePanelToFirst),
        "move-panel-to-last" => Box::new(ws::MovePanelToLast),
        "toggle-sidebar" => Box::new(ws::ToggleSidebar),
        "open-settings" => Box::new(crate::ui_actions::OpenSettings),
        "toggle-overview" => Box::new(ws::ToggleOverview),
        "cycle-width" => Box::new(ws::CycleWidth),
        "maximize-width" => Box::new(ws::MaximizeWidth),
        "width-preset-1" => Box::new(ws::WidthPreset1),
        "width-preset-2" => Box::new(ws::WidthPreset2),
        "width-preset-3" => Box::new(ws::WidthPreset3),
        "width-preset-4" => Box::new(ws::WidthPreset4),
        "zoom-in" => Box::new(ua::ZoomIn),
        "zoom-out" => Box::new(ua::ZoomOut),
        "reset-zoom" => Box::new(ua::ResetZoom),
        "cycle-theme" => Box::new(ws::CycleTheme),
        "toggle-wallpaper" => Box::new(ws::ToggleWallpaper),
        "prev-wallpaper" => Box::new(ws::PrevWallpaper),
        "next-wallpaper" => Box::new(ws::NextWallpaper),
        "toggle-hints" => Box::new(ws::ToggleHints),
        "toggle-showcase" => Box::new(ws::ToggleShowcase),
        "toggle-voice" => Box::new(crate::panel::voice::ToggleVoice),
        "toggle-jarvis" => Box::new(crate::panel::jarvis::ToggleJarvis),
        "open-orchestration" => Box::new(ws::OpenOrchestration),
        "new-help-session" => Box::new(ws::NewHelpSession),
        "open-folder" => Box::new(ws::OpenFolder),
        "open-gmail" => Box::new(ws::OpenGmail),
        "open-todoist" => Box::new(ws::OpenTodoist),
        "open-resume" => Box::new(ua::OpenResume),
        "toggle-onboarding-simulator" => Box::new(ua::ToggleOnboardingSimulator),
        _ => return None,
    };
    Some(boxed)
}

/// 是否为窗口快捷键动作（供设置弹窗拦截器分流，零 keymap 污染）。
pub(crate) fn is_window_shortcut_action(name: &str) -> bool {
    static NAMES: OnceLock<HashSet<&'static str>> = OnceLock::new();
    let names = NAMES.get_or_init(|| {
        WINDOW_SHORTCUTS
            .iter()
            .filter_map(|s| action_for(s.id).map(|a| a.name()))
            .collect()
    });
    // action.name() 返回 &'static str 的借用形式与缓存类型一致比对按字符串相等。
    names.iter().any(|cached| *cached == name)
}

/// 已安装的窗口绑定记录：键位串、动作名（供 Unbind 精确匹配）、上下文、
/// 以及该条目是否由本模块亲自绑定（macOS 的 `open-settings` 默认键由
/// 应用菜单绑定，记录为伪条目以便用户改键时用 Unbind 将其撤下）。
#[derive(Default)]
pub(crate) struct InstalledWindowBindings {
    entries: Vec<InstalledEntry>,
}

#[derive(Clone, PartialEq, Eq)]
struct InstalledEntry {
    keystroke: String,
    action_name: String,
    context: Option<String>,
    /// 菜单自有伪条目（尚未由本模块亲自绑定）时为 true。
    pseudo: bool,
}

impl gpui::Global for InstalledWindowBindings {}

fn menu_owns_open_settings_default(spec: &WindowShortcutSpec, config: &KeybindingsConfig) -> bool {
    spec.id == "open-settings"
        && cfg!(any(target_os = "macos", test))
        && !config.is_customized(spec.id)
}

fn boxed_binding(
    keystroke: &str,
    action: Box<dyn gpui::Action>,
    context: Option<&str>,
) -> KeyBinding {
    let predicate = context.map(|context| {
        std::rc::Rc::new(gpui::KeyBindingContextPredicate::parse(context).unwrap())
    });
    KeyBinding::load(
        keystroke,
        action,
        predicate,
        false,
        None,
        &gpui::DummyKeyboardMapper,
    )
    .expect("window shortcut keystroke must parse")
}

fn build_entries(
    config: &KeybindingsConfig,
    bind_pseudo_open_settings: bool,
    bind: &mut dyn FnMut(KeyBinding),
) -> Vec<InstalledEntry> {
    let mut entries = Vec::new();
    for spec in WINDOW_SHORTCUTS {
        let Some(action) = action_for(spec.id) else {
            continue;
        };
        let action_name = action.name().to_owned();
        let pseudo = menu_owns_open_settings_default(spec, config);
        for keystroke in effective_keystrokes(spec, config) {
            let already = entries.iter().any(|entry: &InstalledEntry| {
                entry.keystroke == keystroke && entry.action_name == action_name
            });
            if already {
                continue;
            }
            if !pseudo || bind_pseudo_open_settings {
                bind(boxed_binding(
                    &keystroke,
                    action.boxed_clone(),
                    spec.context,
                ));
            }
            entries.push(InstalledEntry {
                keystroke,
                action_name: action_name.clone(),
                context: spec.context.map(str::to_owned),
                pseudo: pseudo && !bind_pseudo_open_settings,
            });
        }
    }
    entries
}

/// 首次安装全部窗口绑定并记录生效清单。
pub(crate) fn install_window_shortcuts(cx: &mut App, config: &KeybindingsConfig) {
    let mut bindings: Vec<KeyBinding> = Vec::new();
    // 首次安装不绑菜单自有默认键（cmd-, / ctrl-, 由应用菜单绑定，重复绑定会双发）。
    let entries = build_entries(config, false, &mut |binding| bindings.push(binding));
    cx.bind_keys(bindings);
    cx.set_global(InstalledWindowBindings { entries });
}

/// 安全热重绑：对旧清单逐条追加 `Unbind`，再追加新清单的绑定。
/// keymap 只增不清空，宿主与非窗口绑定完整保留；新条目后追加而先生效。
pub(crate) fn rebind_window_shortcuts(cx: &mut App, config: &KeybindingsConfig) {
    let previous: Vec<InstalledEntry> = match cx.try_global::<InstalledWindowBindings>() {
        Some(installed) => installed.entries.clone(),
        None => Vec::new(),
    };
    // 菜单自有默认键（open-settings 的 cmd-, / ctrl-,）在首次安装时仅记录伪条目；
    // 一旦它被 Unbind 撤下（或此前被用户改键撤下），必须由本模块亲自重绑，
    // 否则菜单默认键热重绑后永久丢失。
    let bind_pseudo = spec_by_id("open-settings")
        .and_then(|spec| action_for(spec.id))
        .is_some_and(|action| {
            let name = action.name();
            previous.iter().any(|entry| entry.action_name == name)
        });
    let mut bindings: Vec<KeyBinding> = Vec::new();
    let entries = build_entries(config, bind_pseudo, &mut |binding| bindings.push(binding));
    // 新旧清单一致且非首次接管菜单伪条目时早退，零增长。
    if entries == previous && entries.iter().all(|entry| !entry.pseudo) {
        return;
    }
    if !previous.is_empty() {
        let unbinds: Vec<KeyBinding> = previous
            .iter()
            .map(|entry| {
                boxed_binding(
                    &entry.keystroke,
                    Box::new(gpui::Unbind(entry.action_name.clone().into())),
                    entry.context.as_deref(),
                )
            })
            .collect();
        cx.bind_keys(unbinds);
    }
    cx.bind_keys(bindings);
    cx.set_global(InstalledWindowBindings { entries });
    crate::reassert_component_keys(cx);
}

/// 从磁盘新鲜读取配置并热重绑（设置弹窗修改/重置后调用）。
pub(crate) fn rebind_workspace_keys(cx: &mut App) {
    let config = crate::config::load_keybindings();
    rebind_window_shortcuts(cx, &config);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::KeybindingsConfig;
    use std::collections::BTreeMap as Map;

    fn config_with(pairs: &[(&str, &str)]) -> KeybindingsConfig {
        KeybindingsConfig {
            overrides: pairs
                .iter()
                .map(|(id, value)| (id.to_string(), value.to_string()))
                .collect(),
        }
    }

    #[test]
    fn every_spec_has_a_real_action() {
        for spec in WINDOW_SHORTCUTS {
            assert!(action_for(spec.id).is_some(), "missing action for {}", spec.id);
        }
        let mut ids: Vec<&str> = WINDOW_SHORTCUTS.iter().map(|spec| spec.id).collect();
        let total = ids.len();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), total, "duplicate shortcut ids");
        assert!(total >= 40, "expected broad coverage, got {total}");
    }

    #[test]
    fn all_default_keystrokes_parse_and_validate() {
        for spec in WINDOW_SHORTCUTS {
            for key in default_keystrokes(spec) {
                assert!(
                    validate_keystroke_str(&key).is_ok(),
                    "default {} -> {key} must validate",
                    spec.id
                );
            }
        }
    }

    #[test]
    fn open_settings_defaults_are_platform_correct() {
        let spec = spec_by_id("open-settings").unwrap();
        let defaults = default_keystrokes(spec);
        if cfg!(target_os = "macos") {
            assert!(defaults.contains(&"cmd-,".to_string()), "{defaults:?}");
        } else {
            assert!(defaults.contains(&"ctrl-,".to_string()), "{defaults:?}");
        }
    }

    #[test]
    fn bare_keys_are_rejected_but_chords_and_fkeys_pass() {
        for bad in [
            "a", "1", "space", "enter", "backspace", "escape", "left", "tab", "shift-a", "ctrl",
        ] {
            assert!(validate_keystroke_str(bad).is_err(), "{bad} must be rejected");
        }
        for good in [
            "ctrl-a",
            "ctrl-shift-v",
            "alt-f4",
            "super-n",
            "cmd-,",
            "ctrl-alt-enter",
            "super-space",
            "f1",
            "F12",
            "ctrl--",
            "super-;",
            "ctrl-=",
        ] {
            assert!(validate_keystroke_str(good).is_ok(), "{good} must pass");
        }
    }

    #[test]
    fn normalization_unifies_spellings() {
        assert_eq!(normalize_keystroke_str("CTRL-Shift-V").as_deref(), Some("ctrl-shift-v"));
        assert_eq!(normalize_keystroke_str("cmd-n"), normalize_keystroke_str("super-n"));
        assert_eq!(normalize_keystroke_str("ctrl-="), normalize_keystroke_str("Ctrl-="));
    }

    #[test]
    fn labels_are_human_readable() {
        assert_eq!(format_keystroke_label("ctrl-shift-v", false), "Ctrl + Shift + V");
        assert_eq!(format_keystroke_label("super-n", false), "Win + N");
        assert_eq!(format_keystroke_label("ctrl-shift-v", true), "⌃⇧V");
        assert_eq!(format_keystroke_label("cmd-,", true), "⌘,");
        assert_eq!(format_keystroke_label("f1", false), "F1");
    }

    #[test]
    fn effective_falls_back_and_disables() {
        let spec = spec_by_id("new-session").unwrap();
        let none = config_with(&[]);
        assert_eq!(effective_keystrokes(spec, &none), default_keystrokes(spec));
        let as_default = config_with(&[("new-session", "default")]);
        assert_eq!(effective_keystrokes(spec, &as_default), default_keystrokes(spec));
        let disabled = config_with(&[("new-session", "none")]);
        assert!(effective_keystrokes(spec, &disabled).is_empty());
        let custom = config_with(&[("new-session", "ctrl-alt-n")]);
        assert_eq!(effective_keystrokes(spec, &custom), vec!["ctrl-alt-n".to_string()]);
        // 非法配置回退默认，绝不 panic。
        let invalid = config_with(&[("new-session", "a")]);
        assert_eq!(effective_keystrokes(spec, &invalid), default_keystrokes(spec));
    }

    #[test]
    fn conflicts_are_detected_against_effective_map() {
        let config = config_with(&[("new-session", "ctrl-alt-n")]);
        let effective = effective_map(&config);
        let hit = find_conflict(&effective, "close-panel", "ctrl-alt-n").unwrap();
        assert_eq!(hit.id, "new-session");
        assert_eq!(hit.name, "New session");
        // 自身不算冲突。
        assert!(find_conflict(&effective, "new-session", "ctrl-alt-n").is_none());
        // 默认占用同样可检出（new-terminal 的 super-t 仍是默认）。
        assert!(find_conflict(&effective, "close-panel", "super-t").is_some());
        assert!(find_conflict(&effective, "close-panel", "ctrl-alt-9").is_none());
    }

    #[test]
    fn category_coverage_counts() {
        let count = |category: ShortcutCategory| {
            WINDOW_SHORTCUTS
                .iter()
                .filter(|spec| spec.category == category)
                .count()
        };
        assert!(count(Session) >= 7);
        assert!(count(Window) >= 18);
        assert!(count(View) >= 8);
        assert!(count(Tools) >= 8);
    }

    #[test]
    fn host_reserved_keys_are_rejected_with_reserved_host_error() {
        // src/main.rs 宿主保留：Ctrl+R / Ctrl+Shift+R / F6（全平台）。
        for reserved in ["ctrl-r", "CTRL-r", "ctrl-shift-r", "CTRL-SHIFT-R", "f6", "F6"] {
            assert_eq!(
                validate_keystroke_str(reserved),
                Err("reserved_host"),
                "{reserved} must be rejected as host-reserved"
            );
        }
        assert!(is_host_reserved_keystroke(true, false, false, false, false, "r"));
        assert!(is_host_reserved_keystroke(true, false, true, false, false, "R"));
        assert!(is_host_reserved_keystroke(false, false, false, false, false, "f6"));
        assert!(!is_host_reserved_keystroke(true, true, false, false, false, "r"));
        assert!(!is_host_reserved_keystroke(false, false, false, true, false, "r"));
        // shift-f6 放行（仅裸 f6 为宿主保留键）。
        assert!(!is_host_reserved_keystroke(false, false, true, false, false, "f6"));
        assert_eq!(validate_keystroke_str("shift-f6"), Ok(()));
        assert_eq!(validate_recorded(&gpui::Keystroke::parse("shift-f6").unwrap()), Ok(()));
        // 近似但不同的组合不属于宿主保留键。
        for allowed in ["ctrl-alt-r", "super-r", "alt-r", "ctrl-f6", "f5"] {
            assert!(validate_keystroke_str(allowed).is_ok(), "{allowed} must pass");
        }
        // 录制路径同样拒绝。
        let parsed = gpui::Keystroke::parse("ctrl-r").unwrap();
        assert_eq!(validate_recorded(&parsed), Err("reserved_host"));
    }

    #[test]
    fn reserved_override_falls_back_to_default() {
        let spec = spec_by_id("toggle-sidebar").unwrap();
        let config = config_with(&[("toggle-sidebar", "ctrl-r")]);
        assert_eq!(effective_keystrokes(spec, &config), default_keystrokes(spec));
        let config = config_with(&[("toggle-sidebar", "f6")]);
        assert_eq!(effective_keystrokes(spec, &config), default_keystrokes(spec));
    }

    #[test]
    fn macos_legacy_defaults_present_in_spec_data() {
        // HEAD lib.rs：macOS 专属 cmd-'（NewPanel），全平台 ctrl-alt-up/down（FocusUp/Down）。
        let new_session = spec_by_id("new-session").unwrap();
        assert!(new_session.defaults_mac.contains(&"cmd-'"), "{:?}", new_session.defaults_mac);
        assert!(new_session.defaults_mac.contains(&"cmd-n"));
        for (id, key) in [("focus-up", "ctrl-alt-up"), ("focus-down", "ctrl-alt-down")] {
            let spec = spec_by_id(id).unwrap();
            assert!(spec.defaults.contains(&key), "{id} base defaults must include {key}");
            assert!(
                default_keystrokes(spec).contains(&key.to_string()),
                "{id} effective defaults on this platform must include {key}"
            );
        }
    }

    #[gpui::test]
    fn multi_context_bindings_survive_window_rebind_and_reset(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            crate::bind_workspace_keys(cx);
            crate::input::bind_keys(cx);
        });
        let names = |cx: &mut gpui::TestAppContext, keys: &str, contexts: &[&str]| -> Vec<String> {
            cx.update(|cx| {
                let parsed = gpui::Keystroke::parse(keys).unwrap();
                let contexts: Vec<gpui::KeyContext> = contexts
                    .iter()
                    .map(|name| gpui::KeyContext::parse(name).unwrap())
                    .collect();
                let (bindings, _) = cx
                    .key_bindings()
                    .borrow()
                    .bindings_for_input(&[parsed], &contexts);
                bindings.iter().map(|b| b.action().name().to_owned()).collect()
            })
        };
        let assert_all = |cx: &mut gpui::TestAppContext| {
            let chat = &["ChatPanel", "PromptInput"];
            let ctrl_b = names(cx, "ctrl-b", chat);
            assert!(ctrl_b.first().is_some_and(|n| n.ends_with("BackgroundRunningTool")), "{ctrl_b:?}");
            assert!(ctrl_b.get(1).is_some_and(|n| n.ends_with("MoveWordLeft")), "{ctrl_b:?}");
            assert!(!ctrl_b.first().is_some_and(|n| n.ends_with("ToggleSidebar")) && !ctrl_b.get(1).is_some_and(|n| n.ends_with("ToggleSidebar")), "{ctrl_b:?}");
            let csv = names(cx, "ctrl-shift-v", chat);
            assert!(csv.iter().any(|n| n.ends_with("ToggleVoice")), "{csv:?}");
            assert!(names(cx, "alt-shift-left", chat).first().is_some_and(|n| n.ends_with("SelectWordLeft")));
            assert!(names(cx, "alt-shift-right", chat).first().is_some_and(|n| n.ends_with("SelectWordRight")));
            assert!(names(cx, "backspace", chat).iter().any(|n| n.contains("Backspace")));
            assert!(names(cx, "ctrl-shift-v", &["Terminal"]).first().is_some_and(|n| n.ends_with("Paste")));
            assert!(names(cx, "ctrl-shift-c", &["Terminal"]).first().is_some_and(|n| n.ends_with("Copy")));
            assert!(is_window_shortcut_action(action_for("toggle-voice").unwrap().name()));
            assert!(!is_window_shortcut_action("terminal::Paste"));
        };
        assert_all(cx);
        // 把全局窗口键 toggle-sidebar 改绑到 ctrl-shift-v：Terminal/ChatPanel 子上下文绝不被抢占。
        let custom = config_with(&[("toggle-sidebar", "ctrl-shift-v")]);
        cx.update(|cx| rebind_window_shortcuts(cx, &custom));
        assert_all(cx);
        // 重置回默认。
        cx.update(|cx| rebind_window_shortcuts(cx, &KeybindingsConfig::default()));
        assert_all(cx);
        // shift-f6 可录制生效（内存配置验证 effective + 重绑后键位表命中）。
        let f6cfg = config_with(&[("toggle-sidebar", "shift-f6")]);
        let spec = spec_by_id("toggle-sidebar").unwrap();
        assert_eq!(effective_keystrokes(spec, &f6cfg), vec!["shift-f6".to_string()]);
        cx.update(|cx| rebind_window_shortcuts(cx, &f6cfg));
        assert!(names(cx, "shift-f6", &[]).iter().any(|n| n.ends_with("ToggleSidebar")));
        cx.update(|cx| rebind_window_shortcuts(cx, &KeybindingsConfig::default()));
        assert_all(cx);
    }

    #[gpui::test]
    fn open_settings_menu_default_survives_rebind(cx: &mut gpui::TestAppContext) {
        let default = KeybindingsConfig::default();
        let spec = spec_by_id("open-settings").unwrap();
        let menu_key = default_keystrokes(spec)[0].clone();
        cx.update(|cx| {
            // 模拟应用菜单持有的默认键绑定。
            cx.bind_keys([KeyBinding::new(&menu_key, crate::ui_actions::OpenSettings, None)]);
            install_window_shortcuts(cx, &default);
        });
        let has = |cx: &mut gpui::TestAppContext, keys: &str| -> bool {
            cx.update(|cx| {
                let parsed = gpui::Keystroke::parse(keys).unwrap();
                let keymap = cx.key_bindings();
                let (bindings, _) = keymap.borrow().bindings_for_input(&[parsed], &[]);
                !bindings.is_empty()
            })
        };
        assert!(has(cx, &menu_key), "menu default present after install");
        // 未定制的热重绑：伪条目被 Unbind 后必须由本模块重绑恢复。
        cx.update(|cx| rebind_window_shortcuts(cx, &default));
        assert!(has(cx, &menu_key), "menu default must survive rebind");
        // 改键：默认键失效、新键生效；重置回默认：默认键再次生效。
        let custom = config_with(&[("open-settings", "ctrl-alt-,")]);
        cx.update(|cx| rebind_window_shortcuts(cx, &custom));
        assert!(!has(cx, &menu_key));
        assert!(has(cx, "ctrl-alt-,"));
        cx.update(|cx| rebind_window_shortcuts(cx, &default));
        assert!(has(cx, &menu_key), "menu default must be restored after reset");
    }

    #[gpui::test]
    fn hot_rebind_kills_old_key_keeps_host_and_non_window_bindings(
        cx: &mut gpui::TestAppContext,
    ) {
        gpui::actions!(window_shortcuts_test_host, [ReloadHost]);
        cx.update(|cx| {
            // 宿主绑定（主程序 Ctrl+R）与一条非窗口绑定。
            cx.bind_keys([
                KeyBinding::new("ctrl-r", ReloadHost, None),
                KeyBinding::new("ctrl-shift-r", ReloadHost, None),
            ]);
            install_window_shortcuts(cx, &KeybindingsConfig::default());
        });
        let has = |cx: &mut gpui::TestAppContext, keys: &str| -> bool {
            cx.update(|cx| {
                let parsed = gpui::Keystroke::parse(keys).unwrap();
                let (bindings, _) = cx
                    .key_bindings()
                    .borrow()
                    .bindings_for_input(&[parsed], &[]);
                !bindings.is_empty()
            })
        };
        assert!(has(cx, "ctrl-r"), "host binding present before rebind");
        assert!(has(cx, "super-b"), "default sidebar chord present");

        let custom = config_with(&[("toggle-sidebar", "ctrl-alt-b"), ("zoom-in", "none")]);
        cx.update(|cx| rebind_window_shortcuts(cx, &custom));

        assert!(has(cx, "ctrl-r"), "host binding survives hot rebind");
        assert!(has(cx, "ctrl-alt-b"), "new chord active after rebind");
        assert!(!has(cx, "super-b"), "old default chord no longer fires");
        assert!(!has(cx, "ctrl-="), "disabled zoom-in default no longer fires");

        // 动作级核对：ZoomIn 无绑定（被禁用），ToggleSidebar 仍有新键绑定。
        cx.update(|cx| {
            let keymap = cx.key_bindings();
            let keymap = keymap.borrow();
            assert!(keymap.bindings_for_action(&ws::ToggleSidebar).count() >= 1);
            assert_eq!(keymap.bindings_for_action(&crate::ui_actions::ZoomIn).count(), 0);
            let _ = Map::<String, String>::new();
        });
    }
}
