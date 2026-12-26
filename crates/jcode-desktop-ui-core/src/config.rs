//! Persisted user configuration for Jcode Desktop.

use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs,
    path::PathBuf,
    sync::OnceLock,
    time::Duration,
};
#[cfg(not(any(test, feature = "test-support")))]
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

pub const MIN_TEXT_SCALE: f32 = 0.75;
pub const MAX_TEXT_SCALE: f32 = 2.5;
pub const DEFAULT_TEXT_SCALE: f32 = 1.0;
pub const TEXT_SCALE_STEP: f32 = 0.1;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default)]
pub struct DesktopConfig {
    pub appearance: AppearanceConfig,
    pub workspace: WorkspaceConfig,
    pub terminal: TerminalConfig,
    pub sounds: SoundsConfig,
    pub voice: VoiceConfig,
    pub display: DisplayConfig,
    pub wallpaper: crate::wallpaper::WallpaperConfig,
    /// User-customized window shortcuts (`[desktop.keybindings]`).
    #[serde(default)]
    pub keybindings: KeybindingsConfig,
    /// Global shortcut to show/hide the main window.
    /// `None` = platform default; `Some("")` = explicitly disabled.
    #[serde(default)]
    pub global_toggle_window_hotkey: Option<String>,
}

pub const DEFAULT_GLOBAL_TOGGLE_WINDOW_HOTKEY_WINDOWS: &str = "ctrl-alt-o";
pub const DEFAULT_GLOBAL_TOGGLE_WINDOW_HOTKEY_MACOS: &str = "ctrl-cmd-i";

/// Parsed global hotkey representation shared by config validation, UI display,
/// and the native `global-hotkey` host registration.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedGlobalHotkey {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub super_key: bool,
    pub key: String,
}

impl ParsedGlobalHotkey {
    pub fn is_function_key(&self) -> bool {
        self.key
            .strip_prefix('f')
            .and_then(|n| n.parse::<u32>().ok())
            .is_some_and(|n| (1..=24).contains(&n))
    }

    pub fn canonical_string_for(&self, mac_style: bool) -> String {
        let mut parts: Vec<&str> = Vec::new();
        if self.ctrl {
            parts.push("ctrl");
        }
        if self.alt {
            parts.push("alt");
        }
        if self.shift {
            parts.push("shift");
        }
        if self.super_key {
            parts.push(if mac_style { "cmd" } else { "super" });
        }
        parts.push(&self.key);
        parts.join("-")
    }

    pub fn canonical_string(&self) -> String {
        self.canonical_string_for(cfg!(target_os = "macos"))
    }
}

pub fn default_global_toggle_window_hotkey_for(windows: bool) -> &'static str {
    if windows {
        DEFAULT_GLOBAL_TOGGLE_WINDOW_HOTKEY_WINDOWS
    } else {
        DEFAULT_GLOBAL_TOGGLE_WINDOW_HOTKEY_MACOS
    }
}

pub fn default_global_toggle_window_hotkey() -> &'static str {
    default_global_toggle_window_hotkey_for(cfg!(target_os = "windows"))
}

fn canonical_global_key_name(raw: &str) -> Option<String> {
    let lower = raw.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return None;
    }
    if lower.len() == 1 {
        let ch = lower.chars().next()?;
        if ch.is_ascii_lowercase() || ch.is_ascii_digit() {
            return Some(lower);
        }
        return match ch {
            '-' | '=' | '[' | ']' | '\\' | ';' | '\'' | ',' | '.' | '/' | '`' => Some(lower),
            _ => None,
        };
    }
    if let Some(rest) = lower.strip_prefix('f') {
        if let Ok(n) = rest.parse::<u32>() {
            if (1..=24).contains(&n) {
                return Some(format!("f{n}"));
            }
        }
    }
    let normalized = match lower.as_str() {
        "space" | "spacebar" => "space",
        "tab" => "tab",
        "enter" | "return" => "enter",
        "escape" | "esc" => "escape",
        "backspace" => "backspace",
        "delete" | "del" => "delete",
        "insert" | "ins" => "insert",
        "home" => "home",
        "end" => "end",
        "pageup" | "pgup" => "pageup",
        "pagedown" | "pgdn" => "pagedown",
        "up" | "arrowup" => "up",
        "down" | "arrowdown" => "down",
        "left" | "arrowleft" => "left",
        "right" | "arrowright" => "right",
        "minus" => "-",
        "equal" => "=",
        "bracketleft" => "[",
        "bracketright" => "]",
        "backslash" => "\\",
        "semicolon" => ";",
        "quote" => "'",
        "comma" => ",",
        "period" => ".",
        "slash" => "/",
        "backquote" | "grave" => "`",
        _ => return None,
    };
    Some(normalized.to_owned())
}

/// Parse and validate a global hotkey string matching `ShortcutRecorderModal`
/// output (e.g. `"ctrl-alt-o"`, `"ctrl-cmd-i"`, `"f9"`). Non-function keys
/// must include at least one primary modifier (`ctrl`, `alt`, or `super`/`cmd`).
pub fn parse_global_hotkey_spec(spec: &str) -> Result<ParsedGlobalHotkey, &'static str> {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return Err("empty");
    }
    let mut ctrl = false;
    let mut alt = false;
    let mut shift = false;
    let mut super_key = false;
    let mut key: Option<String> = None;

    // Split on '-' or '+' while preserving a literal '-' key when trailing.
    let mut tokens: Vec<&str> = Vec::new();
    let lower = trimmed.to_ascii_lowercase();
    if let Some(prefix) = lower.strip_suffix("--") {
        tokens.extend(prefix.split(['-', '+']).filter(|t| !t.is_empty()));
        tokens.push("-");
    } else if let Some(prefix) = lower.strip_suffix("+-") {
        tokens.extend(prefix.split(['-', '+']).filter(|t| !t.is_empty()));
        tokens.push("-");
    } else {
        tokens.extend(lower.split(['-', '+']).filter(|t| !t.is_empty()));
    }

    if tokens.is_empty() {
        return Err("empty");
    }

    for token in tokens {
        match token {
            "ctrl" | "control" => ctrl = true,
            "alt" | "option" | "opt" => alt = true,
            "shift" => shift = true,
            "super" | "cmd" | "command" | "win" | "meta" | "platform" => super_key = true,
            "fn" | "function" | "dead" => return Err("unsupported_modifier"),
            other => {
                if key.is_some() {
                    return Err("multiple_keys");
                }
                let canonical = canonical_global_key_name(other).ok_or("unsupported_key")?;
                key = Some(canonical);
            }
        }
    }

    let key = key.ok_or("missing_key")?;
    let parsed = ParsedGlobalHotkey {
        ctrl,
        alt,
        shift,
        super_key,
        key,
    };
    if parsed.key == "escape" && !parsed.ctrl && !parsed.alt && !parsed.super_key && !parsed.shift {
        return Err("escape");
    }
    if !parsed.is_function_key() && !parsed.ctrl && !parsed.alt && !parsed.super_key {
        return Err("modifier_required");
    }
    Ok(parsed)
}

pub fn normalize_global_hotkey_spec(spec: &str) -> Result<String, &'static str> {
    parse_global_hotkey_spec(spec).map(|parsed| parsed.canonical_string())
}

/// Resolve the effective global toggle-window hotkey spec:
/// - `None` => platform default
/// - `Some("")` (or whitespace) => `None` (explicitly disabled)
/// - `Some(custom)` => normalized custom chord string
pub fn effective_global_toggle_window_hotkey(spec: Option<&str>) -> Option<String> {
    match spec {
        None => Some(default_global_toggle_window_hotkey().to_owned()),
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(
                    normalize_global_hotkey_spec(trimmed)
                        .unwrap_or_else(|_| trimmed.to_ascii_lowercase()),
                )
            }
        }
    }
}

fn display_global_key_name(key: &str) -> String {
    match key {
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
        "delete" => "Delete".into(),
        "insert" => "Insert".into(),
        "escape" => "Esc".into(),
        single if single.len() == 1 => single.to_ascii_uppercase(),
        other if other.starts_with('f') && other[1..].chars().all(|c| c.is_ascii_digit()) => {
            other.to_ascii_uppercase()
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

pub fn format_global_hotkey_label_for(spec: &str, mac_symbols: bool) -> String {
    let Ok(parsed) = parse_global_hotkey_spec(spec) else {
        return spec.trim().to_owned();
    };
    let key = display_global_key_name(&parsed.key);
    if mac_symbols {
        let mut out = String::new();
        if parsed.ctrl {
            out.push('⌃');
        }
        if parsed.alt {
            out.push('⌥');
        }
        if parsed.shift {
            out.push('⇧');
        }
        if parsed.super_key {
            out.push('⌘');
        }
        out.push_str(&key);
        out
    } else {
        let mut parts: Vec<String> = Vec::new();
        if parsed.ctrl {
            parts.push("Ctrl".into());
        }
        if parsed.alt {
            parts.push("Alt".into());
        }
        if parsed.shift {
            parts.push("Shift".into());
        }
        if parsed.super_key {
            parts.push("Win".into());
        }
        parts.push(key);
        parts.join(" + ")
    }
}

pub fn format_global_hotkey_label(spec: Option<&str>) -> String {
    match effective_global_toggle_window_hotkey(spec) {
        Some(chord) => format_global_hotkey_label_for(&chord, cfg!(target_os = "macos")),
        None => String::new(),
    }
}

/// Background microphone access and physical input devices require explicit opt-in.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct VoiceConfig {
    pub global_hold: bool,
    /// Explicit keyboard paths only. An empty list must never discover all devices.
    pub global_devices: Vec<PathBuf>,
    /// Working directory for the window Shift+Copilot opens. Unset inherits.
    pub spawn_working_dir: Option<PathBuf>,
}

/// Desktop feedback is opt-in and independent of the terminal client's bell.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct SoundsConfig {
    pub enabled: bool,
}

/// User-customized window shortcuts, flattened as `id = keystroke` pairs
/// under `[desktop.keybindings]`. An absent id, an empty value, or
/// `"default"` means the built-in default applies. `"none"` / `"unbound"`
/// disables that shortcut entirely (used when a recorded chord replaces the
/// binding that previously owned it).
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default)]
pub struct KeybindingsConfig {
    #[serde(flatten)]
    pub overrides: BTreeMap<String, String>,
}

impl KeybindingsConfig {
    /// Raw override for `id`, if any entry exists for it.
    pub fn raw_override(&self, id: &str) -> Option<&str> {
        self.overrides.get(id).map(|value| value.trim())
    }

    /// Whether `id` carries a real customization (a chord, or an explicit
    /// disable). Empty and `"default"` entries do not count.
    pub fn is_customized(&self, id: &str) -> bool {
        matches!(self.raw_override(id), Some(value) if !value.is_empty() && !value.eq_ignore_ascii_case("default"))
    }

    pub fn customized_count(&self) -> usize {
        self.overrides
            .keys()
            .filter(|id| self.is_customized(id))
            .count()
    }

    /// Drop empty keys and empty/`"default"` values so the in-memory map only
    /// holds real customizations after `normalize`.
    fn normalize(&mut self) {
        self.overrides.retain(|id, value| {
            let value = value.trim();
            !id.trim().is_empty() && !value.is_empty() && !value.eq_ignore_ascii_case("default")
        });
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default)]
pub struct AppearanceConfig {
    /// Overall workspace presentation.
    pub layout_mode: LayoutMode,
    /// Built-in color theme. Missing or unknown names fall back to Pure Black.
    pub theme: String,
    /// UI font family. The platform-specific built-in remains the default.
    pub ui_font: Option<String>,
    /// Assistant prose font. Defaults to the UI font, never changes code or input.
    pub ai_font: Option<String>,
    /// Monospace font used by code and terminal panels.
    pub mono_font: Option<String>,
    /// UI language tag (`"zh-CN"` or `"en"`). Unset uses the Chinese release
    /// default; an empty value normalizes to unset.
    pub language: Option<String>,
    /// Global text scale. Values outside 0.75..=2.5 fall back to 1.0.
    pub text_scale: f32,
    /// Disable non-essential workspace motion.
    pub reduce_motion: bool,
    /// Input caret motion preset. Missing in legacy configs defaults to
    /// `SpringLiquid` (fluid spring + liquid trail).
    pub caret_style: CaretStyle,
    /// Caret glide/spring smoothness in `0.0..=1.0`.
    pub caret_smoothness: f32,
    /// Caret liquid stretch/trail strength in `0.0..=1.0`.
    pub caret_trail_strength: f32,
    /// Caret ambient glow strength in `0.0..=1.0`.
    pub caret_glow_strength: f32,
    /// Semantic color overrides. Keys are documented in README.md.
    pub colors: BTreeMap<String, String>,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum LayoutMode {
    Normal,
    #[default]
    FolderTabs,
}

pub const DEFAULT_CARET_SMOOTHNESS: f32 = 0.55;
pub const DEFAULT_CARET_TRAIL_STRENGTH: f32 = 0.55;
pub const DEFAULT_CARET_GLOW_STRENGTH: f32 = 0.0;

/// Recommended `(smoothness, trail_strength, glow_strength)` for a preset.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CaretMotionParams {
    pub smoothness: f32,
    pub trail_strength: f32,
    pub glow_strength: f32,
}

/// Input caret motion preset.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CaretStyle {
    /// Original behaviour: edits snap, short moves glide in 55ms.
    Classic,
    /// A: lightly damped quartic glide.
    SoftGlide,
    /// B: fluid critically damped spring.
    Spring,
    /// C: liquid stretch and trailing ghosts.
    Liquid,
    /// D: warm breathing glow.
    Glow,
    /// B+C: fluid spring plus liquid micro-trail. The default.
    SpringLiquid,
    /// B+D: fluid spring plus warm glow.
    SpringGlow,
}

impl Default for CaretStyle {
    fn default() -> Self {
        Self::SpringLiquid
    }
}

impl CaretStyle {
    pub const ALL: [Self; 7] = [
        Self::Classic,
        Self::SoftGlide,
        Self::Spring,
        Self::Liquid,
        Self::Glow,
        Self::SpringLiquid,
        Self::SpringGlow,
    ];

    pub fn default_params(self) -> CaretMotionParams {
        let (smoothness, trail_strength, glow_strength) = match self {
            Self::Classic => (0.0, 0.0, 0.0),
            Self::SoftGlide => (0.50, 0.0, 0.0),
            Self::Spring => (0.55, 0.0, 0.0),
            Self::Liquid => (0.50, 0.65, 0.0),
            Self::Glow => (0.55, 0.0, 0.65),
            Self::SpringLiquid => (0.55, 0.55, 0.0),
            Self::SpringGlow => (0.60, 0.0, 0.55),
        };
        CaretMotionParams {
            smoothness,
            trail_strength,
            glow_strength,
        }
    }

    /// Whether this preset animates through a spring (others glide or snap).
    pub fn uses_spring(self) -> bool {
        matches!(self, Self::Spring | Self::Liquid | Self::Glow | Self::SpringLiquid | Self::SpringGlow)
    }
}

/// Clamp a caret tuning value to `0.0..=1.0`, rounded to two decimals.
/// Non-finite input falls back to `fallback` (itself clamped).
pub fn normalize_caret_param(value: f32, fallback: f32) -> f32 {
    let fallback = if fallback.is_finite() {
        fallback.clamp(0.0, 1.0)
    } else {
        0.0
    };
    if !value.is_finite() {
        return (fallback * 100.0).round() / 100.0;
    }
    (value.clamp(0.0, 1.0) * 100.0).round() / 100.0
}

/// Live caret + reduced-motion settings snapshot.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CaretMotionSettings {
    pub style: CaretStyle,
    pub smoothness: f32,
    pub trail_strength: f32,
    pub glow_strength: f32,
    pub reduce_motion: bool,
}

impl CaretMotionSettings {
    pub fn from_appearance(appearance: &AppearanceConfig) -> Self {
        Self {
            style: appearance.caret_style,
            smoothness: normalize_caret_param(appearance.caret_smoothness, DEFAULT_CARET_SMOOTHNESS),
            trail_strength: normalize_caret_param(
                appearance.caret_trail_strength,
                DEFAULT_CARET_TRAIL_STRENGTH,
            ),
            glow_strength: normalize_caret_param(
                appearance.caret_glow_strength,
                DEFAULT_CARET_GLOW_STRENGTH,
            ),
            reduce_motion: appearance.reduce_motion,
        }
    }

    pub fn normalized(mut self) -> Self {
        self.smoothness = normalize_caret_param(self.smoothness, DEFAULT_CARET_SMOOTHNESS);
        self.trail_strength =
            normalize_caret_param(self.trail_strength, DEFAULT_CARET_TRAIL_STRENGTH);
        self.glow_strength = normalize_caret_param(self.glow_strength, DEFAULT_CARET_GLOW_STRENGTH);
        self
    }
}

/// Whether quota figures foreground the remaining share or the used share.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum QuotaDisplayMode {
    #[default]
    Remaining,
    Used,
}

