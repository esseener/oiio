//! App-wide opt-in sound controls. The setting is persisted, not a window snapshot.
use super::*;
use crate::sounds::{self, Cue};

impl Workspace {
    pub(super) fn render_sound_settings(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let enabled = sounds::enabled(cx);
        let zh = jcode_desktop_i18n::is_zh();
        div()
            .flex()
            .flex_col()
            .gap_2()
            .mt_2()
            .child(
                div()
                    .text_color(Theme::global().TEXT_DIM)
                    .child(if zh {
                        "提示音 · 全局"
                    } else {
                        "Sounds · all windows"
                    }),
            )
            .child(
                div()
                    .id("settings-sounds")
                    .debug_selector(|| "settings-sounds".into())
                    .px_2()
                    .py_2()
                    .rounded_full()
                    .flex()
                    .justify_between()
                    .gap_2()
                    .cursor_pointer()
                    .bg(Theme::global().surface_pill_bg(false))
                    .border_1()
                    .border_color(Theme::global().surface_pill_border(false))
                    .hover(|el| el.bg(Theme::global().TOOL_BG))
                    .on_mouse_down(gpui::MouseButton::Left, cx.listener(move |this, _, _, cx| {
                        let enabled = !sounds::enabled(cx);
                        if let Err(error) = crate::config::persist_sounds_enabled(enabled) {
                            this.status = if zh {
                                format!("无法保存提示音设置：{error}")
                            } else {
                                format!("Could not save sound setting: {error}")
                            };
                            cx.notify();
                            return;
                        }
                        sounds::set_enabled(enabled, cx);
                        if enabled {
                            sounds::play(Cue::Complete, cx);
                        }
                        cx.notify();
                    }))
                    .child(if zh { "界面提示音" } else { "Sound effects" })
                    .child(div().text_color(if enabled { Theme::global().ACCENT } else { Theme::global().TEXT_DIM }).child(if enabled {
                        if zh { "开" } else { "On" }
                    } else if zh {
                        "关"
                    } else {
                        "Off"
                    })),
            )
            .child(
                div()
                    .text_color(Theme::global().TEXT_DIM)
                    .child(if zh {
                        "消息送达、任务完成、错误提醒与开关面板的轻提示音（默认关闭）。"
                    } else {
                        "Soft cues for messages, attention, errors, finished tasks, and opening or closing panels. Off by default."
                    }),
            )
            .when(enabled, |el| el.child(
                div()
                    .id("settings-sounds-preview")
                    .debug_selector(|| "settings-sounds-preview".into())
                    .px_2()
                    .py_2()
                    .rounded_full()
                    .cursor_pointer()
                    .bg(Theme::global().surface_pill_bg(false))
                    .border_1()
                    .border_color(Theme::global().surface_pill_border(false))
                    .hover(|el| el.bg(Theme::global().TOOL_BG))
                    .on_mouse_down(gpui::MouseButton::Left, cx.listener(|_, _, _, cx| {
                        sounds::play(Cue::Complete, cx);
                    }))
                    .child(if zh { "试听提示音" } else { "Play preview" }),
            ))
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[gpui::test]
    fn settings_sounds_toggle_is_global_and_preview_is_only_available_when_enabled(
        cx: &mut gpui::TestAppContext,
    ) {
        let (workspace, vcx) = cx.add_window_view(|_, cx| {
            sounds::set_enabled(false, cx);
            let mut workspace = Workspace::for_test(learning::Coach::new(), cx);
            workspace.sidebar_view = SidebarView::Settings;
            workspace
        });
        vcx.run_until_parked();
        assert!(vcx.debug_bounds("settings-sounds-preview").is_none());
        super::super::tests::click_settings_control(vcx, "settings-sounds");
        assert!(workspace.read_with(vcx, |_, cx| sounds::enabled(cx)));
        super::super::tests::click_settings_control(vcx, "settings-sounds-preview");
        workspace.update(vcx, |_, cx| {
            assert_eq!(sounds::drain_requested(cx), [Cue::Complete, Cue::Complete]);
        });
        super::super::tests::click_settings_control(vcx, "settings-sounds");
        assert!(!workspace.read_with(vcx, |_, cx| sounds::enabled(cx)));
        assert!(vcx.debug_bounds("settings-sounds-preview").is_none());
    }
}
