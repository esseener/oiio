//! [INPUT]: 依赖 workspace 的 Theme / PromptInput / providers 与 weixin 设置渲染，
//! 依赖 window_shortcuts 的规格真源与 config 的键位持久化。
//! [OUTPUT]: 设置页居中大弹窗（快捷键、提供商、微信）状态、录制拦截、冲突处理
//! 与渲染，以及设置页六分组折叠头与弹窗入口行。
//! [POS]: workspace 的 Settings 子视图模块；弹窗未打开时按键捕获零借用 Panel。
//! [PROTOCOL]: Update this header on change, then check CLAUDE.md

use super::*;
use crate::config::KeybindingsConfig;
use crate::window_shortcuts::{
    ShortcutCategory, WindowShortcutSpec, effective_keystrokes, find_conflict,
    format_keystroke_label_default, keystroke_to_string, spec_by_id, validate_recorded,
    WINDOW_SHORTCUTS,
};
use std::collections::BTreeSet;

/// 设置弹窗种类。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ModalKind {
    Shortcuts,
    Providers,
    Weixin,
}

/// 录制/操作反馈提示。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Notice {
    Saved,
    Cleared,
    ResetDone,
    Disabled,
    Restored,
    Invalid,
    ReservedHost,
    GlobalSaved,
    GlobalDisabled,
    GlobalRestored,
    GlobalError,
}

const GLOBAL_TOGGLE_WINDOW_ID: &str = "global-toggle-window";

/// 弹窗状态。`config` 是打开弹窗时读入的键位配置缓存，每次落盘后刷新。
pub(super) struct ModalState {
    kind: ModalKind,
    config: KeybindingsConfig,
    global_toggle_hotkey: Option<String>,
    search: Option<Entity<PromptInput>>,
    category: Option<ShortcutCategory>,
    recording: Option<&'static str>,
    pending_conflict: Option<(&'static str, String, &'static str)>,
    notice: Option<Notice>,
    global_error: Option<String>,
    scroll: gpui::ScrollHandle,
}

impl ModalState {
    fn new(kind: ModalKind, config: KeybindingsConfig, global_toggle_hotkey: Option<String>) -> Self {
        Self {
            kind,
            config,
            global_toggle_hotkey,
            search: None,
            category: None,
            recording: None,
            pending_conflict: None,
            notice: None,
            global_error: None,
            scroll: gpui::ScrollHandle::new(),
        }
    }
}

/// 默认折叠的设置分组（外观与语言默认展开）。
pub(super) fn default_collapsed_groups() -> BTreeSet<&'static str> {
    ["models", "shortcuts", "workspace", "tools", "about"]
        .into_iter()
        .collect()
}

fn notice_text(notice: Notice) -> &'static str {
    match notice {
        Notice::Saved => "Shortcut saved and active immediately",
        Notice::Cleared => "Binding cleared (shortcut disabled)",
        Notice::ResetDone => "Reset to default",
        Notice::Disabled => "Shortcut disabled",
        Notice::Restored => "Default shortcut restored",
        Notice::Invalid => "Please press Ctrl/Alt/Win together with a key, or F1-F12",
        Notice::ReservedHost => "That shortcut is reserved by the app, please choose another",
        Notice::GlobalSaved => "Global shortcut saved and active immediately",
        Notice::GlobalDisabled => "Global shortcut disabled",
        Notice::GlobalRestored => "Global shortcut restored to default",
        Notice::GlobalError => "Could not register global shortcut",
    }
}

/// 把 `validate_recorded` 的错误 kind 映射为录制反馈提示。
fn notice_for_validation_error(error: &str) -> Notice {
    if error == "reserved_host" {
        Notice::ReservedHost
    } else {
        Notice::Invalid
    }
}

impl Workspace {
    // —— 分组折叠 ——

    pub(super) fn settings_group_expanded(&self, id: &str) -> bool {
        !self.settings_collapsed_groups.contains(id)
    }

    /// 六分组卡片容器：折叠态为带清晰边框的圆角标题条；展开态以完整外框、
    /// 标题底部分割线与柔和底色包裹整个分组内容，与上下相邻模块拉开视觉界限，
    /// 同时兼容 Light / Dark / Glass 主题并保留全部既有 debug_selector。
    pub(super) fn settings_group_section(
        &self,
        cx: &mut Context<Self>,
        id: &'static str,
        title: impl Into<String>,
        build_body: impl FnOnce(gpui::Div, &mut Context<Self>) -> gpui::Div,
    ) -> gpui::AnyElement {
        let expanded = self.settings_group_expanded(id);
        let theme = Theme::global();
        let border_color = if expanded {
            theme.surface_panel_border()
        } else {
            theme.surface_pill_border(false)
        };
        let mut section = div()
            .id(format!("settings-section-{id}"))
            .debug_selector(move || format!("settings-section-{id}").into())
            .flex_none()
            .w_full()
            .rounded(Theme::radius_card())
            .border_1()
            .border_color(border_color)
            .flex()
            .flex_col()
            .when(expanded, |el| el.my_1().bg(theme.surface_panel_bg()))
            .child(self.settings_group_header(cx, id, title));
        if expanded {
            let body = div()
                .debug_selector(move || format!("settings-section-body-{id}").into())
                .w_full()
                .p_2()
                .flex()
                .flex_col()
                .gap_2();
            section = section.child(build_body(body, cx));
        }
        section.into_any_element()
    }

    /// 六分组折叠头：置于分组卡片顶部，点击切换展开；展开态以底部分割线和
    /// 主题强调色标记与下方展开内容区分。
    pub(super) fn settings_group_header(
        &self,
        cx: &mut Context<Self>,
        id: &'static str,
        title: impl Into<String>,
    ) -> gpui::AnyElement {
        let expanded = self.settings_group_expanded(id);
        let theme = Theme::global();
        div()
            .id(format!("settings-group-{id}"))
            .debug_selector(move || format!("settings-group-{id}").into())
            .flex_none()
            .w_full()
            .px_3()
            .py_2()
            .when(expanded, |el| {
                el.rounded_t(Theme::radius_card())
                    .border_b_1()
                    .border_color(theme.surface_panel_border())
            })
            .when(!expanded, |el| el.rounded(Theme::radius_card()))
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap_2()
            .cursor_pointer()
            .bg(theme.surface_pill_bg(expanded))
            .hover(|el| el.bg(theme.TOOL_BG))
            .on_mouse_down(
                gpui::MouseButton::Left,
                cx.listener(move |this, _, _, cx| {
                    if this.settings_collapsed_groups.contains(id) {
                        this.settings_collapsed_groups.remove(id);
                    } else {
                        this.settings_collapsed_groups.insert(id);
                    }
                    cx.notify();
                }),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .min_w_0()
                    .child(
                        div()
                            .flex_none()
                            .w(px(3.0))
                            .h(px(12.0))
                            .rounded_full()
                            .bg(if expanded {
                                theme.ACCENT
                            } else {
                                theme.PANEL_BORDER
                            }),
                    )
                    .child(
                        div()
                            .text_size(crate::ui_scale::px(12.0))
                            .font_weight(if expanded {
                                gpui::FontWeight::SEMIBOLD
                            } else {
                                gpui::FontWeight::MEDIUM
                            })
                            .child(title.into()),
                    ),
            )
            .child(
                div()
                    .text_color(if expanded {
                        theme.ACCENT
                    } else {
                        theme.TEXT_DIM
                    })
                    .child(if expanded { "−" } else { "+" }),
            )
            .into_any_element()
    }