impl QuotaDisplayMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Remaining => "remaining",
            Self::Used => "used",
        }
    }

    /// Case-insensitive parse; unknown values fall back to `Remaining`.
    pub fn parse(value: &str) -> Self {
        if value.trim().eq_ignore_ascii_case("used") {
            Self::Used
        } else {
            Self::Remaining
        }
    }
}

impl Serialize for QuotaDisplayMode {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for QuotaDisplayMode {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = String::deserialize(deserializer)?;
        Ok(Self::parse(&value))
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default)]
pub struct WorkspaceConfig {
    /// The optional Jcode account welcome screen was completed or skipped.
    pub account_sign_in_handled: bool,
    /// Selected once from session history, then fixed for Super+Enter / Super+;.
    pub pinned_working_dir: Option<String>,
    /// Default SSH target. Missing or empty means local sessions.
    pub default_remote_host: Option<String>,
    /// Previously used SSH targets, in most-recent-first order.
    pub remote_hosts: Vec<String>,
    pub sidebar: bool,
    pub showcase_keys: bool,
    pub coaching_hints: bool,
    pub session_refresh_seconds: u64,
    /// Show the Jcode account email in the sidebar. Off so a shared or
    /// streamed screen never leaks it.
    pub show_account_email: bool,
    /// Settle horizontal strip scrolling onto the nearest panel edge.
    pub snap_scroll: bool,
    /// Custom project display names keyed by normalized project key.
    pub project_aliases: BTreeMap<String, String>,
    /// Project keys hidden from the sidebar.
    pub hidden_projects: Vec<String>,
    /// Session ids hidden from the sidebar.
    pub hidden_sessions: Vec<String>,
    /// Quota pill/popover entries hidden by the user (account or relay upstream keys).
    pub hidden_quota_entries: Vec<String>,
    /// Whether quota figures foreground remaining or used share.
    pub quota_display_mode: QuotaDisplayMode,
    /// Close the main window to the system tray instead of exiting.
    pub close_to_tray: bool,
    /// Auto-open interactive HTML tool outputs in a popup window on Windows.
    #[serde(default = "default_auto_popup_html")]
    pub auto_popup_html: bool,
}

fn default_auto_popup_html() -> bool {
    true
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default)]
pub struct TerminalConfig {
    pub scrollback_lines: usize,
}

impl Default for DesktopConfig {
    fn default() -> Self {
        Self {
            appearance: AppearanceConfig::default(),
            workspace: WorkspaceConfig::default(),
            terminal: TerminalConfig::default(),
            sounds: SoundsConfig::default(),
            voice: VoiceConfig::default(),
            display: DisplayConfig::default(),
            wallpaper: crate::wallpaper::WallpaperConfig::default(),
            keybindings: KeybindingsConfig::default(),
            global_toggle_window_hotkey: None,
        }
    }
}

impl Default for AppearanceConfig {
    fn default() -> Self {
        Self {
            layout_mode: LayoutMode::default(),
            theme: crate::theme::ThemePreset::default().id().into(),
            ui_font: None,
            ai_font: None,
            mono_font: None,
            language: None,
            text_scale: 1.0,
            reduce_motion: false,
            caret_style: CaretStyle::default(),
            caret_smoothness: DEFAULT_CARET_SMOOTHNESS,
            caret_trail_strength: DEFAULT_CARET_TRAIL_STRENGTH,
            caret_glow_strength: DEFAULT_CARET_GLOW_STRENGTH,
            colors: BTreeMap::new(),
        }
    }
}

impl Default for WorkspaceConfig {
    fn default() -> Self {
        Self {
            account_sign_in_handled: false,
            pinned_working_dir: None,
            default_remote_host: None,
            remote_hosts: Vec::new(),
            sidebar: false,
            showcase_keys: true,
            coaching_hints: true,
            // Listing sessions can touch a very large on-disk index. Live
            // events already update the current workspace immediately, so a
            // slower reconciliation cadence keeps external sessions fresh
            // without continuously competing with UI work.
            session_refresh_seconds: 60,
            show_account_email: false,
            snap_scroll: true,
            project_aliases: BTreeMap::new(),
            hidden_projects: Vec::new(),
            hidden_sessions: Vec::new(),
            hidden_quota_entries: Vec::new(),
            quota_display_mode: QuotaDisplayMode::default(),
            close_to_tray: cfg!(target_os = "windows"),
            auto_popup_html: default_auto_popup_html(),
        }
    }
}

impl Default for TerminalConfig {
    fn default() -> Self {
        Self {
            scrollback_lines: 10_000,
        }
    }
}

impl DesktopConfig {
    fn normalize(mut self) -> Self {
        self.appearance.language = self
            .appearance
            .language
            .as_deref()
            .map(str::trim)
            .filter(|language| !language.is_empty())
            .map(str::to_owned);
        if !self.appearance.text_scale.is_finite()
            || !(MIN_TEXT_SCALE..=MAX_TEXT_SCALE).contains(&self.appearance.text_scale)
        {
            self.appearance.text_scale = DEFAULT_TEXT_SCALE;
        }
        self.appearance.caret_smoothness =
            normalize_caret_param(self.appearance.caret_smoothness, DEFAULT_CARET_SMOOTHNESS);
        self.appearance.caret_trail_strength = normalize_caret_param(
            self.appearance.caret_trail_strength,
            DEFAULT_CARET_TRAIL_STRENGTH,
        );
        self.appearance.caret_glow_strength =
            normalize_caret_param(self.appearance.caret_glow_strength, DEFAULT_CARET_GLOW_STRENGTH);
        self.workspace.session_refresh_seconds =
            self.workspace.session_refresh_seconds.clamp(5, 300);
        self.workspace.pinned_working_dir = self
            .workspace
            .pinned_working_dir
            .as_deref()
            .map(str::trim)
            .filter(|dir| !dir.is_empty())
            .map(str::to_owned);
        self.workspace.default_remote_host = self
            .workspace
            .default_remote_host
            .as_deref()
            .and_then(|host| jcode_desktop_harness::remote_targets::validate_host(host).ok());
        self.workspace.remote_hosts = normalized_remote_hosts(&self.workspace.remote_hosts);
        self.workspace.project_aliases =
            normalized_project_aliases(&self.workspace.project_aliases);
        self.workspace.hidden_projects =
            normalized_hidden_projects(&self.workspace.hidden_projects);
        self.workspace.hidden_sessions =
            normalized_string_list(&self.workspace.hidden_sessions);
        self.workspace.hidden_quota_entries =
            normalized_string_list(&self.workspace.hidden_quota_entries);
        self.workspace.quota_display_mode =
            QuotaDisplayMode::parse(self.workspace.quota_display_mode.as_str());
        self.terminal.scrollback_lines = self.terminal.scrollback_lines.clamp(100, 1_000_000);
        self.keybindings.normalize();
        self.global_toggle_window_hotkey = self.global_toggle_window_hotkey.map(|raw| {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                String::new()
            } else {
                normalize_global_hotkey_spec(trimmed)
                    .unwrap_or_else(|_| trimmed.to_ascii_lowercase())
            }
        });
        self.wallpaper = self.wallpaper.normalize();
        self
    }

    pub fn session_refresh_interval(&self) -> Duration {
        Duration::from_secs(self.workspace.session_refresh_seconds)
    }
}

static CONFIG: OnceLock<DesktopConfig> = OnceLock::new();

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TextAlignment {
    #[default]
    Left,
    Center,
    Right,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ThinkingDisplay {
    Off,
    #[default]
    Full,
    Current,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DiffDisplay {
    Off,
    #[default]
    Inline,
    Full,
    Pinned,
    File,
}

/// Live native chat preferences. Unlike startup configuration, slash-command
/// changes are reflected in the next render without restarting Desktop.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default)]
pub struct DisplayConfig {
    pub alignment: TextAlignment,
    pub compact_notifications: bool,
    pub show_agentgrep_output: bool,
    pub tool_call_details: bool,
    pub thinking_display: ThinkingDisplay,
    pub diff_display: DiffDisplay,
    pub debug_visual: bool,
    pub screenshot_mode: bool,
    /// Fold intermediate reasoning and routine tool calls into compact
    /// Antigravity/OpenCode-style process blocks while keeping active work,
    /// interactive cards, and assistant conclusions clearly visible.
    pub collapse_process: bool,
    /// Show the per-reply technical statistics footer (duration, token usage,
    /// cache hit rate, and tool count) below assistant responses.
    pub show_response_stats: bool,
}

impl DisplayConfig {
    /// Production default for collapsible thinking/tool process blocks.
    pub const fn default_collapse_process_in_app() -> bool {
        true
    }
}

impl Default for DisplayConfig {
    fn default() -> Self {
        Self {
            alignment: TextAlignment::Left,
            compact_notifications: true,
            show_agentgrep_output: false,
            tool_call_details: false,
            thinking_display: ThinkingDisplay::Full,
            diff_display: DiffDisplay::Inline,
            debug_visual: false,
            screenshot_mode: false,
            // Test builds keep inline uncollapsed rows by default so upstream
            // rendering/layout assertions stay intact; dedicated tests opt in.
            collapse_process: if cfg!(any(test, feature = "test-support")) {
                false
            } else {
                Self::default_collapse_process_in_app()
            },
            show_response_stats: false,
        }
    }
}

#[cfg(not(any(test, feature = "test-support")))]
static DISPLAY: OnceLock<std::sync::RwLock<DisplayConfig>> = OnceLock::new();

#[cfg(any(test, feature = "test-support"))]
thread_local! {
    static TEST_DISPLAY: std::cell::RefCell<DisplayConfig> =
        std::cell::RefCell::new(get().display.clone());
}

pub fn display() -> DisplayConfig {
    #[cfg(any(test, feature = "test-support"))]
    {
        TEST_DISPLAY.with(|state| state.borrow().clone())
    }
    #[cfg(not(any(test, feature = "test-support")))]
    {
        DISPLAY
            .get_or_init(|| std::sync::RwLock::new(get().display.clone()))
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

impl DisplayConfig {
    /// Validate first. Invalid input never changes runtime or persisted state.
    pub fn with_setting(&self, key: &str, value: &str) -> Result<Self, String> {
        let mut next = self.clone();
        let boolean = |current: bool| match value {
            "on" | "true" => Ok(true),
            "off" | "false" => Ok(false),
            "toggle" => Ok(!current),
            _ => Err("Expected on, off, or toggle.".to_string()),
        };
        match key {
            "alignment" => {
                next.alignment = match value {
                    "left" => TextAlignment::Left,
                    "center" => TextAlignment::Center,
                    "right" => TextAlignment::Right,
                    _ => return Err("Expected left, center, or right.".into()),
                }
            }
            "thinking_display" => {
                next.thinking_display = match value {
                    "off" => ThinkingDisplay::Off,
                    "full" => ThinkingDisplay::Full,
                    "current" => ThinkingDisplay::Current,
                    _ => return Err("Expected off, full, or current.".into()),
                }
            }
            "diff_display" => {
                next.diff_display = match value {
                    "cycle" => match self.diff_display {
                        DiffDisplay::Off => DiffDisplay::Inline,
                        DiffDisplay::Inline => DiffDisplay::Full,
                        DiffDisplay::Full => DiffDisplay::Pinned,
                        DiffDisplay::Pinned => DiffDisplay::File,
                        DiffDisplay::File => DiffDisplay::Off,
                    },
                    "off" => DiffDisplay::Off,
                    "inline" => DiffDisplay::Inline,
                    "full" => DiffDisplay::Full,
                    "pinned" => DiffDisplay::Pinned,
                    "file" => DiffDisplay::File,
                    _ => return Err("Expected off, inline, full, pinned, or file.".into()),
                }
            }
            "compact_notifications" => {
                next.compact_notifications = boolean(self.compact_notifications)?
            }
            "show_agentgrep_output" => {
                next.show_agentgrep_output = boolean(self.show_agentgrep_output)?
            }
            "tool_call_details" => next.tool_call_details = boolean(self.tool_call_details)?,
            "debug_visual" => next.debug_visual = boolean(self.debug_visual)?,
            "screenshot_mode" => next.screenshot_mode = boolean(self.screenshot_mode)?,
            "collapse_process" => next.collapse_process = boolean(self.collapse_process)?,
            "show_response_stats" => {
                next.show_response_stats = boolean(self.show_response_stats)?
            }
            _ => return Err("Unknown Desktop display setting.".into()),
        }
        Ok(next)
    }

    pub fn value(&self, key: &str) -> Option<String> {
        let values = toml::Value::try_from(self).ok()?;
        let value = values.get(key)?;
        Some(
            value
                .as_str()
                .map(str::to_owned)
                .unwrap_or_else(|| value.to_string()),
        )
    }
}

/// Preserve unrelated settings and comments using the same writer as the
/// appearance preferences. Runtime state changes only after persistence succeeds.
pub fn set_display(key: &str, value: &str) -> Result<DisplayConfig, String> {
    #[cfg(any(test, feature = "test-support"))]
    {
        TEST_DISPLAY.with(|state| {
            let mut state = state.borrow_mut();
            let next = state.with_setting(key, value)?;
            *state = next.clone();
            Ok(next)
        })
    }
    #[cfg(not(any(test, feature = "test-support")))]
    {
        let state = DISPLAY.get_or_init(|| std::sync::RwLock::new(get().display.clone()));
        let mut state = state
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let next = state.with_setting(key, value)?;
        let values = toml::Value::try_from(&next).map_err(|error| error.to_string())?;
        persist_value_at(
            &path(),
            std::env::var_os("JCODE_DESKTOP_CONFIG").is_some(),
            "display",
            key,
            &values[key].to_string(),
        )
        .map_err(|error| format!("Could not save Desktop display setting: {error}"))?;
        *state = next.clone();
        Ok(next)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct WorkspacePrefs {
    project_aliases: BTreeMap<String, String>,
    hidden_projects: Vec<String>,
    hidden_sessions: Vec<String>,
    hidden_quota_entries: Vec<String>,
    quota_display_mode: QuotaDisplayMode,
    close_to_tray: bool,
    auto_popup_html: bool,
}

fn workspace_prefs() -> &'static std::sync::RwLock<WorkspacePrefs> {
    static WORKSPACE_PREFS: OnceLock<std::sync::RwLock<WorkspacePrefs>> = OnceLock::new();
    WORKSPACE_PREFS.get_or_init(|| {
        let workspace = &get().workspace;
        std::sync::RwLock::new(WorkspacePrefs {
            project_aliases: workspace.project_aliases.clone(),
            hidden_projects: workspace.hidden_projects.clone(),
            hidden_sessions: workspace.hidden_sessions.clone(),
            hidden_quota_entries: workspace.hidden_quota_entries.clone(),
            quota_display_mode: workspace.quota_display_mode,
            close_to_tray: workspace.close_to_tray,
            auto_popup_html: workspace.auto_popup_html,
        })
    })
}

fn snapshot_workspace_prefs() -> WorkspacePrefs {
    workspace_prefs()
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
}

pub fn project_aliases() -> BTreeMap<String, String> {
    snapshot_workspace_prefs().project_aliases
}

pub fn project_alias(key: &str) -> Option<String> {
    let key = key.trim();
    if key.is_empty() {
        return None;
    }
    let lock = workspace_prefs();
    let prefs = lock
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    prefs.project_aliases.get(key).cloned().or_else(|| {
        prefs
            .project_aliases
            .iter()
            .find(|(existing, _)| {
                jcode_desktop_harness::harness::project_keys_match(existing, key)
            })
            .map(|(_, alias)| alias.clone())
    })
}

pub fn set_project_alias(key: &str, alias: Option<&str>) -> Result<(), String> {
    let key = key.trim();
    if key.is_empty() {
        return Err("Project key cannot be empty.".to_string());
    }
    let alias = alias
        .map(str::trim)
        .filter(|alias| !alias.is_empty())
        .map(str::to_owned);
    let lock = workspace_prefs();
    let mut prefs = lock
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut next = prefs.project_aliases.clone();
    next.retain(|existing, _| {
        existing != key && !jcode_desktop_harness::harness::project_keys_match(existing, key)
    });
    if let Some(alias) = alias {
        next.insert(key.to_owned(), alias);
    }
    if next == prefs.project_aliases {
        return Ok(());
    }
    let value = toml_inline(&next)
        .map_err(|error| format!("Could not encode Desktop project aliases: {error}"))?;
    persist_workspace_value("project_aliases", &value)?;
    prefs.project_aliases = next;
    Ok(())
}

pub fn hidden_projects() -> Vec<String> {
    snapshot_workspace_prefs().hidden_projects
}

pub fn is_project_hidden(key: &str) -> bool {
    let key = key.trim();
    if key.is_empty() {
        return false;
    }
    let lock = workspace_prefs();
    let prefs = lock
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    prefs.hidden_projects.iter().any(|hidden| {
        hidden == key || jcode_desktop_harness::harness::project_keys_match(hidden, key)
    })
}

pub fn hide_project(key: &str) -> Result<(), String> {
    let key = key.trim();
    if key.is_empty() {
        return Err("Project key cannot be empty.".to_string());
    }
    let lock = workspace_prefs();
    let mut prefs = lock
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if prefs.hidden_projects.iter().any(|hidden| {
        hidden == key || jcode_desktop_harness::harness::project_keys_match(hidden, key)
    }) {
        return Ok(());
    }
    let mut next = prefs.hidden_projects.clone();
    next.push(key.to_owned());
    let value = toml_inline(&next)
        .map_err(|error| format!("Could not encode Desktop hidden projects: {error}"))?;
    persist_workspace_value("hidden_projects", &value)?;
    prefs.hidden_projects = next;
    Ok(())
}

pub fn unhide_project(key: &str) -> Result<(), String> {
    let key = key.trim();
    if key.is_empty() {
        return Ok(());
    }
    let lock = workspace_prefs();
    let mut prefs = lock
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if !prefs.hidden_projects.iter().any(|hidden| {
        hidden == key || jcode_desktop_harness::harness::project_keys_match(hidden, key)
    }) {
        return Ok(());
    }
    let next: Vec<String> = prefs
        .hidden_projects
        .iter()
        .filter(|hidden| {
            hidden.as_str() != key
                && !jcode_desktop_harness::harness::project_keys_match(hidden, key)
        })
        .cloned()
        .collect();
    let value = toml_inline(&next)
        .map_err(|error| format!("Could not encode Desktop hidden projects: {error}"))?;
    persist_workspace_value("hidden_projects", &value)?;
    prefs.hidden_projects = next;
    Ok(())
}

pub fn restore_all_hidden_projects() -> Result<(), String> {
    let lock = workspace_prefs();
    let mut prefs = lock
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if prefs.hidden_projects.is_empty() {
        return Ok(());
    }
    let value = toml_inline(&Vec::<String>::new())
        .map_err(|error| format!("Could not encode Desktop hidden projects: {error}"))?;
    persist_workspace_value("hidden_projects", &value)?;
    prefs.hidden_projects.clear();
    Ok(())
}

pub fn hidden_sessions() -> Vec<String> {
    snapshot_workspace_prefs().hidden_sessions
}

pub fn is_session_hidden(session_id: &str) -> bool {
    let session_id = session_id.trim();
    if session_id.is_empty() {
        return false;
    }
    let lock = workspace_prefs();
    let prefs = lock
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    prefs
        .hidden_sessions
        .iter()
        .any(|hidden| hidden == session_id)
}

pub fn hide_session(session_id: &str) -> Result<(), String> {
    let session_id = session_id.trim();
    if session_id.is_empty() {
        return Err("Session id cannot be empty.".to_string());
    }
    let lock = workspace_prefs();
    let mut prefs = lock
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if prefs
        .hidden_sessions
        .iter()
        .any(|hidden| hidden == session_id)
    {
        return Ok(());
    }
    let mut next = prefs.hidden_sessions.clone();
    next.push(session_id.to_owned());
    let value = toml_inline(&next)
        .map_err(|error| format!("Could not encode Desktop hidden sessions: {error}"))?;
    persist_workspace_value("hidden_sessions", &value)?;
    prefs.hidden_sessions = next;
    Ok(())
}

pub fn unhide_session(session_id: &str) -> Result<(), String> {
    let session_id = session_id.trim();
    if session_id.is_empty() {
        return Ok(());
    }
    let lock = workspace_prefs();
    let mut prefs = lock
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if !prefs
        .hidden_sessions
        .iter()
        .any(|hidden| hidden == session_id)
    {
        return Ok(());
    }
    let next: Vec<String> = prefs
        .hidden_sessions
        .iter()
        .filter(|hidden| hidden.as_str() != session_id)
        .cloned()
        .collect();
    let value = toml_inline(&next)
        .map_err(|error| format!("Could not encode Desktop hidden sessions: {error}"))?;
    persist_workspace_value("hidden_sessions", &value)?;
    prefs.hidden_sessions = next;
    Ok(())
}

pub fn restore_all_hidden_sessions() -> Result<(), String> {
    let lock = workspace_prefs();
    let mut prefs = lock
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if prefs.hidden_sessions.is_empty() {
        return Ok(());
    }
    let value = toml_inline(&Vec::<String>::new())
        .map_err(|error| format!("Could not encode Desktop hidden sessions: {error}"))?;
    persist_workspace_value("hidden_sessions", &value)?;
    prefs.hidden_sessions.clear();
    Ok(())
}

/// Permanently delete a hidden session from disk: archive tombstone, session
/// transcript, backups, journals, todo/goal/plan files, side-panel state,
/// leases, presence markers, and SQLite metadata index row. Also removes the
/// id from `hidden_sessions` so it cannot linger in Settings.
pub fn delete_hidden_session(session_id: &str) -> Result<(), String> {
    let id = session_id.trim();
    if id.is_empty() {
        return Err("Invalid session id.".to_string());
    }
    let home = jcode_desktop_harness::harness::jcode_home()
        .ok_or_else(|| "Could not locate Jcode home directory.".to_string())?;
    jcode_desktop_harness::harness::delete_session_artifacts_at(&home, &[id.to_owned()])?;
    unhide_session(id)?;
    Ok(())
}

pub fn hidden_quota_entries() -> Vec<String> {
    snapshot_workspace_prefs().hidden_quota_entries
}

pub fn is_quota_entry_hidden(key: &str) -> bool {
    let key = key.trim();
    if key.is_empty() {
        return false;
    }
    let lock = workspace_prefs();
    let prefs = lock
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    prefs
        .hidden_quota_entries
        .iter()
        .any(|hidden| hidden == key)
}

pub fn hide_quota_entry(key: &str) -> Result<(), String> {
    let key = key.trim();
    if key.is_empty() {
        return Err("Quota entry key cannot be empty.".to_string());
    }
    let lock = workspace_prefs();
    let mut prefs = lock
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if prefs
        .hidden_quota_entries
        .iter()
        .any(|hidden| hidden == key)
    {
        return Ok(());
    }
    let mut next = prefs.hidden_quota_entries.clone();
    next.push(key.to_owned());
    let value = toml_inline(&next)
        .map_err(|error| format!("Could not encode Desktop hidden quota entries: {error}"))?;
    persist_workspace_value("hidden_quota_entries", &value)?;
    prefs.hidden_quota_entries = next;
    Ok(())
}

pub fn unhide_quota_entry(key: &str) -> Result<(), String> {
    let key = key.trim();
    if key.is_empty() {
        return Ok(());
    }
    let lock = workspace_prefs();
    let mut prefs = lock
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if !prefs
        .hidden_quota_entries
        .iter()
        .any(|hidden| hidden == key)
    {
        return Ok(());
    }
    let next: Vec<String> = prefs
        .hidden_quota_entries
        .iter()
        .filter(|hidden| hidden.as_str() != key)
        .cloned()
        .collect();
    let value = toml_inline(&next)
        .map_err(|error| format!("Could not encode Desktop hidden quota entries: {error}"))?;
    persist_workspace_value("hidden_quota_entries", &value)?;
    prefs.hidden_quota_entries = next;
    Ok(())
}

pub fn restore_all_hidden_quota_entries() -> Result<(), String> {
    let lock = workspace_prefs();
    let mut prefs = lock
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if prefs.hidden_quota_entries.is_empty() {
        return Ok(());
    }
    let value = toml_inline(&Vec::<String>::new())
        .map_err(|error| format!("Could not encode Desktop hidden quota entries: {error}"))?;
    persist_workspace_value("hidden_quota_entries", &value)?;
    prefs.hidden_quota_entries.clear();
    Ok(())
}

pub fn quota_display_mode() -> QuotaDisplayMode {
    snapshot_workspace_prefs().quota_display_mode
}

pub fn set_quota_display_mode(mode: QuotaDisplayMode) -> Result<(), String> {
    let lock = workspace_prefs();
    let mut prefs = lock
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if prefs.quota_display_mode == mode {
        return Ok(());
    }
    persist_workspace_value("quota_display_mode", &format!("\"{}\"", mode.as_str()))?;
    prefs.quota_display_mode = mode;
    Ok(())
}

pub fn close_to_tray_enabled() -> bool {
    snapshot_workspace_prefs().close_to_tray
}

pub fn close_to_tray_from_disk() -> bool {
    #[cfg(any(test, feature = "test-support"))]
    {
        close_to_tray_enabled()
    }
    #[cfg(not(any(test, feature = "test-support")))]
    {
        let config_path = path();
        if let Ok(text) = fs::read_to_string(&config_path) {
            if let Ok(config) = parse(&text, standalone_config()) {
                return config.workspace.close_to_tray;
            }
        }
        close_to_tray_enabled()
    }
}

pub fn set_close_to_tray(enabled: bool) -> Result<(), String> {
    let lock = workspace_prefs();
    let mut prefs = lock
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if prefs.close_to_tray == enabled {
        return Ok(());
    }
    persist_workspace_value("close_to_tray", if enabled { "true" } else { "false" })?;
    prefs.close_to_tray = enabled;
    Ok(())
}

pub fn auto_popup_html_enabled() -> bool {
    snapshot_workspace_prefs().auto_popup_html
}

pub fn set_auto_popup_html(enabled: bool) -> Result<(), String> {
    let lock = workspace_prefs();
    let mut prefs = lock
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if prefs.auto_popup_html == enabled {
        return Ok(());
    }
    persist_workspace_value("auto_popup_html", if enabled { "true" } else { "false" })?;
    prefs.auto_popup_html = enabled;
    Ok(())
}

#[cfg(not(any(test, feature = "test-support")))]
fn standalone_config() -> bool {
    std::env::var_os("JCODE_DESKTOP_CONFIG").is_some()
}

fn persist_workspace_value(key: &str, value: &str) -> Result<(), String> {
    #[cfg(not(any(test, feature = "test-support")))]
    {
        persist_workspace_value_at(&path(), standalone_config(), key, value)
            .map_err(|error| format!("Could not save Desktop workspace setting: {error}"))?;
    }
    #[cfg(any(test, feature = "test-support"))]
    let _ = (key, value);
    Ok(())
}

fn persist_workspace_value_at(
    path: &std::path::Path,
    standalone: bool,
    key: &str,
    value: &str,
) -> std::io::Result<()> {
    persist_value_at(path, standalone, "workspace", key, value)
}

fn toml_inline<T: Serialize>(value: &T) -> std::io::Result<String> {
    toml::Value::try_from(value)
        .map(|value| value.to_string())
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))
}

/// Persist only wallpaper fields into Jcode's own desktop config.
#[cfg(not(any(test, feature = "test-support")))]
pub(crate) fn persist_wallpaper(config: &crate::wallpaper::WallpaperConfig) -> Result<(), String> {
    persist_wallpaper_at(&path(), standalone_config(), config)
        .map_err(|error| format!("Could not save Desktop wallpaper settings: {error}"))
}

#[cfg(any(test, feature = "test-support"))]
pub(crate) fn persist_wallpaper(_config: &crate::wallpaper::WallpaperConfig) -> Result<(), String> {
    Ok(())
}

fn persist_wallpaper_at(
    path: &std::path::Path,
    standalone: bool,
    config: &crate::wallpaper::WallpaperConfig,
) -> std::io::Result<()> {
    let mode = toml_inline(&config.mode)?;
    let folders = toml_inline(&config.folders)?;
    // An empty selection is normalized back to None when config loads.
    let selected = config
        .selected
        .as_deref()
        .map(|selected| toml::Value::String(selected.to_owned()).to_string())
        .unwrap_or_else(|| "\"\"".to_owned());
    let dim = config.dim.to_string();
    let uniform_dim = config.uniform_dim.to_string();
    let dims = toml_inline(&config.dims)?;
    let auto_switch = toml_inline(&config.auto_switch)?;
    let auto_switch_minutes = config.auto_switch_minutes.to_string();
    let last_switched_at = config
        .last_switched_at
        .map(|ts| ts.to_string())
        .unwrap_or_else(|| "0".to_owned());
    // One read, one in-memory edit of all nine keys, one atomic rename:
    // no nine-round-trip disk churn and no window where a crash (or a
    // competing writer) leaves a torn mix of old and new wallpaper fields.
    persist_values_at(
        path,
        standalone,
        "wallpaper",
        &[
            ("mode", &*mode),
            ("folders", &*folders),
            ("selected", &*selected),
            ("dim", &*dim),
            ("uniform_dim", &*uniform_dim),
            ("dims", &*dims),
            ("auto_switch", &*auto_switch),
            ("auto_switch_minutes", &*auto_switch_minutes),
            ("last_switched_at", &*last_switched_at),
        ],
    )
}

pub fn get() -> &'static DesktopConfig {
    CONFIG.get_or_init(load)
}

/// Read the latest choice, including changes made by another window.
pub fn account_sign_in_handled() -> bool {
    load().workspace.account_sign_in_handled
}

#[cfg(not(any(test, feature = "test-support")))]
pub fn persist_account_sign_in_handled() -> std::io::Result<()> {
    persist_value_at(
        &path(),
        std::env::var_os("JCODE_DESKTOP_CONFIG").is_some(),
        "workspace",
        "account_sign_in_handled",
        "true",
    )
}

#[cfg(any(test, feature = "test-support"))]
pub fn persist_account_sign_in_handled() -> std::io::Result<()> {
    Ok(())
}

pub fn path() -> PathBuf {
    if let Some(path) = std::env::var_os("JCODE_DESKTOP_CONFIG") {
        return PathBuf::from(path);
    }
    if let Some(home) = std::env::var_os("JCODE_HOME") {
        return PathBuf::from(home).join("config.toml");
    }
    jcode_desktop_model::platform_dirs::jcode_home()
        .unwrap_or_else(|| PathBuf::from(".jcode"))
        .join("config.toml")
}

/// Persist one appearance value without reserializing the rest of the shared
/// Jcode config (and thereby losing its comments or settings unknown to us).
#[cfg(not(any(test, feature = "test-support")))]
pub fn persist_theme(theme: &str) -> std::io::Result<()> {
    let path = path();
    let standalone = std::env::var_os("JCODE_DESKTOP_CONFIG").is_some();
    persist_theme_at(&path, standalone, theme)
}

#[cfg(any(test, feature = "test-support"))]
pub fn persist_theme(_theme: &str) -> std::io::Result<()> {
    // UI tests exercise the production selection path without ever touching
    // the developer's real ~/.jcode/config.toml. Disk behavior is covered by
    // persist_theme_at against an isolated temporary directory below.
    Ok(())
}

#[cfg(not(any(test, feature = "test-support")))]
pub fn persist_layout_mode(layout_mode: LayoutMode) -> std::io::Result<()> {
    let path = path();
    let standalone = std::env::var_os("JCODE_DESKTOP_CONFIG").is_some();
    persist_layout_mode_at(&path, standalone, layout_mode)
}

#[cfg(any(test, feature = "test-support"))]
pub fn persist_layout_mode(_layout_mode: LayoutMode) -> std::io::Result<()> {
    Ok(())
}

#[cfg(not(any(test, feature = "test-support")))]
pub fn persist_language(language: &str) -> std::io::Result<()> {
    let path = path();
    let standalone = std::env::var_os("JCODE_DESKTOP_CONFIG").is_some();
    persist_language_at(&path, standalone, language)?;
    if let Some(locale) = jcode_desktop_i18n::Locale::parse(language) {
        jcode_desktop_i18n::set_locale(locale);
    }
    Ok(())
}

#[cfg(any(test, feature = "test-support"))]
pub fn persist_language(_language: &str) -> std::io::Result<()> {
    Ok(())
}

#[cfg(not(any(test, feature = "test-support")))]
static TEXT_SCALE_BITS: OnceLock<AtomicU32> = OnceLock::new();
#[cfg(not(any(test, feature = "test-support")))]
static TEXT_SCALE_GEN: AtomicU64 = AtomicU64::new(0);

#[cfg(any(test, feature = "test-support"))]
thread_local! {
    static TEST_TEXT_SCALE_BITS: std::cell::Cell<u32> =
        std::cell::Cell::new(normalize_text_scale(get().appearance.text_scale).to_bits());
    static TEST_TEXT_SCALE_GEN: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Clamp and round an interactive text scale to two decimal places.
pub fn normalize_text_scale(scale: f32) -> f32 {
    if !scale.is_finite() {
        return DEFAULT_TEXT_SCALE;
    }
    let clamped = scale.clamp(MIN_TEXT_SCALE, MAX_TEXT_SCALE);
    (clamped * 100.0).round() / 100.0
}

#[cfg(not(any(test, feature = "test-support")))]
fn text_scale_atomic() -> &'static AtomicU32 {
    TEXT_SCALE_BITS
        .get_or_init(|| AtomicU32::new(normalize_text_scale(get().appearance.text_scale).to_bits()))
}

/// Active runtime UI text scale (defaults to `config::get().appearance.text_scale`).
pub fn text_scale() -> f32 {
    #[cfg(any(test, feature = "test-support"))]
    {
        TEST_TEXT_SCALE_BITS.with(|bits| f32::from_bits(bits.get()))
    }
    #[cfg(not(any(test, feature = "test-support")))]
    {
        f32::from_bits(text_scale_atomic().load(Ordering::Relaxed))
    }
}

/// Monotonic generation bumped whenever runtime `text_scale` changes.
pub fn text_scale_generation() -> u64 {
    #[cfg(any(test, feature = "test-support"))]
    {
        TEST_TEXT_SCALE_GEN.with(std::cell::Cell::get)
    }
    #[cfg(not(any(test, feature = "test-support")))]
    {
        TEXT_SCALE_GEN.load(Ordering::Relaxed)
    }
}

/// Update runtime `text_scale` immediately without disk I/O. Returns the
/// normalized value actually stored.
pub fn set_text_scale_memory(scale: f32) -> f32 {
    let next = normalize_text_scale(scale);
    #[cfg(any(test, feature = "test-support"))]
    {
        let next_bits = next.to_bits();
        let previous = TEST_TEXT_SCALE_BITS.with(|bits| bits.replace(next_bits));
        if previous != next_bits {
            TEST_TEXT_SCALE_GEN.with(|generation| generation.set(generation.get().wrapping_add(1)));
        }
    }
    #[cfg(not(any(test, feature = "test-support")))]
    {
        let previous = text_scale_atomic().swap(next.to_bits(), Ordering::Relaxed);
        if previous != next.to_bits() {
            TEXT_SCALE_GEN.fetch_add(1, Ordering::Relaxed);
        }
    }
    next
}

/// Compute the next stepped text scale relative to the current runtime scale.
pub fn step_text_scale(steps: i32) -> f32 {
    let current = text_scale();
    normalize_text_scale(current + steps as f32 * TEXT_SCALE_STEP)
}

fn format_text_scale_toml(scale: f32) -> String {
    let rounded = normalize_text_scale(scale);
    let formatted = format!("{rounded:.2}");
    let trimmed = formatted.trim_end_matches('0');
    if trimmed.ends_with('.') {
        format!("{trimmed}0")
    } else {
        trimmed.to_owned()
    }
}

#[cfg(not(any(test, feature = "test-support")))]
pub fn persist_text_scale(scale: f32) -> std::io::Result<()> {
    let path = path();
    let standalone = std::env::var_os("JCODE_DESKTOP_CONFIG").is_some();
    persist_text_scale_at(&path, standalone, scale)
}

#[cfg(any(test, feature = "test-support"))]
pub fn persist_text_scale(_scale: f32) -> std::io::Result<()> {
    Ok(())
}

/// Update runtime `text_scale` and persist it to `config.toml`.
pub fn set_text_scale(scale: f32) -> std::io::Result<f32> {
    let next = set_text_scale_memory(scale);
    persist_text_scale(next)?;
    Ok(next)
}

/// Reset runtime `text_scale` to `1.0` and persist it to `config.toml`.
pub fn reset_text_scale() -> std::io::Result<f32> {
    set_text_scale(DEFAULT_TEXT_SCALE)
}

fn persist_text_scale_at(
    path: &std::path::Path,
    standalone: bool,
    scale: f32,
) -> std::io::Result<()> {
    persist_appearance_value_at(path, standalone, "text_scale", &format_text_scale_toml(scale))
}

// --- Live caret motion (mirrors the text_scale runtime pattern) ---

#[cfg(not(any(test, feature = "test-support")))]
static CARET_MOTION: OnceLock<std::sync::RwLock<CaretMotionSettings>> = OnceLock::new();

#[cfg(any(test, feature = "test-support"))]
thread_local! {
    static TEST_CARET_MOTION: std::cell::RefCell<CaretMotionSettings> =
        std::cell::RefCell::new(CaretMotionSettings::from_appearance(&get().appearance).normalized());
}

#[allow(dead_code)]
fn default_caret_motion_settings() -> CaretMotionSettings {
    CaretMotionSettings::from_appearance(&get().appearance).normalized()
}

/// Active runtime caret + reduced-motion settings.
pub fn caret_motion_settings() -> CaretMotionSettings {
    #[cfg(any(test, feature = "test-support"))]
    {
        TEST_CARET_MOTION.with(|settings| *settings.borrow())
    }
    #[cfg(not(any(test, feature = "test-support")))]
    {
        let lock = CARET_MOTION.get_or_init(|| {
            std::sync::RwLock::new(default_caret_motion_settings())
        });
        lock.read()
            .map(|settings| *settings)
            .unwrap_or_else(|poisoned| *poisoned.into_inner())
    }
}

/// Live reduced-motion flag (seeded from `appearance.reduce_motion`).
pub fn reduce_motion() -> bool {
    caret_motion_settings().reduce_motion
}

fn store_caret_motion(settings: CaretMotionSettings) -> CaretMotionSettings {
    let next = settings.normalized();
    #[cfg(any(test, feature = "test-support"))]
    {
        TEST_CARET_MOTION.with(|current| *current.borrow_mut() = next);
    }
    #[cfg(not(any(test, feature = "test-support")))]
    {
        let lock = CARET_MOTION
            .get_or_init(|| std::sync::RwLock::new(default_caret_motion_settings()));
        match lock.write() {
            Ok(mut current) => *current = next,
            Err(poisoned) => *poisoned.into_inner() = next,
        }
    }
    next
}

/// Update live caret settings without disk I/O. Returns the stored value.
pub fn set_caret_motion_memory(settings: CaretMotionSettings) -> CaretMotionSettings {
    store_caret_motion(settings)
}

pub fn set_caret_style_memory(style: CaretStyle) -> CaretMotionSettings {
    let params = style.default_params();
    let mut next = caret_motion_settings();
    next.style = style;
    next.smoothness = params.smoothness;
    next.trail_strength = params.trail_strength;
    next.glow_strength = params.glow_strength;
    store_caret_motion(next)
}

pub fn set_caret_smoothness_memory(value: f32) -> f32 {
    let mut next = caret_motion_settings();
    next.smoothness = normalize_caret_param(value, DEFAULT_CARET_SMOOTHNESS);
    store_caret_motion(next).smoothness
}

pub fn set_caret_trail_strength_memory(value: f32) -> f32 {
    let mut next = caret_motion_settings();
    next.trail_strength = normalize_caret_param(value, DEFAULT_CARET_TRAIL_STRENGTH);
    store_caret_motion(next).trail_strength
}

pub fn set_caret_glow_strength_memory(value: f32) -> f32 {
    let mut next = caret_motion_settings();
    next.glow_strength = normalize_caret_param(value, DEFAULT_CARET_GLOW_STRENGTH);
    store_caret_motion(next).glow_strength
}

pub fn set_reduce_motion_memory(enabled: bool) -> bool {
    let mut next = caret_motion_settings();
    next.reduce_motion = enabled;
    store_caret_motion(next).reduce_motion
}

#[cfg(not(any(test, feature = "test-support")))]
fn persist_caret_motion(settings: CaretMotionSettings) -> std::io::Result<()> {
    persist_caret_motion_at(
        &path(),
        std::env::var_os("JCODE_DESKTOP_CONFIG").is_some(),
        settings,
    )
}

#[cfg(any(test, feature = "test-support"))]
fn persist_caret_motion(_settings: CaretMotionSettings) -> std::io::Result<()> {
    Ok(())
}

fn persist_caret_motion_at(
    path: &std::path::Path,
    standalone: bool,
    settings: CaretMotionSettings,
) -> std::io::Result<()> {
    let settings = settings.normalized();
    let style_value = toml::Value::try_from(settings.style)
        .expect("caret style serializes")
        .to_string();
    let float_value = |value: f32| format!("{value:.2}");
    persist_values_at(
        path,
        standalone,
        "appearance",
        &[
            ("caret_style", &style_value),
            ("caret_smoothness", &float_value(settings.smoothness)),
            (
                "caret_trail_strength",
                &float_value(settings.trail_strength),
            ),
            ("caret_glow_strength", &float_value(settings.glow_strength)),
            (
                "reduce_motion",
                if settings.reduce_motion { "true" } else { "false" },
            ),
        ],
    )
}

fn update_and_persist(settings: CaretMotionSettings) -> std::io::Result<CaretMotionSettings> {
    let next = store_caret_motion(settings);
    persist_caret_motion(next)?;
    Ok(next)
}

/// Apply a preset (and its recommended params) live and persist it.
pub fn set_caret_style(style: CaretStyle) -> std::io::Result<CaretMotionSettings> {
    update_and_persist(set_caret_style_memory(style))
}

pub fn set_caret_smoothness(value: f32) -> std::io::Result<f32> {
    let mut next = caret_motion_settings();
    next.smoothness = normalize_caret_param(value, DEFAULT_CARET_SMOOTHNESS);
    Ok(update_and_persist(next)?.smoothness)
}

pub fn set_caret_trail_strength(value: f32) -> std::io::Result<f32> {
    let mut next = caret_motion_settings();
    next.trail_strength = normalize_caret_param(value, DEFAULT_CARET_TRAIL_STRENGTH);
    Ok(update_and_persist(next)?.trail_strength)
}

pub fn set_caret_glow_strength(value: f32) -> std::io::Result<f32> {
    let mut next = caret_motion_settings();
    next.glow_strength = normalize_caret_param(value, DEFAULT_CARET_GLOW_STRENGTH);
    Ok(update_and_persist(next)?.glow_strength)
}

pub fn set_reduce_motion(enabled: bool) -> std::io::Result<CaretMotionSettings> {
    let mut next = caret_motion_settings();
    next.reduce_motion = enabled;
    update_and_persist(next)
}

/// Reset to the default B+C preset (`SpringLiquid`, 0.55 / 0.55 / 0.0).
pub fn reset_caret_motion() -> std::io::Result<CaretMotionSettings> {
    set_caret_style(CaretStyle::SpringLiquid)
}

fn persist_theme_at(path: &std::path::Path, standalone: bool, theme: &str) -> std::io::Result<()> {
    persist_appearance_value_at(path, standalone, "theme", &format!("{theme:?}"))
}

fn persist_layout_mode_at(
    path: &std::path::Path,
    standalone: bool,
    layout_mode: LayoutMode,
) -> std::io::Result<()> {
    let value = toml::Value::try_from(layout_mode)
        .expect("layout mode serializes")
        .to_string();
    persist_appearance_value_at(path, standalone, "layout_mode", &value)
}

fn persist_language_at(
    path: &std::path::Path,
    standalone: bool,
    language: &str,
) -> std::io::Result<()> {
    persist_appearance_value_at(path, standalone, "language", &format!("{language:?}"))
}

fn persist_appearance_value_at(
    path: &std::path::Path,
    standalone: bool,
    key: &str,
    value: &str,
) -> std::io::Result<()> {
    persist_value_at(path, standalone, "appearance", key, value)
}

#[cfg(not(any(test, feature = "test-support")))]
pub fn persist_pinned_working_dir(directory: &str) -> std::io::Result<()> {
    persist_pinned_working_dir_at(
        &path(),
        std::env::var_os("JCODE_DESKTOP_CONFIG").is_some(),
        directory,
    )
}

#[cfg(any(test, feature = "test-support"))]
pub fn persist_pinned_working_dir(_directory: &str) -> std::io::Result<()> {
    Ok(())
}

fn persist_pinned_working_dir_at(
    path: &std::path::Path,
    standalone: bool,
    directory: &str,
) -> std::io::Result<()> {
    persist_value_at(
        path,
        standalone,
        "workspace",
        "pinned_working_dir",
        &toml::Value::String(directory.into()).to_string(),
    )
}

#[cfg(not(any(test, feature = "test-support")))]
pub fn clear_pinned_working_dir() -> std::io::Result<()> {
    clear_pinned_working_dir_at(&path(), std::env::var_os("JCODE_DESKTOP_CONFIG").is_some())
}

#[cfg(any(test, feature = "test-support"))]
pub fn clear_pinned_working_dir() -> std::io::Result<()> {
    Ok(())
}

fn clear_pinned_working_dir_at(
    path: &std::path::Path,
    standalone: bool,
) -> std::io::Result<()> {
    remove_keys_at(
        path,
        standalone,
        "workspace",
        &["pinned_working_dir".to_owned()],
    )
}

/// Save the default SSH target, or an empty string to explicitly select local.
#[cfg(not(any(test, feature = "test-support")))]
pub fn persist_default_remote_host(host: Option<&str>) -> std::io::Result<()> {
    persist_default_remote_host_at(
        &path(),
        std::env::var_os("JCODE_DESKTOP_CONFIG").is_some(),
        host,
    )
}

#[cfg(any(test, feature = "test-support"))]
pub fn persist_default_remote_host(host: Option<&str>) -> std::io::Result<()> {
    // Selection tests must never write the user's real config.
    remote_host_value(host).map(|_| ())
}

/// Save normalized, deduplicated recent targets without rewriting shared settings.
#[cfg(not(any(test, feature = "test-support")))]
pub fn persist_remote_hosts(hosts: &[String]) -> std::io::Result<()> {
    persist_remote_hosts_at(
        &path(),
        std::env::var_os("JCODE_DESKTOP_CONFIG").is_some(),
        hosts,
    )
}

#[cfg(any(test, feature = "test-support"))]
pub fn persist_remote_hosts(_hosts: &[String]) -> std::io::Result<()> {
    Ok(())
}

fn remote_host_value(host: Option<&str>) -> std::io::Result<String> {
    match host.filter(|host| !host.trim().is_empty()) {
        Some(host) => jcode_desktop_harness::remote_targets::validate_host(host)
            .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidInput, error)),
        None => Ok(String::new()),
    }
}