    /// 打开某个居中大弹窗的重型模块入口行。
    pub(super) fn settings_modal_entry(
        &self,
        cx: &mut Context<Self>,
        id: &'static str,
        title: impl Into<String>,
        description: impl Into<String>,
        kind: ModalKind,
    ) -> gpui::AnyElement {
        div()
            .id(id)
            .debug_selector(move || id.into())
            .flex_none()
            .w_full()
            .px_3()
            .py_2()
            .rounded_full()
            .border_1()
            .border_color(Theme::global().surface_pill_border(false))
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap_2()
            .cursor_pointer()
            .bg(Theme::global().surface_pill_bg(false))
            .hover(|el| el.bg(Theme::global().surface_pill_bg(true)))
            .on_mouse_down(
                gpui::MouseButton::Left,
                cx.listener(move |this, _, window, cx| {
                    cx.stop_propagation();
                    this.open_settings_modal(kind, window, cx);
                }),
            )
            .child(
                div()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(1.0))
                    .child(div().child(title.into()))
                    .child(
                        div()
                            .text_size(crate::ui_scale::px(10.0))
                            .text_color(Theme::global().TEXT_DIM)
                            .child(description.into()),
                    ),
            )
            .child(div().text_color(Theme::global().TEXT_DIM).child("›"))
            .into_any_element()
    }

    // —— 弹窗打开/关闭与守卫 ——

    fn clear_global_hotkey_recording_if_active(&mut self, cx: &mut Context<Self>) {
        let was_global = self
            .settings_modal
            .as_mut()
            .is_some_and(|m| {
                if m.recording == Some(GLOBAL_TOGGLE_WINDOW_ID) {
                    m.recording = None;
                    true
                } else {
                    false
                }
            });
        if was_global {
            crate::set_global_toggle_window_hotkey_suspended(cx, false);
        }
    }

    /// 打开设置弹窗：安装弹窗守卫（压制窗口键位），聚焦搜索框（快捷键）。
    pub(super) fn open_settings_modal(
        &mut self,
        kind: ModalKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.clear_global_hotkey_recording_if_active(cx);
        let config = crate::config::load_keybindings();
        let global_toggle_hotkey = crate::config::load_global_toggle_window_hotkey();
        if kind == ModalKind::Providers {
            self.providers.expanded = true;
        }
        let mut modal = ModalState::new(kind, config, global_toggle_hotkey);
        if kind == ModalKind::Shortcuts {
            modal.search = Some(self.create_shortcut_search(cx));
        }
        self.settings_modal = Some(modal);
        if kind == ModalKind::Shortcuts {
            self.focus_shortcut_search(window, cx);
        } else {
            window.focus(&self.focus_handle, cx);
        }
        cx.notify();
    }

    fn close_settings_modal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.clear_global_hotkey_recording_if_active(cx);
        self.settings_modal = None;
        self.focus_active(window, cx);
        cx.notify();
    }

    /// Refresh cached config and hot-rebind. Only called from
    /// `persist_and_rebind` after a real keybinding change.
    fn modal_rebind(&mut self, cx: &mut Context<Self>) {
        crate::rebind_workspace_keys(cx);
        if let Some(modal) = self.settings_modal.as_mut() {
            modal.config = crate::config::load_keybindings();
        }
    }

    fn persist_and_rebind(&mut self, persist: impl FnOnce() -> std::io::Result<()>, cx: &mut Context<Self>) {
        if let Err(error) = persist() {
            eprintln!("failed to persist keybinding: {error}");
        }
        self.modal_rebind(cx);
    }

    fn create_shortcut_search(&self, cx: &mut Context<Self>) -> Entity<PromptInput> {
        let weak = cx.weak_entity();
        cx.new(|cx| {
            let mut input = PromptInput::new(cx, crate::tr("Search shortcuts…"), |_, _, _, _| {})
                .without_command_completion()
                .without_chrome()
                .with_on_change(move |_, app| {
                    let _ = weak.update(app, |_, cx| cx.notify());
                });
            input.set_submission_enabled(false, cx);
            input
        })
    }

    fn focus_shortcut_search(&self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(modal) = &self.settings_modal {
            if let Some(search) = &modal.search {
                let handle = search.read(cx).focus_handle.clone();
                window.focus(&handle, cx);
            }
        }
    }

    /// App-wide keystroke interceptor for the settings modal. Zero keymap
    /// pollution: the read-only fast path returns before any update when no
    /// modal is open in this window's root workspace.
    pub(super) fn install_settings_modal_interceptor(
        cx: &mut Context<Self>,
    ) -> gpui::Subscription {
        let weak = cx.weak_entity();
        cx.intercept_keystrokes(move |event, window, cx| {
            if window
                .root::<Workspace>()
                .flatten()
                .map(|root| root.entity_id())
                != Some(weak.entity_id())
            {
                return;
            }
            let has_modal = weak
                .read_with(cx, |ws, _| ws.settings_modal.is_some())
                .unwrap_or(false);
            if !has_modal {
                return;
            }
            if let Some(entity) = weak.upgrade() {
                entity.update(cx, |this, cx| {
                    this.settings_modal_key_down(event, window, cx);
                });
            }
        })
    }

    fn settings_modal_key_down(
        &mut self,
        event: &gpui::KeystrokeEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(mut modal) = self.settings_modal.take() else {
            return;
        };
        let key = event.keystroke.key.as_str();
        let mods = &event.keystroke.modifiers;
        let bare = !mods.control && !mods.alt && !mods.platform && !mods.function && !mods.shift;

        if modal.recording.is_some() {
            // Recording: swallow every key before any host/component dispatch.
            cx.stop_propagation();
            let spec_id = modal.recording.unwrap();
            let is_global = spec_id == GLOBAL_TOGGLE_WINDOW_ID;
            if key == "escape" && bare {
                modal.recording = None;
                modal.notice = None;
                modal.global_error = None;
                self.settings_modal = Some(modal);
                if is_global {
                    crate::set_global_toggle_window_hotkey_suspended(cx, false);
                }
                self.focus_shortcut_search(window, cx);
                cx.notify();
                return;
            }
            if key == "backspace" && bare {
                modal.recording = None;
                self.settings_modal = Some(modal);
                if is_global {
                    crate::set_global_toggle_window_hotkey_suspended(cx, false);
                    self.apply_global_toggle_hotkey(Some(""), Notice::GlobalDisabled, cx);
                } else {
                    if let Some(m) = self.settings_modal.as_mut() {
                        m.notice = Some(Notice::Cleared);
                    }
                    self.persist_and_rebind(
                        || crate::config::persist_keybinding_override(spec_id, None),
                        cx,
                    );
                }
                self.focus_shortcut_search(window, cx);
                cx.notify();
                return;
            }
            match validate_recorded(&event.keystroke) {
                Ok(()) => {
                    let chord = keystroke_to_string(&event.keystroke);
                    if is_global {
                        if let Err(err) = crate::config::parse_global_hotkey_spec(&chord) {
                            modal.notice = Some(notice_for_validation_error(err));
                            modal.global_error = None;
                            self.settings_modal = Some(modal);
                            cx.notify();
                            return;
                        }
                        self.settings_modal = Some(modal);
                        self.clear_global_hotkey_recording_if_active(cx);
                        self.apply_global_toggle_hotkey(Some(&chord), Notice::GlobalSaved, cx);
                        self.focus_shortcut_search(window, cx);
                        cx.notify();
                        return;
                    }
                    let effective = crate::window_shortcuts::effective_map(&modal.config);
                    modal.recording = None;
                    match find_conflict(&effective, spec_id, &chord) {
                        Some(other) => {
                            modal.pending_conflict = Some((spec_id, chord, other.id));
                            modal.notice = None;
                            self.settings_modal = Some(modal);
                            cx.notify();
                        }
                        None => {
                            modal.notice = Some(Notice::Saved);
                            let chord = chord.clone();
                            self.settings_modal = Some(modal);
                            self.persist_and_rebind(
                                move || crate::config::persist_keybinding_override(spec_id, Some(&chord)),
                                cx,
                            );
                            self.focus_shortcut_search(window, cx);
                            cx.notify();
                        }
                    }
                }
                Err(error) => {
                    modal.notice = Some(notice_for_validation_error(error));
                    modal.global_error = None;
                    self.settings_modal = Some(modal);
                    cx.notify();
                }
            }
            return;
        }

        // Non-recording: bare Escape closes without touching the keymap.
        if key == "escape" && bare {
            self.close_settings_modal(window, cx);
            cx.stop_propagation();
            return;
        }
        // Swallow only when the winning binding is a window shortcut (and
        // never clipboard-edit keys under LoginInput).
        let (bindings, pending) = cx.key_bindings().borrow().bindings_for_input(
            std::slice::from_ref(&event.keystroke),
            &event.context_stack,
        );
        if !pending {
            if let Some(binding) = bindings.first() {
                let name = binding.action().name();
                let in_login = event
                    .context_stack
                    .iter()
                    .any(|ctx| ctx.contains("LoginInput"));
                let short = name.rsplit("::").next().unwrap_or(name);
                let login_clipboard = in_login
                    && matches!(short, "Copy" | "Paste" | "Cut" | "SelectAll");
                if crate::window_shortcuts::is_window_shortcut_action(name) && !login_clipboard {
                    self.settings_modal = Some(modal);
                    cx.stop_propagation();
                    return;
                }
            }
        }
        self.settings_modal = Some(modal);
    }

    // —— 冲突处理 ——

    fn resolve_conflict_replace(
        &mut self,
        spec_id: &'static str,
        chord: String,
        other_id: &'static str,
        cx: &mut Context<Self>,
    ) {
        if let Some(modal) = self.settings_modal.as_mut() {
            modal.pending_conflict = None;
            modal.notice = Some(Notice::Saved);
        }
        self.persist_and_rebind(
            move || {
                crate::config::persist_keybinding_override(other_id, None)?;
                crate::config::persist_keybinding_override(spec_id, Some(&chord))
            },
            cx,
        );
        cx.notify();
    }

    fn resolve_conflict_cancel(&mut self, cx: &mut Context<Self>) {
        if let Some(modal) = self.settings_modal.as_mut() {
            modal.pending_conflict = None;
        }
        cx.notify();
    }

    // —— 快捷键行动作 ——

    fn apply_global_toggle_hotkey(
        &mut self,
        spec: Option<&str>,
        ok_notice: Notice,
        cx: &mut Context<Self>,
    ) {
        let normalized = match spec {
            None => None,
            Some(raw) if raw.trim().is_empty() => Some(String::new()),
            Some(raw) => match crate::config::normalize_global_hotkey_spec(raw) {
                Ok(chord) => Some(chord),
                Err(_) => {
                    if let Some(modal) = self.settings_modal.as_mut() {
                        modal.notice = Some(Notice::Invalid);
                        modal.global_error = None;
                    }
                    cx.notify();
                    return;
                }
            },
        };
        let target_arg = normalized.as_deref();
        match crate::update_global_toggle_window_hotkey(cx, target_arg) {
            Ok(()) => {
                if let Err(error) = crate::config::persist_global_toggle_window_hotkey(target_arg) {
                    eprintln!("failed to persist global toggle-window hotkey: {error}");
                }
                if let Some(modal) = self.settings_modal.as_mut() {
                    modal.global_toggle_hotkey = normalized;
                    modal.notice = Some(ok_notice);
                    modal.global_error = None;
                }
            }
            Err(error) => {
                // Keep persisted config aligned with the active registered hotkey.
                if let Some(modal) = self.settings_modal.as_mut() {
                    modal.notice = Some(Notice::GlobalError);
                    modal.global_error = Some(error);
                }
            }
        }
        cx.notify();
    }

    fn begin_recording(&mut self, spec_id: &'static str, window: &mut Window, cx: &mut Context<Self>) {
        let was_global = self
            .settings_modal
            .as_ref()
            .is_some_and(|m| m.recording == Some(GLOBAL_TOGGLE_WINDOW_ID));
        let Some(modal) = self.settings_modal.as_mut() else {
            return;
        };
        modal.recording = Some(spec_id);
        modal.pending_conflict = None;
        modal.notice = None;
        modal.global_error = None;
        let is_global = spec_id == GLOBAL_TOGGLE_WINDOW_ID;
        if is_global && !was_global {
            crate::set_global_toggle_window_hotkey_suspended(cx, true);
        } else if !is_global && was_global {
            crate::set_global_toggle_window_hotkey_suspended(cx, false);
        }
        // Move focus off the search box so Windows WM_CHAR cannot type into it.
        window.focus(&self.focus_handle, cx);
        cx.notify();
    }

    fn reset_global_toggle_hotkey(&mut self, cx: &mut Context<Self>) {
        self.clear_global_hotkey_recording_if_active(cx);
        self.apply_global_toggle_hotkey(None, Notice::GlobalRestored, cx);
    }

    fn toggle_global_toggle_hotkey_disabled(&mut self, cx: &mut Context<Self>) {
        self.clear_global_hotkey_recording_if_active(cx);
        let disabled = self
            .settings_modal
            .as_ref()
            .is_some_and(|modal| {
                crate::config::effective_global_toggle_window_hotkey(
                    modal.global_toggle_hotkey.as_deref(),
                )
                .is_none()
            });
        if disabled {
            self.apply_global_toggle_hotkey(None, Notice::GlobalRestored, cx);
        } else {
            self.apply_global_toggle_hotkey(Some(""), Notice::GlobalDisabled, cx);
        }
    }

    fn reset_shortcut(&mut self, spec_id: &'static str, cx: &mut Context<Self>) {
        self.persist_and_rebind(
            || crate::config::persist_keybinding_override(spec_id, None),
            cx,
        );
        if let Some(modal) = self.settings_modal.as_mut() {
            modal.notice = Some(Notice::Restored);
        }
        cx.notify();
    }

    fn reset_all_shortcuts(&mut self, cx: &mut Context<Self>) {
        self.clear_global_hotkey_recording_if_active(cx);
        self.persist_and_rebind(crate::config::persist_reset_all_keybindings, cx);
        self.apply_global_toggle_hotkey(None, Notice::ResetDone, cx);
    }

    fn toggle_shortcut_disabled(&mut self, spec_id: &'static str, cx: &mut Context<Self>) {
        let disabled = self
            .settings_modal
            .as_ref()
            .map(|modal| effective_keystrokes(spec_by_id(spec_id).unwrap(), &modal.config).is_empty())
            .unwrap_or(false);
        if disabled {
            self.reset_shortcut(spec_id, cx);
            return;
        }
        self.persist_and_rebind(
            || crate::config::persist_keybinding_override(spec_id, Some("none")),
            cx,
        );
        if let Some(modal) = self.settings_modal.as_mut() {
            modal.notice = Some(Notice::Disabled);
        }
        cx.notify();
    }

    // —— 渲染 ——

    pub(super) fn render_settings_modal(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let Some(modal) = &self.settings_modal else {
            return div().into_any_element();
        };
        let title = match modal.kind {
            ModalKind::Shortcuts => crate::tr("Keyboard shortcuts"),
            ModalKind::Providers => crate::tr("Models & Providers"),
            ModalKind::Weixin => crate::tr("Weixin connection"),
        };
        let mut card = div()
            .id("settings-modal-card")
            .debug_selector(|| "settings-modal-card".into())
            .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| {
                cx.stop_propagation();
            })
            .w(px(760.0))
            .max_w_full()
            .h(px(600.0))
            .max_h_full()
            .flex()
            .flex_col()
            .gap_3()
            .p_4()
            .rounded(Theme::radius_card())
            .bg(Theme::global().surface_float_bg())
            .border_1()
            .border_color(Theme::global().surface_float_border())
            .child(
                div()
                    .flex_none()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(div().text_size(crate::ui_scale::px(15.0)).child(title))
                    .child(self.modal_close_pill(cx)),
            );
        match modal.kind {
            ModalKind::Shortcuts => card = card.child(self.render_shortcuts_modal_body(window, cx)),
            ModalKind::Providers => {
                card = card.child(
                    div()
                        .id("settings-providers-modal-scroll")
                        .flex_1()
                        .min_h_0()
                        .overflow_y_scroll()
                        .track_scroll(&modal.scroll)
                        .child(self.render_providers_section(cx)),
                );
            }
            ModalKind::Weixin => {
                card = card.child(
                    div()
                        .id("settings-weixin-modal-scroll")
                        .flex_1()
                        .min_h_0()
                        .overflow_y_scroll()
                        .track_scroll(&modal.scroll)
                        .child(self.render_weixin_settings(cx)),
                );
            }
        }

        div()
            .id("settings-modal-backdrop")
            .debug_selector(|| "settings-modal-backdrop".into())
            .key_context(if modal.recording.is_some() {
                "SettingsModal ShortcutRecorderModal"
            } else {
                "SettingsModal"
            })
            .absolute()
            .inset_0()
            .flex()
            .items_center()
            .justify_center()
            .p_6()
            .bg(gpui::rgba(0x000000b8))
            .on_mouse_down(
                gpui::MouseButton::Left,
                cx.listener(|this, _, window, cx| {
                    this.close_settings_modal(window, cx);
                }),
            )
            .child(card)
            .into_any_element()
    }

    fn modal_close_pill(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        small_pill(
            "settings-modal-close",
            crate::tr("Close"),
            false,
            cx.listener(|this, _, window, cx| {
                cx.stop_propagation();
                this.close_settings_modal(window, cx);
            }),
        )
    }

    fn render_shortcuts_modal_body(
        &self,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let Some(modal) = &self.settings_modal else {
            return div().into_any_element();
        };
        let query = modal
            .search
            .as_ref()
            .map(|input| input.read(cx).content.trim().to_lowercase())
            .unwrap_or_default();
        let customized = modal.config.customized_count()
            + usize::from(modal.global_toggle_hotkey.is_some());
        let mut body = div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .gap_2()
            .child(
                div()
                    .flex_none()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .px_3()
                            .py_1()
                            .rounded_full()
                            .bg(Theme::global().TOOL_BG)
                            .child(modal.search.clone().unwrap()),
                    )
                    .child(
                        div()
                            .text_size(crate::ui_scale::px(10.0))
                            .text_color(Theme::global().TEXT_DIM)
                            .child(format!(
                                "{} · {}",
                                crate::tr("Customized"),
                                customized
                            )),
                    )
                    .child(small_pill(
                        "shortcuts-reset-all",
                        crate::tr("Reset all").to_owned(),
                        false,
                        cx.listener(|this, _, _, cx| {
                            cx.stop_propagation();
                            this.reset_all_shortcuts(cx);
                        }),
                    )),
            )
            .child(self.shortcut_category_chips(cx, modal.category));

        if let Some((spec_id, ref chord, other_id)) = modal.pending_conflict {
            body = body.child(self.conflict_prompt(cx, spec_id, chord, other_id));
        }
        if let Some(notice) = modal.notice {
            let notice_label = if notice == Notice::GlobalError {
                modal
                    .global_error
                    .clone()
                    .unwrap_or_else(|| crate::tr(notice_text(notice)).to_owned())
            } else {
                crate::tr(notice_text(notice)).to_owned()
            };
            body = body.child(
                div()
                    .flex_none()
                    .text_size(crate::ui_scale::px(11.0))
                    .text_color(match notice {
                        Notice::Invalid => Theme::global().TEXT_DIM,
                        Notice::GlobalError | Notice::ReservedHost => Theme::global().ERROR,
                        _ => Theme::global().ACCENT,
                    })
                    .child(notice_label),
            );
        }

        let mut list_content = div().w_full().flex().flex_col().gap_2();
        let mut last_category: Option<ShortcutCategory> = None;
        let mut any_visible = false;
        let show_global_cat =
            modal.category.is_none() || modal.category == Some(ShortcutCategory::Window);
        let global_matches_query = if query.is_empty() {
            true
        } else {
            let haystack = format!(
                "{} {} {} {} {} global show hide toggle 窗口 显示 隐藏 全局",
                crate::tr("Show / hide window"),
                "Show / hide window",
                crate::tr("Bring OiiO to front or hide it from any app"),
                "Bring OiiO to front or hide it from any app",
                GLOBAL_TOGGLE_WINDOW_ID,
            )
            .to_lowercase();
            haystack.contains(&query)
        };
        if show_global_cat && global_matches_query {
            any_visible = true;
            list_content = list_content
                .child(
                    div()
                        .flex_none()
                        .mt_1()
                        .text_size(crate::ui_scale::px(11.0))
                        .text_color(Theme::global().TEXT_DIM)
                        .child(crate::tr("Global shortcut")),
                )
                .child(self.global_toggle_shortcut_row(cx));
        }
        for spec in WINDOW_SHORTCUTS {
            if modal.category.is_some_and(|category| category != spec.category) {
                continue;
            }
            if !query.is_empty() {
                let haystack = format!(
                    "{} {} {} {} {}",
                    crate::tr(spec.name),
                    spec.name,
                    crate::tr(spec.description),
                    spec.description,
                    spec.id
                )
                .to_lowercase();
                if !haystack.contains(&query) {
                    continue;
                }
            }
            any_visible = true;
            if last_category != Some(spec.category) {
                last_category = Some(spec.category);
                list_content = list_content.child(
                    div()
                        .flex_none()
                        .mt_1()
                        .text_size(crate::ui_scale::px(11.0))
                        .text_color(Theme::global().TEXT_DIM)
                        .child(crate::tr(spec.category.label_key())),
                );
            }
            list_content = list_content.child(self.shortcut_row(cx, spec));
        }
        if !any_visible {
            list_content = list_content.child(
                div()
                    .flex_none()
                    .text_color(Theme::global().TEXT_DIM)
                    .child(crate::tr("No shortcuts match your search")),
            );
        }
        let list = div()
            .id("shortcuts-list")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .track_scroll(&modal.scroll)
            .pr_1()
            .child(list_content);
        body.child(list)
            .child(
                div()
                    .flex_none()
                    .text_size(crate::ui_scale::px(10.0))
                    .text_color(Theme::global().TEXT_DIM)
                    .child(crate::tr(
                        "Click a binding to record · Backspace clears · Esc exits recording",
                    )),
            )
            .into_any_element()
    }

    fn shortcut_category_chips(
        &self,
        cx: &mut Context<Self>,
        active: Option<ShortcutCategory>,
    ) -> gpui::AnyElement {
        let mut row = div()
            .flex_none()
            .flex()
            .flex_row()
            .flex_wrap()
            .gap_1p5()
            .child(small_pill(
                "shortcuts-cat-all",
                crate::tr("All shortcuts").to_owned(),
                active.is_none(),
                cx.listener(|this, _, _, cx| {
                    cx.stop_propagation();
                    if let Some(modal) = this.settings_modal.as_mut() {
                        modal.category = None;
                    }
                    cx.notify();
                }),
            ));
        for category in ShortcutCategory::ALL {
            let cat = category;
            row = row.child(small_pill(
                format!("shortcuts-cat-{cat:?}"),
                crate::tr(cat.label_key()).to_owned(),
                active == Some(cat),
                cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    if let Some(modal) = this.settings_modal.as_mut() {
                        modal.category = Some(cat);
                    }
                    cx.notify();
                }),
            ));
        }
        row.into_any_element()
    }

    fn conflict_prompt(
        &self,
        cx: &mut Context<Self>,
        spec_id: &'static str,
        chord: &str,
        other_id: &'static str,
    ) -> gpui::AnyElement {
        let spec_name = spec_by_id(spec_id).map(|spec| crate::tr(spec.name)).unwrap_or_default();
        let other_name = spec_by_id(other_id).map(|spec| crate::tr(spec.name)).unwrap_or_default();
        let chord = chord.to_owned();
        div()
            .id("shortcut-conflict-prompt")
            .debug_selector(|| "shortcut-conflict-prompt".into())
            .flex_none()
            .px_3()
            .py_2()
            .rounded_full()
            .flex()
            .flex_row()
            .items_center()
            .gap_2()
            .bg(Theme::global().TOOL_BG)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_size(crate::ui_scale::px(11.0))
                    .child(format!(
                        "{} {} {} · {}",
                        format_keystroke_label_default(&chord),
                        crate::tr("is already used by"),
                        other_name,
                        spec_name
                    )),
            )
            .child(small_pill(
                "shortcut-conflict-replace",
                crate::tr("Replace & clear").to_owned(),
                true,
                cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    this.resolve_conflict_replace(spec_id, chord.clone(), other_id, cx);
                }),
            ))
            .child(small_pill(
                "shortcut-conflict-cancel",
                crate::tr("Cancel").to_owned(),
                false,
                cx.listener(|this, _, _, cx| {
                    cx.stop_propagation();
                    this.resolve_conflict_cancel(cx);
                }),
            ))
            .into_any_element()
    }

    fn global_toggle_shortcut_row(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let Some(modal) = &self.settings_modal else {
            return div().into_any_element();
        };
        let recording = modal.recording == Some(GLOBAL_TOGGLE_WINDOW_ID);
        let customized = modal.global_toggle_hotkey.is_some();
        let effective = crate::config::effective_global_toggle_window_hotkey(
            modal.global_toggle_hotkey.as_deref(),
        );
        let binding_label = if recording {
            crate::tr("Press a key…").to_owned()
        } else if let Some(chord) = effective.as_deref() {
            crate::config::format_global_hotkey_label_for(chord, cfg!(target_os = "macos"))
        } else {
            crate::tr("Disabled").to_owned()
        };
        let mut actions = div()
            .flex_none()
            .flex()
            .flex_row()
            .items_center()
            .gap_1p5();
        if customized {
            actions = actions.child(small_pill(
                "shortcut-reset-global-toggle-window",
                crate::tr("Reset").to_owned(),
                false,
                cx.listener(|this, _, _, cx| {
                    cx.stop_propagation();
                    this.reset_global_toggle_hotkey(cx);
                }),
            ));
        }
        actions = actions.child(small_pill(
            "shortcut-toggle-global-toggle-window",
            if effective.is_none() {
                crate::tr("Restore").to_owned()
            } else {
                crate::tr("Disable").to_owned()
            },
            false,
            cx.listener(|this, _, _, cx| {
                cx.stop_propagation();
                this.toggle_global_toggle_hotkey_disabled(cx);
            }),
        ));

        div()
            .id("shortcut-row-global-toggle-window")
            .debug_selector(|| "shortcut-row-global-toggle-window".into())
            .flex_none()
            .w_full()
            .px_3()
            .py_2()
            .rounded_full()
            .flex()
            .flex_row()
            .items_center()
            .gap_2()
            .bg(if recording {
                Theme::global().ACCENT_DIM
            } else {
                Theme::global().TOOL_BG
            })
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(1.0))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_1p5()
                            .child(div().child(crate::tr("Show / hide window")))
                            .child(
                                div()
                                    .flex_none()
                                    .px_2()
                                    .py(px(1.0))
                                    .rounded_full()
                                    .bg(Theme::global().ACCENT_DIM)
                                    .text_size(crate::ui_scale::px(9.0))
                                    .text_color(Theme::global().ACCENT)
                                    .child(crate::tr("Global")),
                            ),
                    )
                    .child(
                        div()
                            .text_size(crate::ui_scale::px(10.0))
                            .text_color(Theme::global().TEXT_DIM)
                            .child(crate::tr("Bring OiiO to front or hide it from any app")),
                    ),
            )
            .child(
                div()
                    .id("shortcut-bind-global-toggle-window")
                    .debug_selector(|| "shortcut-bind-global-toggle-window".into())
                    .flex_none()
                    .px_3()
                    .py_1()
                    .rounded_full()
                    .cursor_pointer()
                    .bg(Theme::global().PANEL_BG)
                    .hover(|el| el.bg(Theme::global().HEADER_BG))
                    .text_color(if recording || customized {
                        Theme::global().ACCENT
                    } else {
                        Theme::global().TEXT
                    })
                    .font_family(Theme::global().FONT_MONO)
                    .on_mouse_down(
                        gpui::MouseButton::Left,
                        cx.listener(|this, _, window, cx| {
                            cx.stop_propagation();
                            this.begin_recording(GLOBAL_TOGGLE_WINDOW_ID, window, cx);
                        }),
                    )
                    .child(binding_label),
            )
            .child(actions)
            .into_any_element()
    }

    fn shortcut_row(&self, cx: &mut Context<Self>, spec: &'static WindowShortcutSpec) -> gpui::AnyElement {
        let Some(modal) = &self.settings_modal else {
            return div().into_any_element();
        };
        let recording = modal.recording == Some(spec.id);
        let effective = effective_keystrokes(spec, &modal.config);
        let customized = modal.config.is_customized(spec.id);
        let binding_label = if recording {
            crate::tr("Press a key…").to_owned()
        } else if effective.is_empty() {
            crate::tr("Unbound").to_owned()
        } else {
            effective
                .iter()
                .map(|key| format_keystroke_label_default(key))
                .collect::<Vec<_>>()
                .join(" / ")
        };
        let mut actions = div()
            .flex_none()
            .flex()
            .flex_row()
            .items_center()
            .gap_1p5();
        if customized {
            actions = actions.child(small_pill(
                format!("shortcut-reset-{}", spec.id),
                crate::tr("Reset").to_owned(),
                false,
                cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    this.reset_shortcut(spec.id, cx);
                }),
            ));
        }
        actions = actions.child(small_pill(
            format!("shortcut-toggle-{}", spec.id),
            if effective.is_empty() {
                crate::tr("Restore").to_owned()
            } else {
                crate::tr("Disable").to_owned()
            },
            false,
            cx.listener(move |this, _, _, cx| {
                cx.stop_propagation();
                this.toggle_shortcut_disabled(spec.id, cx);
            }),
        ));

        div()
            .id(format!("shortcut-row-{}", spec.id))
            .debug_selector(move || format!("shortcut-row-{}", spec.id).into())
            .flex_none()
            .w_full()
            .px_3()
            .py_2()
            .rounded_full()
            .flex()
            .flex_row()
            .items_center()
            .gap_2()
            .bg(if recording {
                Theme::global().ACCENT_DIM
            } else {
                Theme::global().TOOL_BG
            })
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(1.0))
                    .child(div().child(crate::tr(spec.name)))
                    .child(
                        div()
                            .text_size(crate::ui_scale::px(10.0))
                            .text_color(Theme::global().TEXT_DIM)
                            .child(crate::tr(spec.description)),
                    ),
            )
            .child(
                div()
                    .id(format!("shortcut-bind-{}", spec.id))
                    .debug_selector(move || format!("shortcut-bind-{}", spec.id).into())
                    .flex_none()
                    .px_3()
                    .py_1()
                    .rounded_full()
                    .cursor_pointer()
                    .bg(Theme::global().PANEL_BG)
                    .hover(|el| el.bg(Theme::global().HEADER_BG))
                    .text_color(if recording || customized {
                        Theme::global().ACCENT
                    } else {
                        Theme::global().TEXT
                    })
                    .font_family(Theme::global().FONT_MONO)
                    .on_mouse_down(
                        gpui::MouseButton::Left,
                        cx.listener(move |this, _, window, cx| {
                            cx.stop_propagation();
                            this.begin_recording(spec.id, window, cx);
                        }),
                    )
                    .child(binding_label),
            )
            .child(actions)
            .into_any_element()
    }
}