fn normalized_remote_hosts(hosts: &[String]) -> Vec<String> {
    let mut result = Vec::new();
    for host in hosts {
        if let Ok(host) = jcode_desktop_harness::remote_targets::validate_host(host) {
            if !result.contains(&host) {
                result.push(host);
            }
        }
    }
    result
}

fn normalized_project_aliases(aliases: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    aliases
        .iter()
        .filter_map(|(key, alias)| {
            let key = key.trim();
            let alias = alias.trim();
            if key.is_empty() || alias.is_empty() {
                None
            } else {
                Some((key.to_owned(), alias.to_owned()))
            }
        })
        .collect()
}

fn normalized_hidden_projects(projects: &[String]) -> Vec<String> {
    let mut result: Vec<String> = Vec::new();
    for project in projects {
        let project = project.trim();
        if project.is_empty()
            || result.iter().any(|hidden| {
                hidden == project
                    || jcode_desktop_harness::harness::project_keys_match(hidden, project)
            })
        {
            continue;
        }
        result.push(project.to_owned());
    }
    result
}

fn normalized_string_list(items: &[String]) -> Vec<String> {
    let mut result = Vec::new();
    for item in items {
        let item = item.trim();
        if item.is_empty() || result.iter().any(|existing| existing == item) {
            continue;
        }
        result.push(item.to_owned());
    }
    result
}

fn persist_default_remote_host_at(
    path: &std::path::Path,
    standalone: bool,
    host: Option<&str>,
) -> std::io::Result<()> {
    persist_value_at(
        path,
        standalone,
        "workspace",
        "default_remote_host",
        &toml::Value::String(remote_host_value(host)?).to_string(),
    )
}

fn persist_remote_hosts_at(
    path: &std::path::Path,
    standalone: bool,
    hosts: &[String],
) -> std::io::Result<()> {
    let value = toml::Value::Array(
        normalized_remote_hosts(hosts)
            .into_iter()
            .map(toml::Value::String)
            .collect(),
    );
    persist_value_at(
        path,
        standalone,
        "workspace",
        "remote_hosts",
        &value.to_string(),
    )
}

fn table_header_name(line: &str) -> Option<&str> {
    let trimmed = line.split('#').next()?.trim();
    if let Some(inner) = trimmed
        .strip_prefix("[[")
        .and_then(|value| value.strip_suffix("]]"))
    {
        Some(inner.trim())
    } else if let Some(inner) = trimmed
        .strip_prefix('[')
        .and_then(|value| value.strip_suffix(']'))
    {
        Some(inner.trim())
    } else {
        None
    }
}

/// Remove any `[<parent>.<key>]` (or nested) subtable before writing `<key> = <inline>`
/// inside `[<parent>]`, since tools like `jcode` serialize map fields as subtables and
/// keeping both produces a TOML duplicate-key error.
fn strip_conflicting_subtables(lines: &mut Vec<String>, section_path: &str, key: &str) {
    let target = format!("{section_path}.{key}");
    let nested_prefix = format!("{target}.");
    loop {
        let Some(start) = lines.iter().position(|line| {
            table_header_name(line)
                .is_some_and(|header| header == target || header.starts_with(&nested_prefix))
        }) else {
            break;
        };
        let end = lines[start + 1..]
            .iter()
            .position(|line| line.trim_start().starts_with('['))
            .map_or(lines.len(), |offset| start + 1 + offset);
        lines.drain(start..end);
        if start == lines.len() {
            while lines.last().is_some_and(|line| line.trim().is_empty()) {
                lines.pop();
            }
        }
    }
}

fn persist_value_at(
    path: &std::path::Path,
    standalone: bool,
    section_name: &str,
    key: &str,
    value: &str,
) -> std::io::Result<()> {
    persist_values_at(path, standalone, section_name, &[(key, value)])
}

/// Apply every `(key, value)` edit to one section with a single read of
/// the file, a single in-memory pass, and a single atomic write+rename.
/// This is the shared implementation behind `persist_value_at`; batching
/// callers (wallpaper's nine keys) avoid one disk round-trip per key and
/// the torn intermediate states those round-trips used to expose.
fn persist_values_at(
    path: &std::path::Path,
    standalone: bool,
    section_name: &str,
    entries: &[(&str, &str)],
) -> std::io::Result<()> {
    let section_path = if standalone {
        section_name.to_owned()
    } else {
        format!("desktop.{section_name}")
    };
    let section = format!("[{section_path}]");
    let mut text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(error),
    };
    // The shared jcode config can already hold a duplicated table outside
    // Desktop's sections (for example a second pasted `[display.colors]`).
    // The file is still line-structured, so this edit cannot make it worse and
    // must not be refused. Any other parse failure means the structure itself
    // is unknown, so the file is left untouched.
    let tolerated_duplicate = match parse(&text, standalone) {
        Ok(_) => false,
        Err(error) if is_duplicate_table(&error) => true,
        Err(error) => {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, error));
        }
    };
    let mut lines: Vec<String> = text.lines().map(str::to_owned).collect();
    let mut needs_separator = !text.is_empty() && !text.ends_with('\n');
    for &(key, value) in entries {
        strip_conflicting_subtables(&mut lines, &section_path, key);
        let section_index = lines.iter().position(|line| {
            line.split('#')
                .next()
                .is_some_and(|value| value.trim() == section)
        });
        if let Some(start) = section_index {
            let end = lines[start + 1..]
                .iter()
                .position(|line| line.trim_start().starts_with('['))
                .map_or(lines.len(), |offset| start + 1 + offset);
            if let Some(index) = (start + 1..end).find(|&index| {
                lines[index]
                    .split_once('=')
                    .is_some_and(|(candidate, _)| candidate.trim() == key)
            }) {
                // Replace only the parsed value span. This also handles hand-edited
                // multiline arrays without losing the key's trailing comment or
                // rewriting neighboring settings.
                let mut tail = lines[index..end].join("\n");
                let values: BTreeMap<String, toml::Spanned<toml::Value>> = toml::from_str(&tail)
                    .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
                let span = values[key].span();
                tail.replace_range(span, value);
                // `split`, not `lines`: a trailing blank line before the next
                // table must survive the round trip.
                lines.splice(index..end, tail.split('\n').map(str::to_owned));
            } else {
                lines.insert(start + 1, format!("{key} = {value}"));
            }
        } else {
            if needs_separator {
                lines.push(String::new());
                needs_separator = false;
            }
            lines.push(section.clone());
            lines.push(format!("{key} = {value}"));
        }
    }
    text = lines.join("\n");
    text.push('\n');
    match parse(&text, standalone) {
        Ok(_) => {}
        // Still the pre-existing duplicate, and Desktop's own tables parse.
        Err(error)
            if tolerated_duplicate
                && is_duplicate_table(&error)
                && parse(&desktop_sections(&text, standalone), standalone).is_ok() => {}
        Err(error) => {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, error));
        }
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let temporary = path.with_extension("toml.tmp");
    fs::write(&temporary, text)?;
    fs::rename(temporary, path)
}

/// Remove `keys` from one section with the same comment-preserving,
/// atomic-write discipline as `persist_values_at`. An empty `keys` slice
/// clears every entry in the section. Values are single-line strings in
/// practice, but a hand-edited multiline value is removed whole by spanning
/// to the next key or section via the parsed value span.
fn remove_keys_at(
    path: &std::path::Path,
    standalone: bool,
    section_name: &str,
    keys: &[String],
) -> std::io::Result<()> {
    let section_path = if standalone {
        section_name.to_owned()
    } else {
        format!("desktop.{section_name}")
    };
    let section = format!("[{section_path}]");
    let mut text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    let tolerated_duplicate = match parse(&text, standalone) {
        Ok(_) => false,
        Err(error) if is_duplicate_table(&error) => true,
        Err(error) => {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, error));
        }
    };
    let mut lines: Vec<String> = text.lines().map(str::to_owned).collect();
    let Some(start) = lines.iter().position(|line| {
        line.split('#')
            .next()
            .is_some_and(|value| value.trim() == section)
    }) else {
        return Ok(());
    };
    let mut end = lines[start + 1..]
        .iter()
        .position(|line| line.trim_start().starts_with('['))
        .map_or(lines.len(), |offset| start + 1 + offset);
    let mut index = start + 1;
    while index < end {
        let is_target = lines[index]
            .split_once('=')
            .is_some_and(|(candidate, _)| {
                let candidate = candidate.trim();
                keys.iter().any(|key| candidate == key.as_str()) || keys.is_empty()
            });
        if !is_target {
            index += 1;
            continue;
        }
        // Drop the whole entry: from its key line through the parsed value
        // span, then the rest of that physical line (trailing comment goes
        // with the entry, matching how a key deletion reads in TOML).
        let tail = lines[index..end].join("\n");
        let key = lines[index]
            .split_once('=')
            .map(|(candidate, _)| candidate.trim().to_owned())
            .unwrap_or_default();
        let span_end_line = match toml::from_str::<BTreeMap<String, toml::Spanned<toml::Value>>>(
            &tail,
        ) {
            Ok(values) => values
                .get(&key)
                .map(|value| value.span())
                .filter(|span| span.end <= tail.len())
                .map(|span| index + tail[..span.end].matches('\n').count()),
            Err(_) => None,
        };
        let remove_to = match span_end_line {
            Some(last) if last >= index && last < end => last + 1,
            _ => index + 1,
        };
        lines.drain(index..remove_to);
        end -= remove_to - index;
        if index >= end {
            break;
        }
    }
    text = lines.join("\n");
    text.push('\n');
    match parse(&text, standalone) {
        Ok(_) => {}
        Err(error)
            if tolerated_duplicate
                && is_duplicate_table(&error)
                && parse(&desktop_sections(&text, standalone), standalone).is_ok() => {}
        Err(error) => {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, error));
        }
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let temporary = path.with_extension("toml.tmp");
    fs::write(&temporary, text)?;
    fs::rename(temporary, path)
}

/// Quote a keystroke string as a TOML basic string.
fn toml_basic_string(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for ch in value.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            _ => out.push(ch),
        }
    }
    out.push('"');
    out
}

fn persist_keybinding_override_at(
    path: &std::path::Path,
    standalone: bool,
    id: &str,
    value: Option<&str>,
) -> std::io::Result<()> {
    match value {
        Some(value) => persist_value_at(
            path,
            standalone,
            "keybindings",
            id,
            &toml_basic_string(value),
        ),
        None => remove_keys_at(path, standalone, "keybindings", &[id.to_owned()]),
    }
}

fn persist_reset_all_keybindings_at(
    path: &std::path::Path,
    standalone: bool,
) -> std::io::Result<()> {
    remove_keys_at(path, standalone, "keybindings", &[])
}

/// Freshly load the keybindings section from disk. The cached `get()` config
/// is loaded once, so hot rebinds must read the file again after a persist.
#[cfg(not(any(test, feature = "test-support")))]
pub fn load_keybindings() -> KeybindingsConfig {
    let mut config = load_config();
    config.keybindings.normalize();
    config.keybindings
}

#[cfg(any(test, feature = "test-support"))]
pub fn load_keybindings() -> KeybindingsConfig {
    get().keybindings.clone()
}

/// Persist one window-shortcut override. `None` removes the entry, restoring
/// the built-in default. `"none"`/`"unbound"` disables the shortcut.
#[cfg(not(any(test, feature = "test-support")))]
pub fn persist_keybinding_override(id: &str, value: Option<&str>) -> std::io::Result<()> {
    let path = path();
    let standalone = std::env::var_os("JCODE_DESKTOP_CONFIG").is_some();
    persist_keybinding_override_at(&path, standalone, id, value)
}

#[cfg(any(test, feature = "test-support"))]
pub fn persist_keybinding_override(_id: &str, _value: Option<&str>) -> std::io::Result<()> {
    Ok(())
}

/// Remove every window-shortcut override, restoring all built-in defaults.
#[cfg(not(any(test, feature = "test-support")))]
pub fn persist_reset_all_keybindings() -> std::io::Result<()> {
    let path = path();
    let standalone = std::env::var_os("JCODE_DESKTOP_CONFIG").is_some();
    persist_reset_all_keybindings_at(&path, standalone)
}

#[cfg(any(test, feature = "test-support"))]
pub fn persist_reset_all_keybindings() -> std::io::Result<()> {
    Ok(())
}

/// Persist `global_toggle_window_hotkey` at `[desktop]` (or top-level in
/// standalone config). `None` removes the key so platform default applies;
/// `Some("")` writes an explicit empty string so the hotkey stays disabled.
fn persist_global_toggle_window_hotkey_at(
    path: &std::path::Path,
    standalone: bool,
    value: Option<&str>,
) -> std::io::Result<()> {
    const KEY: &str = "global_toggle_window_hotkey";
    let mut text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(error),
    };
    let tolerated_duplicate = match parse(&text, standalone) {
        Ok(_) => false,
        Err(error) if is_duplicate_table(&error) => true,
        Err(error) => {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, error));
        }
    };
    let mut lines: Vec<String> = text.lines().map(str::to_owned).collect();
    let (start, end, needs_desktop_header) = if standalone {
        let first_table = lines
            .iter()
            .position(|line| line.trim_start().starts_with('['))
            .unwrap_or(lines.len());
        (0, first_table, false)
    } else if let Some(header_idx) = lines
        .iter()
        .position(|line| table_header_name(line) == Some("desktop"))
    {
        let section_end = lines[header_idx + 1..]
            .iter()
            .position(|line| line.trim_start().starts_with('['))
            .map_or(lines.len(), |offset| header_idx + 1 + offset);
        (header_idx + 1, section_end, false)
    } else {
        (lines.len(), lines.len(), true)
    };

    let existing = lines[start..end].iter().position(|line| {
        line.split_once('=')
            .is_some_and(|(candidate, _)| candidate.trim() == KEY)
    });

    match value {
        Some(raw) => {
            let entry = format!("{KEY} = {}", toml_basic_string(raw));
            if let Some(rel) = existing {
                lines[start + rel] = entry;
            } else if needs_desktop_header {
                if !lines.is_empty() && !lines.last().is_some_and(|l| l.trim().is_empty()) {
                    lines.push(String::new());
                }
                lines.push("[desktop]".to_owned());
                lines.push(entry);
            } else {
                lines.insert(start, entry);
            }
        }
        None => {
            if let Some(rel) = existing {
                lines.remove(start + rel);
            }
        }
    }

    text = lines.join("\n");
    if !text.is_empty() {
        text.push('\n');
    }
    match parse(&text, standalone) {
        Ok(_) => {}
        Err(error)
            if tolerated_duplicate
                && is_duplicate_table(&error)
                && parse(&desktop_sections(&text, standalone), standalone).is_ok() => {}
        Err(error) => {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, error));
        }
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let temporary = path.with_extension("toml.tmp");
    fs::write(&temporary, text)?;
    fs::rename(temporary, path)
}

/// Freshly load `global_toggle_window_hotkey` from disk.
#[cfg(not(any(test, feature = "test-support")))]
pub fn load_global_toggle_window_hotkey() -> Option<String> {
    load_config().global_toggle_window_hotkey
}

#[cfg(any(test, feature = "test-support"))]
pub fn load_global_toggle_window_hotkey() -> Option<String> {
    get().global_toggle_window_hotkey.clone()
}

/// Persist `global_toggle_window_hotkey`. `None` removes the entry (platform
/// default); `Some("")` persists an explicit disable.
#[cfg(not(any(test, feature = "test-support")))]
pub fn persist_global_toggle_window_hotkey(value: Option<&str>) -> std::io::Result<()> {
    let path = path();
    let standalone = std::env::var_os("JCODE_DESKTOP_CONFIG").is_some();
    persist_global_toggle_window_hotkey_at(&path, standalone, value)
}

#[cfg(any(test, feature = "test-support"))]
pub fn persist_global_toggle_window_hotkey(_value: Option<&str>) -> std::io::Result<()> {
    Ok(())
}

#[cfg(not(any(test, feature = "test-support")))]
pub fn persist_sounds_enabled(enabled: bool) -> std::io::Result<()> {
    persist_sounds_enabled_at(
        &path(),
        std::env::var_os("JCODE_DESKTOP_CONFIG").is_some(),
        enabled,
    )
}

#[cfg(any(test, feature = "test-support"))]
pub fn persist_sounds_enabled(_enabled: bool) -> std::io::Result<()> {
    Ok(())
}

#[cfg(not(any(test, feature = "test-support")))]
pub fn persist_show_account_email(show: bool) -> std::io::Result<()> {
    persist_value_at(
        &path(),
        std::env::var_os("JCODE_DESKTOP_CONFIG").is_some(),
        "workspace",
        "show_account_email",
        if show { "true" } else { "false" },
    )
}

#[cfg(any(test, feature = "test-support"))]
pub fn persist_show_account_email(_show: bool) -> std::io::Result<()> {
    Ok(())
}

#[cfg(not(any(test, feature = "test-support")))]
pub fn persist_showcase_keys(enabled: bool) -> std::io::Result<()> {
    persist_value_at(
        &path(),
        std::env::var_os("JCODE_DESKTOP_CONFIG").is_some(),
        "workspace",
        "showcase_keys",
        if enabled { "true" } else { "false" },
    )
}

#[cfg(any(test, feature = "test-support"))]
pub fn persist_showcase_keys(_enabled: bool) -> std::io::Result<()> {
    Ok(())
}

fn persist_sounds_enabled_at(
    path: &std::path::Path,
    standalone: bool,
    enabled: bool,
) -> std::io::Result<()> {
    persist_value_at(
        path,
        standalone,
        "sounds",
        "enabled",
        if enabled { "true" } else { "false" },
    )
}

fn load() -> DesktopConfig {
    let config = load_config();
    jcode_desktop_i18n::set_locale_from_config(config.appearance.language.as_deref());
    config
}