/// 小胶囊按钮（设置弹窗与分组通用）。
fn small_pill(
    id: impl Into<gpui::ElementId>,
    label: impl Into<String>,
    accent: bool,
    on_click: impl Fn(&gpui::MouseDownEvent, &mut Window, &mut gpui::App) + 'static,
) -> gpui::AnyElement {
    let theme = Theme::global();
    div()
        .id(id)
        .flex_none()
        .px_3()
        .py_1()
        .rounded_full()
        .cursor_pointer()
        .bg(if accent { theme.ACCENT } else { theme.TOOL_BG })
        .text_color(if accent { theme.BG } else { theme.TEXT })
        .hover(|el| {
            el.bg(if accent {
                theme.ACCENT.opacity(0.85)
            } else {
                theme.HEADER_BG
            })
        })
        .on_mouse_down(gpui::MouseButton::Left, on_click)
        .child(label.into())
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notice_texts_are_nonempty_and_distinct() {
        let all = [
            Notice::Saved,
            Notice::Cleared,
            Notice::ResetDone,
            Notice::Disabled,
            Notice::Restored,
            Notice::Invalid,
            Notice::ReservedHost,
        ];
        let mut texts: Vec<&'static str> = all.iter().map(|notice| notice_text(*notice)).collect();
        for text in &texts {
            assert!(!text.is_empty());
        }
        texts.sort_unstable();
        texts.dedup();
        assert_eq!(texts.len(), all.len(), "notice texts must be distinct");
        assert!(notice_text(Notice::ReservedHost).contains("reserved"));
    }

    #[test]
    fn validation_error_maps_reserved_host_to_dedicated_notice() {
        assert_eq!(notice_for_validation_error("reserved_host"), Notice::ReservedHost);
        for other in ["invalid", "escape", "modifier_required", "unparseable", ""] {
            assert_eq!(notice_for_validation_error(other), Notice::Invalid, "{other}");
        }
    }

    #[test]
    fn modal_state_defaults_have_no_recording_or_conflict() {
        let modal = ModalState::new(ModalKind::Shortcuts, KeybindingsConfig::default(), None);
        assert_eq!(modal.kind, ModalKind::Shortcuts);
        assert!(modal.recording.is_none());
        assert!(modal.pending_conflict.is_none());
        assert!(modal.notice.is_none());
        assert!(modal.search.is_none());
        assert!(modal.category.is_none());
    }

    #[test]
    fn default_collapsed_groups_cover_expected_settings_sections() {
        let collapsed = default_collapsed_groups();
        for id in ["models", "shortcuts", "workspace", "tools", "about"] {
            assert!(collapsed.contains(id), "{id} must default collapsed");
        }
        assert!(!collapsed.contains("appearance"));
    }
    #[gpui::test]
    fn recording_reserved_host_keys_never_reach_host_and_shift_f6_saves(
        cx: &mut gpui::TestAppContext,
    ) {
        gpui::actions!(settings_modal_test_host, [ReloadHost, RollbackHost]);
        use std::cell::Cell;
        use std::rc::Rc;
        let reloads = Rc::new(Cell::new(0usize));
        let rollbacks = Rc::new(Cell::new(0usize));
        cx.update(|cx| {
            crate::bind_workspace_keys(cx);
            crate::input::bind_keys(cx);
            cx.bind_keys([
                gpui::KeyBinding::new("ctrl-r", ReloadHost, None),
                gpui::KeyBinding::new("ctrl-shift-r", ReloadHost, None),
                gpui::KeyBinding::new("f6", RollbackHost, None),
            ]);
            let r = reloads.clone();
            cx.on_action(move |_: &ReloadHost, _| r.set(r.get() + 1));
            let r = rollbacks.clone();
            cx.on_action(move |_: &RollbackHost, _| r.set(r.get() + 1));
        });
        let (workspace, vcx) =
            cx.add_window_view(|_, cx| Workspace::for_test(learning::Coach::new(), cx));
        vcx.update(|window, cx| {
            workspace.update(cx, |ws, cx| {
                ws.open_settings_modal(ModalKind::Shortcuts, window, cx);
                ws.begin_recording("toggle-sidebar", window, cx);
            });
        });
        let modal_state = |vcx: &gpui::VisualTestContext| {
            workspace.read_with(vcx, |ws, _| {
                ws.settings_modal.as_ref().map(|m| (m.recording, m.notice))
            })
        };
        assert_eq!(modal_state(vcx), Some((Some("toggle-sidebar"), None)));
        for chord in ["ctrl-r", "ctrl-shift-r"] {
            vcx.simulate_keystrokes(chord);
            vcx.run_until_parked();
            assert_eq!(modal_state(vcx), Some((Some("toggle-sidebar"), Some(Notice::ReservedHost))), "{chord}");
            assert_eq!(reloads.get(), 0, "{chord} must not reach host reload");
        }
        vcx.simulate_keystrokes("f6");
        vcx.run_until_parked();
        assert_eq!(modal_state(vcx), Some((Some("toggle-sidebar"), Some(Notice::ReservedHost))));
        assert_eq!(rollbacks.get(), 0, "f6 must not reach host rollback");
        // shift-f6 通过校验并成功录制。
        vcx.simulate_keystrokes("shift-f6");
        vcx.run_until_parked();
        assert_eq!(modal_state(vcx), Some((None, Some(Notice::Saved))));
        assert_eq!(reloads.get(), 0);
        assert_eq!(rollbacks.get(), 0);
    }

    #[gpui::test]
    fn five_open_close_and_recording_cancel_cycles_leak_no_keybindings(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(|cx| {
            crate::bind_workspace_keys(cx);
            crate::input::bind_keys(cx);
        });
        let (workspace, vcx) =
            cx.add_window_view(|_, cx| Workspace::for_test(learning::Coach::new(), cx));
        let key_len = |vcx: &mut gpui::VisualTestContext| {
            vcx.update(|_, cx| cx.key_bindings().borrow().bindings().len())
        };
        let baseline = key_len(vcx);
        for _ in 0..5 {
            vcx.update(|window, cx| {
                workspace.update(cx, |ws, cx| {
                    ws.open_settings_modal(ModalKind::Shortcuts, window, cx);
                    ws.begin_recording("toggle-sidebar", window, cx);
                });
            });
            vcx.simulate_keystrokes("escape");
            vcx.run_until_parked();
            let state = workspace.read_with(vcx, |ws, _| {
                ws.settings_modal.as_ref().map(|m| (m.recording, m.notice))
            });
            assert_eq!(state, Some((None, None)), "escape cancels recording, modal stays open");
            vcx.update(|window, cx| {
                workspace.update(cx, |ws, cx| {
                    ws.close_settings_modal(window, cx);
                });
            });
            let open = workspace.read_with(vcx, |ws, _| ws.settings_modal.is_some());
            assert!(!open);
        }
        assert_eq!(key_len(vcx), baseline, "5 cycles must not grow the keymap");
        // 多上下文键位 100% 正常。
        let names = |vcx: &mut gpui::VisualTestContext, keys: &str, contexts: &[&str]| -> Vec<String> {
            vcx.update(|_, cx| {
                let parsed = gpui::Keystroke::parse(keys).unwrap();
                let contexts: Vec<gpui::KeyContext> = contexts
                    .iter()
                    .map(|n| gpui::KeyContext::parse(n).unwrap())
                    .collect();
                let (b, _) = cx.key_bindings().borrow().bindings_for_input(&[parsed], &contexts);
                b.iter().map(|x| x.action().name().to_owned()).collect()
            })
        };
        let chat = &["ChatPanel", "PromptInput"];
        assert!(names(vcx, "ctrl-b", chat).first().is_some_and(|n| n.ends_with("BackgroundRunningTool")));
        assert!(names(vcx, "ctrl-b", chat).get(1).is_some_and(|n| n.ends_with("MoveWordLeft")));
        assert!(names(vcx, "ctrl-shift-v", chat).iter().any(|n| n.ends_with("ToggleVoice")));
        assert!(names(vcx, "alt-shift-left", chat).first().is_some_and(|n| n.ends_with("SelectWordLeft")));
        assert!(names(vcx, "alt-shift-right", chat).first().is_some_and(|n| n.ends_with("SelectWordRight")));
        assert!(names(vcx, "backspace", chat).iter().any(|n| n.contains("Backspace")));
        assert!(names(vcx, "ctrl-shift-v", &["Terminal"]).first().is_some_and(|n| n.ends_with("Paste")));
        assert!(names(vcx, "ctrl-shift-c", &["Terminal"]).first().is_some_and(|n| n.ends_with("Copy")));
    }

    #[gpui::test]
    fn non_shortcuts_modal_printable_char_never_resumes_background_composer(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(|cx| {
            crate::bind_workspace_keys(cx);
            crate::input::bind_keys(cx);
        });
        let (workspace, vcx) = cx.add_window_view(|_, cx| {
            let mut ws = Workspace::for_test(learning::Coach::new(), cx);
            ws.push_test_panel("left", cx);
            ws
        });
        let composer_text = |vcx: &gpui::VisualTestContext| {
            workspace.read_with(vcx, |ws, cx| {
                ws.slots[ws.active].panel.read(cx).input.read(cx).content.to_string()
            })
        };
        for kind in [ModalKind::Providers, ModalKind::Weixin] {
            // 非 Shortcuts 弹窗聚焦根 focus_handle。
            vcx.update(|window, cx| {
                workspace.update(cx, |ws, cx| ws.open_settings_modal(kind, window, cx));
            });
            vcx.run_until_parked();
            let root_focused = vcx.update(|window, cx| workspace.read(cx).focus_handle.is_focused(window));
            assert!(root_focused, "{kind:?} modal must focus root handle");
            vcx.simulate_keystrokes("x");
            vcx.run_until_parked();
            assert_eq!(composer_text(vcx), "", "{kind:?} modal char must not reach background composer");
            let still_open = workspace.read_with(vcx, |ws, _| {
                ws.settings_modal.as_ref().map(|m| m.kind)
            });
            assert_eq!(still_open, Some(kind));
            vcx.update(|window, cx| {
                workspace.update(cx, |ws, cx| ws.close_settings_modal(window, cx));
            });
            vcx.run_until_parked();
        }
        // Shortcuts 搜索框聚焦时正常输入（LoginInput/PromptInput 路径不受守卫影响）。
        vcx.update(|window, cx| {
            workspace.update(cx, |ws, cx| ws.open_settings_modal(ModalKind::Shortcuts, window, cx));
        });
        vcx.run_until_parked();
        vcx.simulate_keystrokes("a");
        vcx.run_until_parked();
        let search_text = workspace.read_with(vcx, |ws, cx| {
            ws.settings_modal
                .as_ref()
                .and_then(|m| m.search.as_ref())
                .map(|s| s.read(cx).content.to_string())
        });
        assert_eq!(search_text.as_deref(), Some("a"));
        vcx.update(|window, cx| {
            workspace.update(cx, |ws, cx| ws.close_settings_modal(window, cx));
        });
        vcx.run_until_parked();
        // 无弹窗时 resume 恢复：根聚焦敲 y 仍写入 composer。
        vcx.update(|window, cx| {
            let handle = workspace.read(cx).focus_handle.clone();
            window.focus(&handle, cx);
        });
        vcx.simulate_keystrokes("y");
        vcx.run_until_parked();
        assert_eq!(composer_text(vcx), "y");
    }

    #[gpui::test]
    fn global_toggle_hotkey_suspends_on_record_and_handles_conflict_error(
        cx: &mut gpui::TestAppContext,
    ) {
        use std::cell::RefCell;
        use std::rc::Rc;

        let suspended_calls = Rc::new(RefCell::new(Vec::<bool>::new()));
        let update_calls = Rc::new(RefCell::new(Vec::<Option<String>>::new()));
        let fail_next = Rc::new(RefCell::new(false));

        cx.update(|cx| {
            crate::bind_workspace_keys(cx);
            crate::input::bind_keys(cx);
            cx.set_global(crate::GlobalHotkeyHostBridge {
                update_toggle_window_hotkey: {
                    let update_calls = update_calls.clone();
                    let fail_next = fail_next.clone();
                    Rc::new(move |spec| {
                        update_calls.borrow_mut().push(spec.map(str::to_owned));
                        if *fail_next.borrow() {
                            Err("already registered by another app".to_owned())
                        } else {
                            Ok(())
                        }
                    })
                },
                set_toggle_window_hotkey_suspended: {
                    let suspended_calls = suspended_calls.clone();
                    Rc::new(move |suspended| suspended_calls.borrow_mut().push(suspended))
                },
            });
        });

        let (workspace, vcx) =
            cx.add_window_view(|_, cx| Workspace::for_test(learning::Coach::new(), cx));

        vcx.update(|window, cx| {
            workspace.update(cx, |ws, cx| {
                ws.open_settings_modal(ModalKind::Shortcuts, window, cx);
                ws.begin_recording(GLOBAL_TOGGLE_WINDOW_ID, window, cx);
            });
        });
        assert_eq!(*suspended_calls.borrow(), vec![true]);

        // Escape cancels recording and resumes global hotkey.
        vcx.simulate_keystrokes("escape");
        vcx.run_until_parked();
        assert_eq!(*suspended_calls.borrow(), vec![true, false]);

        // Record a new valid chord -> succeeds.
        vcx.update(|window, cx| {
            workspace.update(cx, |ws, cx| {
                ws.begin_recording(GLOBAL_TOGGLE_WINDOW_ID, window, cx);
            });
        });
        vcx.simulate_keystrokes("ctrl-alt-k");
        vcx.run_until_parked();
        assert_eq!(
            update_calls.borrow().last().cloned().flatten(),
            Some("ctrl-alt-k".to_owned())
        );
        let state = workspace.read_with(vcx, |ws, _| {
            ws.settings_modal
                .as_ref()
                .map(|m| (m.global_toggle_hotkey.clone(), m.notice, m.global_error.clone()))
        });
        assert_eq!(
            state,
            Some((Some("ctrl-alt-k".to_owned()), Some(Notice::GlobalSaved), None))
        );

        // Next update fails (conflict) -> keeps previous config and surfaces error.
        *fail_next.borrow_mut() = true;
        vcx.update(|window, cx| {
            workspace.update(cx, |ws, cx| {
                ws.begin_recording(GLOBAL_TOGGLE_WINDOW_ID, window, cx);
            });
        });
        vcx.simulate_keystrokes("ctrl-alt-j");
        vcx.run_until_parked();
        let state = workspace.read_with(vcx, |ws, _| {
            ws.settings_modal
                .as_ref()
                .map(|m| (m.global_toggle_hotkey.clone(), m.notice, m.global_error.clone()))
        });
        assert_eq!(
            state,
            Some((
                Some("ctrl-alt-k".to_owned()),
                Some(Notice::GlobalError),
                Some("already registered by another app".to_owned()),
            ))
        );

        // Clear/disable succeeds once host accepts.
        *fail_next.borrow_mut() = false;
        vcx.update(|_, cx| {
            workspace.update(cx, |ws, cx| {
                ws.toggle_global_toggle_hotkey_disabled(cx);
            });
        });
        let state = workspace.read_with(vcx, |ws, _| {
            ws.settings_modal
                .as_ref()
                .map(|m| (m.global_toggle_hotkey.clone(), m.notice))
        });
        assert_eq!(state, Some((Some(String::new()), Some(Notice::GlobalDisabled))));

        // Reset while recording must clear recording state and resume global hotkey.
        suspended_calls.borrow_mut().clear();
        vcx.update(|window, cx| {
            workspace.update(cx, |ws, cx| {
                ws.begin_recording(GLOBAL_TOGGLE_WINDOW_ID, window, cx);
                ws.reset_global_toggle_hotkey(cx);
            });
        });
        assert_eq!(*suspended_calls.borrow(), vec![true, false]);
        assert_eq!(
            workspace.read_with(vcx, |ws, _| {
                ws.settings_modal
                    .as_ref()
                    .map(|m| (m.recording, m.global_toggle_hotkey.clone(), m.notice))
            }),
            Some((None, None, Some(Notice::GlobalRestored)))
        );

        // Disable while recording must clear recording state and resume global hotkey.
        suspended_calls.borrow_mut().clear();
        vcx.update(|window, cx| {
            workspace.update(cx, |ws, cx| {
                ws.begin_recording(GLOBAL_TOGGLE_WINDOW_ID, window, cx);
                ws.toggle_global_toggle_hotkey_disabled(cx);
            });
        });
        assert_eq!(*suspended_calls.borrow(), vec![true, false]);
        assert_eq!(
            workspace.read_with(vcx, |ws, _| {
                ws.settings_modal
                    .as_ref()
                    .map(|m| (m.recording, m.global_toggle_hotkey.clone(), m.notice))
            }),
            Some((None, Some(String::new()), Some(Notice::GlobalDisabled)))
        );

        // Overwriting an open modal while recording must resume global hotkey.
        suspended_calls.borrow_mut().clear();
        vcx.update(|window, cx| {
            workspace.update(cx, |ws, cx| {
                ws.begin_recording(GLOBAL_TOGGLE_WINDOW_ID, window, cx);
                ws.open_settings_modal(ModalKind::Providers, window, cx);
            });
        });
        assert_eq!(*suspended_calls.borrow(), vec![true, false]);
        assert_eq!(
            workspace.read_with(vcx, |ws, _| ws.settings_modal.as_ref().and_then(|m| m.recording)),
            None
        );
    }

}