fn load_config() -> DesktopConfig {
    // Unit tests must not depend on whoever runs them. Reading the developer's
    // ~/.jcode/config.toml made theme-colour assertions pass or fail with
    // their chosen theme. Tests that need a file set JCODE_DESKTOP_CONFIG.
    if cfg!(any(test, feature = "test-support"))
        && std::env::var_os("JCODE_DESKTOP_CONFIG").is_none()
    {
        return DesktopConfig::default();
    }
    let path = path();
    match fs::read_to_string(&path) {
        Ok(text) => match parse(&text, std::env::var_os("JCODE_DESKTOP_CONFIG").is_some()) {
            Ok(config) => config.normalize(),
            Err(error) => {
                eprintln!(
                    "ignoring invalid desktop config {}: {error}",
                    path.display()
                );
                DesktopConfig::default()
            }
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => DesktopConfig::default(),
        Err(error) => {
            eprintln!("failed to read desktop config {}: {error}", path.display());
            DesktopConfig::default()
        }
    }
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct JcodeConfig {
    desktop: DesktopConfig,
}

fn parse(text: &str, standalone: bool) -> Result<DesktopConfig, toml::de::Error> {
    if standalone {
        toml::from_str(text)
    } else {
        toml::from_str::<JcodeConfig>(text).map(|config| config.desktop)
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn display_settings_validate_every_supported_mode() {
        let defaults = super::DisplayConfig::default();
        for mode in ["off", "inline", "full", "pinned", "file"] {
            assert_eq!(
                defaults
                    .with_setting("diff_display", mode)
                    .unwrap()
                    .value("diff_display")
                    .as_deref(),
                Some(mode)
            );
        }
        let mut cycling = defaults.clone();
        for _ in 0..5 {
            cycling = cycling.with_setting("diff_display", "cycle").unwrap();
        }
        assert_eq!(cycling.diff_display, defaults.diff_display);
        for mode in ["off", "full", "current"] {
            assert_eq!(
                defaults
                    .with_setting("thinking_display", mode)
                    .unwrap()
                    .value("thinking_display")
                    .as_deref(),
                Some(mode)
            );
        }
        for mode in ["left", "center", "right"] {
            assert_eq!(
                defaults
                    .with_setting("alignment", mode)
                    .unwrap()
                    .value("alignment")
                    .as_deref(),
                Some(mode)
            );
        }
        for key in [
            "compact_notifications",
            "show_agentgrep_output",
            "tool_call_details",
            "debug_visual",
            "screenshot_mode",
            "collapse_process",
            "show_response_stats",
        ] {
            assert_eq!(
                defaults
                    .with_setting(key, "on")
                    .unwrap()
                    .value(key)
                    .as_deref(),
                Some("true")
            );
            assert_eq!(
                defaults
                    .with_setting(key, "off")
                    .unwrap()
                    .value(key)
                    .as_deref(),
                Some("false")
            );
            assert_ne!(
                defaults.with_setting(key, "toggle").unwrap().value(key),
                defaults.value(key)
            );
            assert!(defaults.with_setting(key, "maybe").is_err());
        }
        assert!(defaults.with_setting("alignment", "up").is_err());
        assert!(defaults.with_setting("thinking_display", "hidden").is_err());
        assert!(defaults.with_setting("unknown", "on").is_err());
        assert_eq!(defaults, super::DisplayConfig::default());
    }

    #[test]
    fn display_preferences_roundtrip_without_overwriting_neighbors() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("config.toml");
        std::fs::write(&path, "# user comment\n[desktop.appearance]\ntheme = \"pure_black\"\n[desktop.display]\nthinking_display = \"full\" # retained\n").unwrap();
        super::persist_value_at(&path, false, "display", "thinking_display", "\"current\"")
            .unwrap();
        let text = std::fs::read_to_string(path).unwrap();
        assert!(text.contains("# user comment"));
        assert!(text.contains("# retained"));
        assert!(text.contains("theme = \"pure_black\""));
        let config = super::parse(&text, false).unwrap();
        assert_eq!(
            config.display.thinking_display,
            super::ThinkingDisplay::Current
        );
    }
    use super::*;

    #[test]
    fn global_voice_defaults_off_without_implicit_devices() {
        let defaults = DesktopConfig::default();
        assert!(!defaults.voice.global_hold);
        assert!(defaults.voice.global_devices.is_empty());
        for standalone in [false, true] {
            let prefix = if standalone { "voice" } else { "desktop.voice" };
            for text in [String::new(), format!("[{prefix}]\n")] {
                let voice = parse(&text, standalone).unwrap().voice;
                assert!(!voice.global_hold);
                assert!(voice.global_devices.is_empty());
            }
        }
    }

    #[test]
    fn global_voice_parses_explicit_opt_in_and_device_paths() {
        let device = "/dev/input/by-path/platform-i8042-serio-0-event-kbd";
        for standalone in [false, true] {
            let prefix = if standalone { "voice" } else { "desktop.voice" };
            let text = format!("[{prefix}]\nglobal_hold = true\nglobal_devices = ['{device}']\n");
            let voice = parse(&text, standalone).unwrap().voice;
            assert!(voice.global_hold);
            assert_eq!(voice.global_devices, vec![PathBuf::from(device)]);
            assert_eq!(voice.spawn_working_dir, None);
            let voice = parse(
                &format!("[{prefix}]\nspawn_working_dir = '/repo'\n"),
                standalone,
            )
            .unwrap()
            .voice;
            assert_eq!(voice.spawn_working_dir, Some(PathBuf::from("/repo")));
            let voice = parse(&format!("[{prefix}]\nglobal_hold = true\n"), standalone)
                .unwrap()
                .voice;
            assert!(voice.global_hold);
            assert!(voice.global_devices.is_empty());
            let voice = parse(
                &format!("[{prefix}]\nglobal_devices = ['{device}']\n"),
                standalone,
            )
            .unwrap()
            .voice;
            assert!(!voice.global_hold);
            assert_eq!(voice.global_devices, vec![PathBuf::from(device)]);
            for invalid in [
                "global_hold = 'true'",
                "global_devices = 'all'",
                "global_devices = [42]",
            ] {
                assert!(parse(&format!("[{prefix}]\n{invalid}\n"), standalone).is_err());
            }
        }
    }

    #[test]
    fn account_sign_in_choice_survives_restart_without_changing_other_settings() {
        assert!(!DesktopConfig::default().workspace.account_sign_in_handled);
        for standalone in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("config.toml");
            let original = "# keep shared configuration\nmodel = 'keep-me'\n";
            fs::write(&path, original).unwrap();
            for _ in 0..2 {
                persist_value_at(
                    &path,
                    standalone,
                    "workspace",
                    "account_sign_in_handled",
                    "true",
                )
                .unwrap();
                let text = fs::read_to_string(&path).unwrap();
                assert!(text.starts_with(original));
                assert!(
                    parse(&text, standalone)
                        .unwrap()
                        .workspace
                        .account_sign_in_handled
                );
                assert_eq!(text.matches("account_sign_in_handled =").count(), 1);
            }
        }
    }

    #[test]
    fn sounds_default_off_and_persist_without_rewriting_other_preferences() {
        assert!(!DesktopConfig::default().sounds.enabled);
        for standalone in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("config.toml");
            let original = "# keep shared configuration\nmodel = 'keep-me'\n";
            fs::write(&path, original).unwrap();
            assert!(!parse(original, standalone).unwrap().sounds.enabled);
            for enabled in [true, false, true] {
                persist_sounds_enabled_at(&path, standalone, enabled).unwrap();
                let text = fs::read_to_string(&path).unwrap();
                assert!(text.starts_with(original));
                assert_eq!(parse(&text, standalone).unwrap().sounds.enabled, enabled);
                assert_eq!(text.matches("enabled =").count(), 1);
            }
        }
    }

    #[test]
    fn remote_preferences_default_local_and_normalize_safe_unique_targets() {
        let defaults = DesktopConfig::default();
        assert!(defaults.workspace.default_remote_host.is_none());
        assert!(defaults.workspace.remote_hosts.is_empty());
        let config = parse(
            "[workspace]\ndefault_remote_host = '  user@desktop  '\nremote_hosts = [' desktop ', 'desktop', '', '-Fbad', 'user@[::1]', 'other']\n",
            true,
        ).unwrap().normalize();
        assert_eq!(
            config.workspace.default_remote_host.as_deref(),
            Some("user@desktop")
        );
        assert_eq!(
            config.workspace.remote_hosts,
            ["desktop", "user@[::1]", "other"]
        );
        for host in ["", "   ", "-oProxyCommand=bad", "a b"] {
            let text = format!("[workspace]\ndefault_remote_host = {host:?}\n");
            assert!(
                parse(&text, true)
                    .unwrap()
                    .normalize()
                    .workspace
                    .default_remote_host
                    .is_none()
            );
        }
    }

    #[test]
    fn remote_preferences_persist_shared_and_standalone_and_switch_back_local() {
        for standalone in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("config.toml");
            let section = if standalone {
                "workspace"
            } else {
                "desktop.workspace"
            };
            fs::write(&path, format!("# preserve this\nmodel = 'shared-model'\n[{section}] # workspace preferences\nsidebar = false\n# host preference\n")).unwrap();
            persist_default_remote_host_at(&path, standalone, Some(" user@desktop ")).unwrap();
            persist_remote_hosts_at(
                &path,
                standalone,
                &[
                    " desktop ".into(),
                    "desktop".into(),
                    "user@[::1]".into(),
                    "-bad".into(),
                ],
            )
            .unwrap();
            let text = fs::read_to_string(&path).unwrap();
            for preserved in [
                "# preserve this",
                "model = 'shared-model'",
                "# workspace preferences",
                "sidebar = false",
                "# host preference",
            ] {
                assert!(text.contains(preserved));
            }
            let config = parse(&text, standalone).unwrap().normalize();
            assert_eq!(
                config.workspace.default_remote_host.as_deref(),
                Some("user@desktop")
            );
            assert_eq!(config.workspace.remote_hosts, ["desktop", "user@[::1]"]);
            for local in [None, Some(""), Some("   ")] {
                persist_default_remote_host_at(&path, standalone, local).unwrap();
                let text = fs::read_to_string(&path).unwrap();
                assert!(text.contains("default_remote_host = \"\""));
                assert_eq!(text.matches("default_remote_host =").count(), 1);
                let config = parse(&text, standalone).unwrap().normalize();
                assert!(config.workspace.default_remote_host.is_none());
                assert_eq!(config.workspace.remote_hosts, ["desktop", "user@[::1]"]);
            }
            persist_remote_hosts_at(&path, standalone, &[]).unwrap();
            assert!(
                parse(&fs::read_to_string(path).unwrap(), standalone)
                    .unwrap()
                    .workspace
                    .remote_hosts
                    .is_empty()
            );
        }
    }

    #[test]
    fn invalid_remote_preferences_do_not_overwrite_config() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let original = "# original\nmodel = 'keep'\n";
        fs::write(&path, original).unwrap();
        for host in ["-Fbad", "user@-host", "host\n"] {
            assert_eq!(
                persist_default_remote_host_at(&path, false, Some(host))
                    .unwrap_err()
                    .kind(),
                std::io::ErrorKind::InvalidInput
            );
            assert_eq!(fs::read_to_string(&path).unwrap(), original);
        }
        fs::write(&path, "[invalid").unwrap();
        assert!(persist_default_remote_host_at(&path, false, Some("desktop")).is_err());
        assert_eq!(fs::read_to_string(path).unwrap(), "[invalid");
    }

    #[test]
    fn remote_preferences_preserve_inline_comments_and_replace_multiline_values() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, "[desktop.workspace]\ndefault_remote_host = 'old' # chosen host\nremote_hosts = [\n  'old',\n  'other',\n] # saved targets\nsidebar = false # untouched\n").unwrap();
        persist_default_remote_host_at(&path, false, None).unwrap();
        persist_remote_hosts_at(&path, false, &["new".into()]).unwrap();
        let text = fs::read_to_string(path).unwrap();
        assert!(text.contains("default_remote_host = \"\" # chosen host"));
        assert!(text.contains("# saved targets"));
        assert!(text.contains("sidebar = false # untouched"));
        let config = parse(&text, false).unwrap().normalize();
        assert!(config.workspace.default_remote_host.is_none());
        assert_eq!(config.workspace.remote_hosts, ["new"]);
    }

    #[test]
    fn pinned_directory_round_trips_in_shared_and_standalone_config() {
        for standalone in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("config.toml");
            fs::write(&path, "# keep this comment\n").unwrap();
            let directory = "/home/person/project with 'quotes' and \"double quotes\"";
            persist_pinned_working_dir_at(&path, standalone, directory).unwrap();
            persist_theme_at(&path, standalone, "neutral-light").unwrap();
            let text = fs::read_to_string(&path).unwrap();
            assert!(text.contains("# keep this comment"));
            let config = parse(&text, standalone).unwrap();
            assert_eq!(
                config.workspace.pinned_working_dir.as_deref(),
                Some(directory)
            );
            assert_eq!(config.appearance.theme, "neutral-light");
        }
    }

    #[test]
    fn appearance_language_defaults_unset_and_normalizes_empty_values() {
        assert!(DesktopConfig::default().appearance.language.is_none());
        for standalone in [false, true] {
            let prefix = if standalone { "appearance" } else { "desktop.appearance" };
            for text in [String::new(), format!("[{prefix}]\n")] {
                let config = parse(&text, standalone).unwrap().normalize();
                assert!(config.appearance.language.is_none());
            }
            let config = parse(&format!("[{prefix}]\nlanguage = \"  en  \"\n"), standalone)
                .unwrap()
                .normalize();
            assert_eq!(config.appearance.language.as_deref(), Some("en"));
            let config = parse(&format!("[{prefix}]\nlanguage = \"   \"\n"), standalone)
                .unwrap()
                .normalize();
            assert!(config.appearance.language.is_none());
        }
    }

    #[test]
    fn ai_font_parses_in_shared_and_standalone_config_without_ui_override() {
        for (text, standalone) in [
            ("[desktop.appearance]\nai_font = \"Urbanist\"", false),
            ("[appearance]\nai_font = \"Urbanist\"", true),
        ] {
            let config = parse(text, standalone).unwrap();
            assert_eq!(config.appearance.ai_font.as_deref(), Some("Urbanist"));
            assert!(config.appearance.ui_font.is_none());
            assert!(config.appearance.mono_font.is_none());
        }
        assert!(DesktopConfig::default().appearance.ai_font.is_none());
    }

    #[test]
    fn theme_defaults_to_neutral_dark_and_preserves_explicit_preferences() {
        assert_eq!(DesktopConfig::default().appearance.theme, "neutral-dark");
        for standalone in [false, true] {
            let section = if standalone {
                "appearance"
            } else {
                "desktop.appearance"
            };
            for text in [String::new(), format!("[{section}]\ntext_scale = 1.25\n")] {
                assert_eq!(
                    parse(&text, standalone).unwrap().appearance.theme,
                    "neutral-dark"
                );
            }
            for preset in crate::theme::ThemePreset::ALL {
                let text = format!("[{section}]\ntheme = {:?}\n", preset.id());
                assert_eq!(
                    parse(&text, standalone).unwrap().appearance.theme,
                    preset.id()
                );
            }
        }
    }

    #[test]
    fn partial_config_keeps_safe_defaults_and_normalizes_ranges() {
        let config: DesktopConfig = toml::from_str(
            r##"
            [appearance]
            theme = "neutral-dark"
            text_scale = 9.0
            [appearance.colors]
            accent = "#ff00aa"
            [workspace]
            sidebar = false
            session_refresh_seconds = 0
            [terminal]
            scrollback_lines = 12
        "##,
        )
        .unwrap();
        let config = config.normalize();
        assert_eq!(config.appearance.text_scale, 1.0);
        assert_eq!(config.appearance.layout_mode, LayoutMode::FolderTabs);
        assert_eq!(config.appearance.theme, "neutral-dark");
        assert_eq!(config.appearance.colors["accent"], "#ff00aa");
        assert!(!config.workspace.sidebar);
        assert_eq!(config.workspace.session_refresh_seconds, 5);
        assert_eq!(config.terminal.scrollback_lines, 100);
    }

    #[test]
    fn desktop_section_coexists_with_shared_jcode_settings() {
        let config = parse(
            r#"
                model = "openai:gpt-5"
                [desktop.workspace]
                sidebar = false
            "#,
            false,
        )
        .unwrap();
        assert!(!config.workspace.sidebar);
        assert_eq!(config.appearance.text_scale, 1.0);
    }

    #[test]
    fn persisting_theme_preserves_shared_settings_and_comments() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(
            &path,
            "# keep me\nmodel = \"openai:gpt-5\"\n[desktop.appearance] # ui\ntext_scale = 1.25\n",
        )
        .unwrap();
        persist_theme_at(&path, false, "neutral-light").unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("# keep me"));
        assert!(text.contains("model = \"openai:gpt-5\""));
        assert!(text.contains("text_scale = 1.25"));
        assert_eq!(
            parse(&text, false).unwrap().appearance.theme,
            "neutral-light"
        );
        persist_theme_at(&path, false, "warm-studio").unwrap();
        let text = fs::read_to_string(path).unwrap();
        assert_eq!(text.matches("theme =").count(), 1);
        assert_eq!(parse(&text, false).unwrap().appearance.theme, "warm-studio");
    }

    #[test]
    fn layout_mode_defaults_to_folder_tabs_and_persists_without_losing_config() {
        assert_eq!(
            DesktopConfig::default().appearance.layout_mode,
            LayoutMode::FolderTabs
        );
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, "# keep me\nmodel = \"openai:gpt-5\"\n").unwrap();

        persist_layout_mode_at(&path, false, LayoutMode::Normal).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("# keep me"));
        assert!(text.contains("model = \"openai:gpt-5\""));
        assert_eq!(
            parse(&text, false).unwrap().appearance.layout_mode,
            LayoutMode::Normal
        );

        persist_layout_mode_at(&path, false, LayoutMode::FolderTabs).unwrap();
        let text = fs::read_to_string(path).unwrap();
        assert_eq!(text.matches("layout_mode =").count(), 1);
        assert_eq!(
            parse(&text, false).unwrap().appearance.layout_mode,
            LayoutMode::FolderTabs
        );
    }

    #[test]
    fn language_persists_in_shared_and_standalone_config() {
        for standalone in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("config.toml");
            fs::write(&path, "# keep me\nmodel = \"openai:gpt-5\"\n").unwrap();

            persist_language_at(&path, standalone, "zh-CN").unwrap();
            let text = fs::read_to_string(&path).unwrap();
            assert!(text.contains("# keep me"));
            let section = if standalone {
                "[appearance]"
            } else {
                "[desktop.appearance]"
            };
            assert!(
                text.contains(section),
                "missing {section} in persisted language config"
            );
            let config = parse(&text, standalone).unwrap();
            assert_eq!(config.appearance.language.as_deref(), Some("zh-CN"));

            persist_language_at(&path, standalone, "en").unwrap();
            let text = fs::read_to_string(path).unwrap();
            assert_eq!(text.matches("language =").count(), 1);
            let config = parse(&text, standalone).unwrap();
            assert_eq!(config.appearance.language.as_deref(), Some("en"));
        }
    }
}

/// toml reports a repeated header as "invalid table header\nduplicate key ...".
fn is_duplicate_table(error: &toml::de::Error) -> bool {
    error.message().contains("duplicate key")
}

/// Only the tables Desktop owns, so they can be validated on their own when
/// an unrelated part of the shared file does not parse.
fn desktop_sections(text: &str, standalone: bool) -> String {
    if standalone {
        return text.to_owned();
    }
    let mut owned = false;
    let mut out = String::new();
    for line in text.lines() {
        let header = line.split('#').next().unwrap_or_default().trim();
        if header.starts_with('[') {
            let name = header.trim_matches(|c| c == '[' || c == ']').trim();
            owned = name == "desktop" || name.starts_with("desktop.");
        }
        if owned {
            out.push_str(line);
            out.push('\n');
        }
    }
    out
}

#[cfg(test)]
mod persist_tolerance_tests {
    #[test]
    fn duplicate_inside_desktop_sections_is_still_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let original = "[desktop.workspace]\nsidebar = true\n\n[desktop.workspace]\n";
        std::fs::write(&path, original).unwrap();
        assert!(super::persist_pinned_working_dir_at(&path, false, "/tmp/project").is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
    }

    #[test]
    fn pinned_dir_updates_in_place_beside_a_duplicate_table() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            "[display.colors]\n\n[desktop.workspace]\npinned_working_dir = \"/old\"\n\n[display.colors]\nai = \"#ffaa00\"\n",
        )
        .unwrap();
        super::persist_pinned_working_dir_at(&path, false, "/tmp/project").unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "[display.colors]\n\n[desktop.workspace]\npinned_working_dir = \"/tmp/project\"\n\n[display.colors]\nai = \"#ffaa00\"\n"
        );
    }

    #[test]
    fn pinned_dir_saves_despite_unrelated_duplicate_table() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let original = "[display.colors]\n\n[display.colors]\n";
        std::fs::write(&path, original).unwrap();
        super::persist_pinned_working_dir_at(&path, false, "/tmp/project").unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.starts_with(original));
        assert!(text.contains("[desktop.workspace]\npinned_working_dir = \"/tmp/project\""));
    }

    #[test]
    fn clear_pinned_working_dir_removes_entry_and_preserves_siblings() {
        for standalone in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("config.toml");
            let section = if standalone {
                "[workspace]"
            } else {
                "[desktop.workspace]"
            };
            std::fs::write(
                &path,
                format!("{section}\nsidebar = true\npinned_working_dir = \"/tmp/deleted\"\n"),
            )
            .unwrap();
            super::clear_pinned_working_dir_at(&path, standalone).unwrap();
            let text = std::fs::read_to_string(&path).unwrap();
            assert!(!text.contains("pinned_working_dir"));
            assert!(text.contains("sidebar = true"));
            let parsed = super::parse(&text, standalone).unwrap().normalize();
            assert_eq!(parsed.workspace.pinned_working_dir, None);
        }
    }
}

#[cfg(test)]
mod workspace_preference_tests {
    use super::*;

    #[test]
    fn workspace_preferences_default_and_normalize_roundtrip() {
        let defaults = WorkspaceConfig::default();
        assert!(defaults.project_aliases.is_empty());
        assert!(defaults.hidden_projects.is_empty());
        assert!(defaults.hidden_quota_entries.is_empty());
        assert_eq!(defaults.quota_display_mode, QuotaDisplayMode::Remaining);
        assert_eq!(defaults.close_to_tray, cfg!(target_os = "windows"));
        assert_eq!(
            DesktopConfig::default().wallpaper,
            crate::wallpaper::WallpaperConfig::default()
        );

        for standalone in [false, true] {
            let prefix = if standalone {
                "workspace"
            } else {
                "desktop.workspace"
            };
            let config = parse(&format!("[{prefix}]\n"), standalone)
                .unwrap()
                .normalize();
            assert!(config.workspace.project_aliases.is_empty());
            assert!(config.workspace.hidden_projects.is_empty());
            assert!(config.workspace.hidden_quota_entries.is_empty());
            assert_eq!(config.workspace.quota_display_mode, QuotaDisplayMode::Remaining);
            assert_eq!(config.workspace.close_to_tray, cfg!(target_os = "windows"));
            assert_eq!(
                config.wallpaper,
                crate::wallpaper::WallpaperConfig::default()
            );
        }

        let config = parse(
            r#"
            [workspace]
            project_aliases = { ' D:\repo\one ' = ' One ', ' ' = 'ignored', 'empty' = '  ' }
            hidden_projects = [" a ", "b", "a", "", "  "]
            hidden_quota_entries = [" account:openai ", "relay:magpie:chatgpt", "account:openai", "", "  "]
            close_to_tray = false
            "#,
            true,
        )
        .unwrap()
        .normalize();
        assert_eq!(config.workspace.project_aliases.len(), 1);
        assert_eq!(
            config
                .workspace
                .project_aliases
                .get(r"D:\repo\one")
                .map(String::as_str),
            Some("One")
        );
        assert_eq!(config.workspace.hidden_projects, ["a", "b"]);
        assert_eq!(
            config.workspace.hidden_quota_entries,
            ["account:openai", "relay:magpie:chatgpt"]
        );
        assert!(!config.workspace.close_to_tray);

        let normalized_paths = parse(
            r#"
            [workspace]
            pinned_working_dir = "   "
            hidden_projects = ['D:\Repo\App\', 'D:/Repo/App', 'ssh://dev/srv/app/', 'ssh://dev/srv/app']
            "#,
            true,
        )
        .unwrap()
        .normalize();
        assert_eq!(normalized_paths.workspace.pinned_working_dir, None);
        assert_eq!(normalized_paths.workspace.hidden_projects.len(), 2);
    }

    #[test]
    fn workspace_preferences_persist_preserving_shared_config() {
        let aliases = BTreeMap::from([(r"D:\repo\one".to_string(), "One".to_string())]);
        let hidden = vec!["a".to_string(), "b".to_string()];
        for standalone in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("config.toml");
            fs::write(&path, "# keep me\nmodel = \"openai:gpt-5\"\n").unwrap();

            persist_workspace_value_at(
                &path,
                standalone,
                "project_aliases",
                &toml_inline(&aliases).unwrap(),
            )
            .unwrap();
            persist_workspace_value_at(
                &path,
                standalone,
                "hidden_projects",
                &toml_inline(&hidden).unwrap(),
            )
            .unwrap();
            persist_workspace_value_at(
                &path,
                standalone,
                "hidden_quota_entries",
                &toml_inline(&[
                    " account:openai ".to_string(),
                    "relay:magpie:chatgpt".to_string(),
                ])
                .unwrap(),
            )
            .unwrap();
            persist_workspace_value_at(&path, standalone, "close_to_tray", "false").unwrap();

            let text = fs::read_to_string(&path).unwrap();
            assert!(text.contains("# keep me"));
            assert!(text.contains("model = \"openai:gpt-5\""));
            let config = parse(&text, standalone).unwrap().normalize();
            assert_eq!(config.workspace.project_aliases, aliases);
            assert_eq!(config.workspace.hidden_projects, hidden);
            assert_eq!(
                config.workspace.hidden_quota_entries,
                ["account:openai", "relay:magpie:chatgpt"]
            );
            assert_eq!(text.matches("hidden_quota_entries =").count(), 1);
            assert!(!config.workspace.close_to_tray);

            let updated = BTreeMap::from([(r"D:\repo\two".to_string(), "Two".to_string())]);
            persist_workspace_value_at(
                &path,
                standalone,
                "project_aliases",
                &toml_inline(&updated).unwrap(),
            )
            .unwrap();
            let text = fs::read_to_string(&path).unwrap();
            assert_eq!(text.matches("project_aliases =").count(), 1);
            let config = parse(&text, standalone).unwrap().normalize();
            assert_eq!(config.workspace.project_aliases, updated);
            assert_eq!(config.workspace.hidden_projects, hidden);
            assert_eq!(
                config.workspace.hidden_quota_entries,
                ["account:openai", "relay:magpie:chatgpt"]
            );
        }
    }

    #[test]
    fn wallpaper_preferences_persist_preserving_shared_config() {
        let wallpaper = crate::wallpaper::WallpaperConfig {
            mode: crate::wallpaper::WallpaperMode::Wallpaper,
            folders: vec![r"D:\walls".to_string()],
            selected: Some(r"D:\walls\a.png".to_string()),
            dim: 55,
            uniform_dim: false,
            dims: BTreeMap::from([(r"D:\walls\a.png".to_string(), 80)]),
            auto_switch: crate::wallpaper::WallpaperAutoSwitch::Random,
            auto_switch_minutes: 15,
            last_switched_at: Some(1_797_758_000),
        };
        for standalone in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("config.toml");
            fs::write(&path, "# keep me\nmodel = \"openai:gpt-5\"\n").unwrap();
            persist_wallpaper_at(&path, standalone, &wallpaper).unwrap();
            let text = fs::read_to_string(&path).unwrap();
            assert!(text.contains("# keep me"));
            assert!(text.contains("model = \"openai:gpt-5\""));
            let config = parse(&text, standalone).unwrap().normalize();
            assert_eq!(config.wallpaper, wallpaper);
        }

        // Older configs without auto_switch fields deserialize cleanly to defaults.
        let legacy = "[desktop.wallpaper]\nmode = \"wallpaper\"\ndim = 65\n";
        let parsed = parse(legacy, false).unwrap().normalize();
        assert_eq!(
            parsed.wallpaper.auto_switch,
            crate::wallpaper::WallpaperAutoSwitch::Off
        );
        assert_eq!(
            parsed.wallpaper.auto_switch_minutes,
            crate::wallpaper::DEFAULT_AUTO_SWITCH_MINUTES
        );
        assert_eq!(parsed.wallpaper.last_switched_at, None);
    }

    #[test]
    fn wallpaper_persist_replaces_existing_dims_subtable_without_duplicate_key() {
        let existing = concat!(
            "# keep me\n",
            "model = \"openai:gpt-5\"\n\n",
            "[desktop.wallpaper]\n",
            "dim = 80\n",
            "folders = ['D:\\BaiduNetdiskDownload\\CLI 壁纸']\n",
            "mode = \"wallpaper\"\n",
            "selected = 'D:\\BaiduNetdiskDownload\\CLI 壁纸\\a.png'\n",
            "uniform_dim = false\n\n",
            "[desktop.wallpaper.dims]\n",
            "'D:\\BaiduNetdiskDownload\\CLI 壁纸\\a.png' = 80\n",
            "'D:\\BaiduNetdiskDownload\\CLI 壁纸\\b -- test.png' = 75\n\n",
            "[desktop.workspace]\n",
            "account_sign_in_handled = true\n"
        );
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, existing).unwrap();

        let mut wallpaper = parse(existing, false).unwrap().normalize().wallpaper;
        assert_eq!(wallpaper.dims.len(), 2);
        wallpaper.auto_switch = crate::wallpaper::WallpaperAutoSwitch::Random;
        wallpaper.auto_switch_minutes = 15;

        persist_wallpaper_at(&path, false, &wallpaper).unwrap();
        let first_text = fs::read_to_string(&path).unwrap();
        assert!(!first_text.contains("[desktop.wallpaper.dims]"));
        assert!(first_text.contains("[desktop.workspace]"));
        let parsed = parse(&first_text, false).unwrap().normalize();
        assert_eq!(parsed.wallpaper, wallpaper);
        assert!(parsed.workspace.account_sign_in_handled);

        // Updating again after conversion to inline table also succeeds.
        wallpaper.auto_switch = crate::wallpaper::WallpaperAutoSwitch::Ordered;
        wallpaper.auto_switch_minutes = 5;
        persist_wallpaper_at(&path, false, &wallpaper).unwrap();
        let second_text = fs::read_to_string(&path).unwrap();
        let parsed = parse(&second_text, false).unwrap().normalize();
        assert_eq!(parsed.wallpaper, wallpaper);
    }

    #[test]
    fn wallpaper_persist_writes_all_nine_fields_once() {
        let existing = concat!(
            "model = \"openai:gpt-5\"\n\n",
            "[desktop.wallpaper]\n",
            "mode = \"default\"\n",
            "folders = []\n",
            "selected = \"\"\n",
            "dim = 20\n",
            "uniform_dim = true\n",
            "dims = {}\n",
            "auto_switch = \"off\"\n",
            "auto_switch_minutes = 1\n",
            "last_switched_at = 0\n"
        );
        let wallpaper = crate::wallpaper::WallpaperConfig {
            mode: crate::wallpaper::WallpaperMode::Wallpaper,
            folders: vec![r"D:\walls".to_string()],
            selected: Some(r"D:\walls\a.png".to_string()),
            dim: 55,
            uniform_dim: false,
            dims: BTreeMap::from([(r"D:\walls\a.png".to_string(), 80)]),
            auto_switch: crate::wallpaper::WallpaperAutoSwitch::Random,
            auto_switch_minutes: 15,
            last_switched_at: Some(1_797_758_000),
        };
        for standalone in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("config.toml");
            let seed = if standalone {
                existing.replace("[desktop.wallpaper]", "[wallpaper]")
            } else {
                existing.to_owned()
            };
            fs::write(&path, seed).unwrap();
            persist_wallpaper_at(&path, standalone, &wallpaper).unwrap();
            let text = fs::read_to_string(&path).unwrap();
            // All nine keys survive exactly once with the new values, the
            // shared keys are untouched, and the atomic temp file is gone
            // (the single rename landed).
            for key in [
                "mode",
                "folders",
                "selected",
                "dim",
                "uniform_dim",
                "dims",
                "auto_switch",
                "auto_switch_minutes",
                "last_switched_at",
            ] {
                assert_eq!(
                    text.matches(&format!("\n{key} =")).count()
                        + usize::from(text.starts_with(&format!("{key} ="))),
                    1,
                    "{key} must appear exactly once"
                );
            }
            assert!(text.contains("model = \"openai:gpt-5\""));
            assert!(!path.with_extension("toml.tmp").exists());
            let parsed = parse(&text, standalone).unwrap().normalize();
            assert_eq!(parsed.wallpaper, wallpaper);
        }
    }

    #[test]
    fn live_workspace_preferences_update_memory_only() {
        static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _guard = LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        assert!(set_project_alias("  ", Some("x")).is_err());
        set_project_alias(" /repo/one ", Some(" One ")).unwrap();
        assert_eq!(project_alias("/repo/one").as_deref(), Some("One"));
        assert_eq!(
            project_aliases().get("/repo/one").map(String::as_str),
            Some("One")
        );
        set_project_alias("/repo/one", Some("   ")).unwrap();
        assert!(project_alias("/repo/one").is_none());

        assert!(!is_project_hidden(" /repo/two "));
        hide_project(" /repo/two ").unwrap();
        hide_project("/repo/two").unwrap();
        assert!(is_project_hidden("/repo/two"));
        assert_eq!(hidden_projects(), ["/repo/two"]);
        unhide_project("/repo/two").unwrap();
        assert!(!is_project_hidden("/repo/two"));
        hide_project("/repo/one").unwrap();
        hide_project("/repo/three").unwrap();
        restore_all_hidden_projects().unwrap();
        assert!(hidden_projects().is_empty());
        assert!(hide_project("").is_err());

        restore_all_hidden_quota_entries().unwrap();
        assert!(!is_quota_entry_hidden(" account:openai "));
        hide_quota_entry(" account:openai ").unwrap();
        hide_quota_entry("account:openai").unwrap();
        assert!(is_quota_entry_hidden("account:openai"));
        assert_eq!(hidden_quota_entries(), ["account:openai"]);
        assert!(hide_quota_entry("  ").is_err());
        unhide_quota_entry("account:openai").unwrap();
        assert!(!is_quota_entry_hidden("account:openai"));
        hide_quota_entry("account:openai").unwrap();
        hide_quota_entry("relay:magpie:chatgpt").unwrap();
        restore_all_hidden_quota_entries().unwrap();
        assert!(hidden_quota_entries().is_empty());

        set_close_to_tray(true).unwrap();
        assert!(close_to_tray_enabled());
        assert!(close_to_tray_from_disk());
        set_close_to_tray(false).unwrap();
        assert!(!close_to_tray_enabled());
        assert!(!close_to_tray_from_disk());
        set_close_to_tray(cfg!(target_os = "windows")).unwrap();

        set_quota_display_mode(QuotaDisplayMode::Used).unwrap();
        assert_eq!(quota_display_mode(), QuotaDisplayMode::Used);
        set_quota_display_mode(QuotaDisplayMode::Remaining).unwrap();
        assert_eq!(quota_display_mode(), QuotaDisplayMode::Remaining);
    }

    #[test]
    fn quota_display_mode_parse_normalizes_case_and_falls_back() {
        assert_eq!(QuotaDisplayMode::default(), QuotaDisplayMode::Remaining);
        assert_eq!(QuotaDisplayMode::Remaining.as_str(), "remaining");
        assert_eq!(QuotaDisplayMode::Used.as_str(), "used");
        assert_eq!(QuotaDisplayMode::parse("REMAINING"), QuotaDisplayMode::Remaining);
        assert_eq!(QuotaDisplayMode::parse(" Used "), QuotaDisplayMode::Used);
        assert_eq!(QuotaDisplayMode::parse("uSeD"), QuotaDisplayMode::Used);
        assert_eq!(QuotaDisplayMode::parse("bogus"), QuotaDisplayMode::Remaining);
        assert_eq!(QuotaDisplayMode::parse(""), QuotaDisplayMode::Remaining);
        for (raw, expected) in [
            ("REMAINING", QuotaDisplayMode::Remaining),
            ("Used", QuotaDisplayMode::Used),
            ("unknown-mode", QuotaDisplayMode::Remaining),
        ] {
            let config = parse(
                &format!("[workspace]\nquota_display_mode = \"{raw}\"\n"),
                true,
            )
            .unwrap()
            .normalize();
            assert_eq!(config.workspace.quota_display_mode, expected, "{raw}");
        }
    }

    #[test]
    fn quota_display_mode_persists_losslessly() {
        for standalone in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("config.toml");
            fs::write(&path, "# keep me\nmodel = \"openai:gpt-5\"\n").unwrap();
            persist_workspace_value_at(
                &path,
                standalone,
                "quota_display_mode",
                &format!("\"{}\"", QuotaDisplayMode::Used.as_str()),
            )
            .unwrap();
            let text = fs::read_to_string(&path).unwrap();
            assert!(text.contains("# keep me"));
            assert!(text.contains("model = \"openai:gpt-5\""));
            assert_eq!(text.matches("quota_display_mode =").count(), 1);
            let config = parse(&text, standalone).unwrap().normalize();
            assert_eq!(config.workspace.quota_display_mode, QuotaDisplayMode::Used);
            persist_workspace_value_at(
                &path,
                standalone,
                "quota_display_mode",
                &format!("\"{}\"", QuotaDisplayMode::Remaining.as_str()),
            )
            .unwrap();
            let text = fs::read_to_string(&path).unwrap();
            assert_eq!(text.matches("quota_display_mode =").count(), 1);
            let config = parse(&text, standalone).unwrap().normalize();
            assert_eq!(
                config.workspace.quota_display_mode,
                QuotaDisplayMode::Remaining
            );
        }
    }

    #[test]
    fn hidden_sessions_roundtrip_and_update_memory() {
        let sessions = vec![
            " s-1 ".to_string(),
            "s-2".to_string(),
            "s-1".to_string(),
            "  ".to_string(),
        ];
        for standalone in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("config.toml");
            fs::write(&path, "# keep me\nmodel = \"openai:gpt-5\"\n").unwrap();
            persist_workspace_value_at(
                &path,
                standalone,
                "hidden_sessions",
                &toml_inline(&sessions).unwrap(),
            )
            .unwrap();
            let text = fs::read_to_string(&path).unwrap();
            assert!(text.contains("# keep me"));
            assert_eq!(text.matches("hidden_sessions =").count(), 1);
            let config = parse(&text, standalone).unwrap().normalize();
            assert_eq!(config.workspace.hidden_sessions, ["s-1", "s-2"]);
        }

        restore_all_hidden_sessions().unwrap();
        assert!(!is_session_hidden("s-1"));
        hide_session(" s-1 ").unwrap();
        hide_session("s-1").unwrap();
        assert!(is_session_hidden("s-1"));
        assert_eq!(hidden_sessions(), ["s-1"]);
        assert!(hide_session("  ").is_err());
        unhide_session("s-1").unwrap();
        assert!(!is_session_hidden("s-1"));
        hide_session("s-1").unwrap();
        hide_session("s-2").unwrap();
        restore_all_hidden_sessions().unwrap();
        assert!(hidden_sessions().is_empty());
    }

    #[test]
    fn collapse_process_defaults_enabled_in_app_and_roundtrips_toml() {
        assert!(DisplayConfig::default_collapse_process_in_app());
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, "# keep me\n[desktop.display]\ntool_call_details = false\n").unwrap();
        persist_value_at(&path, false, "display", "collapse_process", "true").unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("# keep me"));
        assert!(text.contains("tool_call_details = false"));
        assert!(parse(&text, false).unwrap().display.collapse_process);

        persist_value_at(&path, false, "display", "collapse_process", "false").unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert_eq!(text.matches("collapse_process =").count(), 1);
        assert!(!parse(&text, false).unwrap().display.collapse_process);
    }

    #[test]
    fn show_response_stats_defaults_disabled_and_roundtrips_toml() {
        assert!(!DisplayConfig::default().show_response_stats);
        let legacy = parse("[desktop.display]\ntool_call_details = false\n", false).unwrap();
        assert!(!legacy.display.show_response_stats);

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, "# keep me\n[desktop.display]\n").unwrap();
        persist_value_at(&path, false, "display", "show_response_stats", "true").unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("# keep me"));
        assert!(parse(&text, false).unwrap().display.show_response_stats);

        persist_value_at(&path, false, "display", "show_response_stats", "false").unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert_eq!(text.matches("show_response_stats =").count(), 1);
        assert!(!parse(&text, false).unwrap().display.show_response_stats);
    }

    #[test]
    fn text_scale_normalizes_steps_updates_memory_and_persists_cleanly() {
        assert_eq!(normalize_text_scale(f32::NAN), DEFAULT_TEXT_SCALE);
        assert_eq!(normalize_text_scale(f32::INFINITY), DEFAULT_TEXT_SCALE);
        assert_eq!(normalize_text_scale(0.1), MIN_TEXT_SCALE);
        assert_eq!(normalize_text_scale(9.0), MAX_TEXT_SCALE);
        assert_eq!(normalize_text_scale(1.1000001), 1.1);
        assert_eq!(format_text_scale_toml(1.0), "1.0");
        assert_eq!(format_text_scale_toml(1.2), "1.2");
        assert_eq!(format_text_scale_toml(1.25), "1.25");
        assert_eq!(format_text_scale_toml(2.0), "2.0");

        let previous = text_scale();
        let gen_before = text_scale_generation();
        assert_eq!(set_text_scale_memory(1.3), 1.3);
        assert_eq!(text_scale(), 1.3);
        assert!(text_scale_generation() > gen_before);
        assert_eq!(step_text_scale(1), 1.4);
        assert_eq!(step_text_scale(-1), 1.2);
        assert_eq!(set_text_scale_memory(previous), previous);

        for standalone in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("config.toml");
            fs::write(&path, "# keep\nmodel = \"openai:gpt-5\"\n").unwrap();
            persist_text_scale_at(&path, standalone, 1.4).unwrap();
            let text = fs::read_to_string(&path).unwrap();
            assert!(text.contains("# keep"));
            assert!(text.contains("text_scale = 1.4"));
            assert_eq!(parse(&text, standalone).unwrap().appearance.text_scale, 1.4);

            persist_text_scale_at(&path, standalone, 1.0).unwrap();
            let text = fs::read_to_string(&path).unwrap();
            assert_eq!(text.matches("text_scale =").count(), 1);
            assert!(text.contains("text_scale = 1.0"));
            assert_eq!(parse(&text, standalone).unwrap().appearance.text_scale, 1.0);
        }
    }

    #[test]
    fn caret_defaults_to_spring_liquid_with_preset_params() {
        assert_eq!(CaretStyle::default(), CaretStyle::SpringLiquid);
        assert_eq!(AppearanceConfig::default().caret_style, CaretStyle::SpringLiquid);
        let params = CaretStyle::SpringLiquid.default_params();
        assert_eq!(
            (params.smoothness, params.trail_strength, params.glow_strength),
            (0.55, 0.55, 0.0)
        );
        assert_eq!(CaretStyle::Classic.default_params().smoothness, 0.0);
        assert_eq!(CaretStyle::SoftGlide.default_params().smoothness, 0.50);
        assert_eq!(CaretStyle::Liquid.default_params().trail_strength, 0.65);
        assert_eq!(CaretStyle::Glow.default_params().glow_strength, 0.65);
        assert_eq!(CaretStyle::SpringGlow.default_params().glow_strength, 0.55);
        assert_eq!(AppearanceConfig::default().caret_smoothness, 0.55);
        assert_eq!(AppearanceConfig::default().caret_trail_strength, 0.55);
        assert_eq!(AppearanceConfig::default().caret_glow_strength, 0.0);
    }

    #[test]
    fn caret_legacy_toml_without_caret_fields_defaults_and_clamps() {
        let legacy = "[appearance]\ntext_scale = 1.1\n";
        let config = parse(legacy, true).unwrap().normalize();
        assert_eq!(config.appearance.caret_style, CaretStyle::SpringLiquid);
        assert_eq!(config.appearance.caret_smoothness, 0.55);
        assert_eq!(config.appearance.caret_trail_strength, 0.55);
        assert_eq!(config.appearance.caret_glow_strength, 0.0);

        let wild = "[appearance]\ncaret_style = \"glow\"\ncaret_smoothness = 5.0\ncaret_trail_strength = -1.0\ncaret_glow_strength = 2.5\n";
        let config = parse(wild, true).unwrap().normalize();
        assert_eq!(config.appearance.caret_style, CaretStyle::Glow);
        assert_eq!(config.appearance.caret_smoothness, 1.0);
        assert_eq!(config.appearance.caret_trail_strength, 0.0);
        assert_eq!(config.appearance.caret_glow_strength, 1.0);
        assert_eq!(normalize_caret_param(f32::NAN, 0.55), 0.55);
        assert_eq!(normalize_caret_param(f32::INFINITY, 0.55), 0.55);
    }

    #[test]
    fn caret_memory_setters_apply_preset_and_clamp() {
        let previous = caret_motion_settings();
        let applied = set_caret_style_memory(CaretStyle::SpringGlow);
        assert_eq!(applied.style, CaretStyle::SpringGlow);
        assert_eq!(applied.smoothness, 0.60);
        assert_eq!(applied.glow_strength, 0.55);
        assert_eq!(caret_motion_settings().style, CaretStyle::SpringGlow);
        assert_eq!(set_caret_smoothness_memory(9.0), 1.0);
        assert_eq!(set_caret_trail_strength_memory(-2.0), 0.0);
        assert_eq!(set_caret_glow_strength_memory(0.42), 0.42);
        assert!(set_reduce_motion_memory(true));
        assert!(reduce_motion());
        override_caret_restore(previous);
    }

    fn override_caret_restore(previous: CaretMotionSettings) {
        set_caret_motion_memory(previous);
    }

    #[test]
    fn caret_persists_roundtrip_in_temp_file() {
        let settings = CaretMotionSettings {
            style: CaretStyle::SpringLiquid,
            smoothness: 0.70,
            trail_strength: 0.40,
            glow_strength: 0.10,
            reduce_motion: true,
        };
        for standalone in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("config.toml");
            fs::write(&path, "# keep\nmodel = \"openai:gpt-5\"\n").unwrap();
            persist_caret_motion_at(&path, standalone, settings).unwrap();
            let text = fs::read_to_string(&path).unwrap();
            assert!(text.contains("caret_style = \"spring_liquid\""), "{text}");
            assert_eq!(text.matches("caret_smoothness =").count(), 1);
            let config = parse(&text, standalone).unwrap().normalize();
            assert_eq!(config.appearance.caret_style, CaretStyle::SpringLiquid);
            assert_eq!(config.appearance.caret_smoothness, 0.70);
            assert_eq!(config.appearance.caret_trail_strength, 0.40);
            assert_eq!(config.appearance.caret_glow_strength, 0.10);
            assert!(config.appearance.reduce_motion);
        }
    }

    #[test]
    fn keybindings_legacy_config_without_section_defaults_empty() {
        // Old config files have no [desktop.keybindings] section at all.
        let legacy = "[desktop.display]\ncollapse_process = false\n";
        let config = parse(legacy, false).unwrap().normalize();
        assert!(config.keybindings.overrides.is_empty());
        assert_eq!(config.keybindings.customized_count(), 0);
        // Standalone form (used by isolated test files) also defaults.
        let standalone = parse("[display]\ncollapse_process = false\n", true)
            .unwrap()
            .normalize();
        assert!(standalone.keybindings.overrides.is_empty());
    }

    #[test]
    fn keybindings_roundtrip_custom_disable_and_default() {
        let text = "[desktop.keybindings]\nnew-session = \"ctrl-alt-n\" # mine\nclose-panel = \"none\"\nzoom-in = \"default\"\nquit-app = \"\"\n";
        let config = parse(text, false).unwrap().normalize();
        assert_eq!(
            config.keybindings.raw_override("new-session"),
            Some("ctrl-alt-n")
        );
        assert!(config.keybindings.is_customized("new-session"));
        assert!(config.keybindings.is_customized("close-panel"));
        assert!(!config.keybindings.is_customized("zoom-in"));
        assert!(!config.keybindings.is_customized("quit-app"));
        assert!(!config.keybindings.is_customized("missing"));
        assert_eq!(config.keybindings.customized_count(), 2);
    }

    #[test]
    fn keybindings_persist_preserves_comments_and_resets() {
        for standalone in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("config.toml");
            fs::write(&path, "# keep me\nmodel = \"openai:gpt-5\"\n").unwrap();
            persist_keybinding_override_at(&path, standalone, "new-session", Some("ctrl-alt-n"))
                .unwrap();
            persist_keybinding_override_at(&path, standalone, "close-panel", Some("none"))
                .unwrap();
            let text = fs::read_to_string(&path).unwrap();
            assert!(text.contains("# keep me"), "{text}");
            assert!(text.contains("new-session = \"ctrl-alt-n\""), "{text}");
            let config = parse(&text, standalone).unwrap().normalize();
            assert_eq!(config.keybindings.customized_count(), 2);

            // Re-saving replaces in place instead of duplicating the key.
            persist_keybinding_override_at(&path, standalone, "new-session", Some("ctrl-n"))
                .unwrap();
            let text = fs::read_to_string(&path).unwrap();
            assert_eq!(text.matches("new-session =").count(), 1, "{text}");

            // Resetting one binding removes only its entry.
            persist_keybinding_override_at(&path, standalone, "new-session", None).unwrap();
            let text = fs::read_to_string(&path).unwrap();
            assert!(!text.contains("new-session"), "{text}");
            assert!(text.contains("# keep me"), "{text}");
            let config = parse(&text, standalone).unwrap().normalize();
            assert_eq!(config.keybindings.raw_override("close-panel"), Some("none"));

            // Reset-all clears the whole section but leaves the rest intact.
            persist_reset_all_keybindings_at(&path, standalone).unwrap();
            let text = fs::read_to_string(&path).unwrap();
            assert!(!text.contains("close-panel"), "{text}");
            assert!(text.contains("# keep me"), "{text}");
            let config = parse(&text, standalone).unwrap().normalize();
            assert!(config.keybindings.overrides.is_empty());
        }
    }

    #[test]
    fn global_toggle_window_hotkey_parse_validate_and_format() {
        assert_eq!(
            default_global_toggle_window_hotkey_for(true),
            "ctrl-alt-o"
        );
        assert_eq!(
            default_global_toggle_window_hotkey_for(false),
            "ctrl-cmd-i"
        );
        assert_eq!(
            parse_global_hotkey_spec("Alt+Ctrl+O").unwrap().canonical_string_for(false),
            "ctrl-alt-o"
        );
        assert_eq!(
            parse_global_hotkey_spec("ctrl-cmd-i").unwrap().canonical_string_for(true),
            "ctrl-cmd-i"
        );
        assert_eq!(
            parse_global_hotkey_spec("win-shift-space").unwrap().canonical_string_for(false),
            "shift-super-space"
        );
        assert_eq!(
            parse_global_hotkey_spec("F9").unwrap().canonical_string_for(false),
            "f9"
        );
        assert_eq!(
            format_global_hotkey_label_for("ctrl-alt-o", false),
            "Ctrl + Alt + O"
        );
        assert_eq!(
            format_global_hotkey_label_for("ctrl-cmd-i", true),
            "⌃⌘I"
        );
        // Non-function keys require at least one primary modifier.
        assert_eq!(parse_global_hotkey_spec("a"), Err("modifier_required"));
        assert_eq!(parse_global_hotkey_spec("shift-a"), Err("modifier_required"));
        assert_eq!(parse_global_hotkey_spec("space"), Err("modifier_required"));
        assert_eq!(parse_global_hotkey_spec("escape"), Err("escape"));
        assert_eq!(parse_global_hotkey_spec(""), Err("empty"));
        // Explicit disable semantics: Some("") stays disabled (None effective).
        assert_eq!(effective_global_toggle_window_hotkey(Some("")), None);
        assert_eq!(effective_global_toggle_window_hotkey(Some("   ")), None);
        assert_eq!(
            effective_global_toggle_window_hotkey(None),
            Some(default_global_toggle_window_hotkey().to_owned())
        );
    }

    #[test]
    fn global_toggle_window_hotkey_persists_default_disabled_and_custom() {
        for standalone in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("config.toml");
            fs::write(&path, "# keep me\nmodel = \"openai:gpt-5\"\n").unwrap();

            // Custom chord
            persist_global_toggle_window_hotkey_at(&path, standalone, Some("ctrl-alt-k")).unwrap();
            let text = fs::read_to_string(&path).unwrap();
            assert!(text.contains("# keep me"), "{text}");
            let cfg = parse(&text, standalone).unwrap().normalize();
            assert_eq!(cfg.global_toggle_window_hotkey.as_deref(), Some("ctrl-alt-k"));

            // Explicit disable must survive roundtrip as Some(""), not None
            persist_global_toggle_window_hotkey_at(&path, standalone, Some("")).unwrap();
            let text = fs::read_to_string(&path).unwrap();
            let cfg = parse(&text, standalone).unwrap().normalize();
            assert_eq!(cfg.global_toggle_window_hotkey.as_deref(), Some(""));
            assert_eq!(
                effective_global_toggle_window_hotkey(cfg.global_toggle_window_hotkey.as_deref()),
                None
            );

            // Reset to platform default removes the key
            persist_global_toggle_window_hotkey_at(&path, standalone, None).unwrap();
            let text = fs::read_to_string(&path).unwrap();
            assert!(!text.contains("global_toggle_window_hotkey"), "{text}");
            let cfg = parse(&text, standalone).unwrap().normalize();
            assert_eq!(cfg.global_toggle_window_hotkey, None);
        }
    }
}
