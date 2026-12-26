//! A window-sized image lightbox. The transcript stays mounted behind it, so
//! closing the preview preserves the user's scroll position and draft.
use super::*;

pub(super) fn fixture_image() -> TranscriptImage {
    TranscriptImage::new(
        "image/png".into(),
        base64::engine::general_purpose::STANDARD
            .encode(include_bytes!("../../../assets/previews/image-preview.png")),
        Some("Image preview test chart".into()),
    )
}

impl Panel {
    pub(super) fn media_preview_handler(
        &self,
        cx: &Context<Self>,
    ) -> markdown::MediaPreviewHandler {
        let scroll_panel = cx.entity().downgrade();
        let gesture_panel = scroll_panel.clone();
        let open_panel = scroll_panel.clone();
        markdown::MediaPreviewHandler {
            fit_scroll: Some(std::rc::Rc::new(move |event, window, cx| {
                let _ = scroll_panel.update(cx, |panel, cx| {
                    if panel.transcript_list.is_scrollbar_dragging() {
                        return;
                    }
                    let y = f32::from(event.delta.pixel_delta(window.line_height()).y);
                    if y == 0.0 {
                        return;
                    }
                    if event.delta.precise() {
                        panel.glide_transcript_input(-y, true, cx);
                    } else {
                        panel.glide_transcript_wheel(-y, cx);
                    }
                });
            })),
            on_gesture: Some(std::rc::Rc::new(move |_, cx| {
                let _ = gesture_panel.update(cx, |panel, _| panel.cancel_transcript_momentum());
            })),
            on_open_image: Some(std::rc::Rc::new(move |image, window, cx| {
                let _ = open_panel.update(cx, |panel, cx| {
                    panel.open_image_preview(image, window, cx);
                });
            })),
        }
    }

    pub(super) fn open_image_preview(
        &mut self,
        image: TranscriptImage,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if image.preview.is_none() {
            return;
        }
        self.image_preview = Some(image);
        self.image_preview_zoom = 1.0;
        self.image_preview_scroll = gpui::ScrollHandle::new();
        self.image_preview_drag = None;
        self.image_preview_feedback = None;
        self.focus_handle.focus(window, cx);
        cx.notify();
    }

    pub(super) fn close_image_preview(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.image_preview = None;
        self.image_preview_drag = None;
        self.image_preview_feedback = None;
        self.focus_input(window, cx);
        cx.notify();
    }

    fn preview_image_bytes(image: &TranscriptImage, preview: &gpui::Image) -> Vec<u8> {
        if !image.data.is_empty()
            && let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(&image.data)
        {
            return bytes;
        }
        preview.bytes.clone()
    }

    fn suggested_save_name(image: &TranscriptImage) -> String {
        let ext = match image.media_type.to_ascii_lowercase().as_str() {
            "image/jpeg" | "image/jpg" => "jpg",
            "image/webp" => "webp",
            "image/gif" => "gif",
            _ => "png",
        };
        let raw_stem = image
            .label
            .as_deref()
            .and_then(|label| std::path::Path::new(label).file_stem()?.to_str())
            .unwrap_or("image");
        let safe_stem: String = raw_stem
            .chars()
            .map(|c| {
                if matches!(c, '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|')
                    || c.is_control()
                {
                    '_'
                } else {
                    c
                }
            })
            .collect();
        let stem = safe_stem.trim();
        let stem = if stem.is_empty() { "image" } else { stem };
        format!("{stem}.{ext}")
    }

    fn set_image_preview_feedback(
        &mut self,
        message: impl Into<String>,
        ok: bool,
        cx: &mut Context<Self>,
    ) {
        self.image_preview_feedback = Some((message.into(), ok, Instant::now()));
        cx.notify();
    }

    fn copy_image_preview(&mut self, cx: &mut Context<Self>) {
        let Some(image) = self.image_preview.as_ref() else {
            return;
        };
        let Some(preview) = image.preview.as_ref() else {
            return;
        };
        let bytes = Self::preview_image_bytes(image, preview);
        let zh = jcode_desktop_i18n::is_zh();
        match crate::clipboard_image::write_encoded_image(&bytes) {
            Ok(()) => self.set_image_preview_feedback(if zh { "已复制" } else { "Copied" }, true, cx),
            Err(_) => {
                self.set_image_preview_feedback(if zh { "复制失败" } else { "Copy failed" }, false, cx)
            }
        }
    }

    fn save_image_preview(&mut self, cx: &mut Context<Self>) {
        let Some(image) = self.image_preview.as_ref() else {
            return;
        };
        let Some(preview) = image.preview.as_ref() else {
            return;
        };
        let bytes = Self::preview_image_bytes(image, preview);
        let suggested = Self::suggested_save_name(image);
        let start_dir = self
            .working_dir
            .as_deref()
            .map(std::path::PathBuf::from)
            .filter(|dir| dir.is_dir())
            .or_else(|| std::env::current_dir().ok())
            .unwrap_or_else(|| std::path::PathBuf::from("."));
        let selection = cx.prompt_for_new_path(&start_dir, Some(&suggested));
        let panel = cx.entity().downgrade();
        cx.spawn(async move |_, cx| {
            let Ok(Ok(Some(dest))) = selection.await else {
                return;
            };
            let result = std::fs::write(&dest, &bytes);
            let zh = jcode_desktop_i18n::is_zh();
            let _ = panel.update(cx, |panel, cx| match result {
                Ok(()) => panel.set_image_preview_feedback(
                    if zh { "已保存" } else { "Saved" },
                    true,
                    cx,
                ),
                Err(_) => panel.set_image_preview_feedback(
                    if zh { "保存失败" } else { "Save failed" },
                    false,
                    cx,
                ),
            });
        })
        .detach();
    }

    fn zoom_image_preview(&mut self, zoom: f32, cx: &mut Context<Self>) {
        let center = self.image_preview_scroll.bounds().center();
        self.zoom_image_preview_at(zoom, center, cx);
    }

    fn zoom_image_preview_at(
        &mut self,
        zoom: f32,
        position: gpui::Point<gpui::Pixels>,
        cx: &mut Context<Self>,
    ) {
        if !zoom.is_finite() {
            return;
        }
        let previous_zoom = self.image_preview_zoom;
        self.image_preview_zoom = zoom.clamp(1.0, 4.0);
        let offset = if self.image_preview_zoom == 1.0 {
            gpui::point(px(0.0), px(0.0))
        } else {
            // Keep the image point under the gesture fixed. Toolbar zoom uses
            // the viewport center, while pinch and wheel zoom use the pointer.
            let ratio = self.image_preview_zoom / previous_zoom;
            let bounds = self.image_preview_scroll.bounds();
            let anchor = position - bounds.origin;
            let previous = self.image_preview_scroll.offset();
            gpui::point(
                previous.x * ratio + anchor.x * (1.0 - ratio),
                previous.y * ratio + anchor.y * (1.0 - ratio),
            )
        };
        self.image_preview_scroll.set_offset(offset);
        cx.notify();
    }

    pub(super) fn render_image_preview(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<gpui::AnyElement> {
        let image = self.image_preview.as_ref()?;
        let preview = image.preview.clone()?;
        let zh = jcode_desktop_i18n::is_zh();
        let active_feedback = self
            .image_preview_feedback
            .as_ref()
            .filter(|(_, _, at)| at.elapsed() < std::time::Duration::from_secs(3))
            .map(|(text, ok, _)| (text.clone(), *ok));
        let overlay = div()
                .id("image-preview")
                .debug_selector(|| "image-preview".into())
                .w(window.viewport_size().width)
                .h(window.viewport_size().height)
                .flex()
                .flex_col()
                .gap_3()
                .p_4()
                .bg(Theme::global().PANEL_BG)
                .occlude()
                .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(|this, _, window, cx| {
                    this.close_image_preview(window, cx);
                    cx.stop_propagation();
                }))
                .on_scroll_wheel(|_, _, cx| cx.stop_propagation())
                .on_pinch(|_, _, cx| cx.stop_propagation())
                .child(
                    div()
                        .flex_none()
                        .flex()
                        .items_center()
                        .gap_3()
                        .text_size(crate::ui_scale::px(12.0))
                        .text_color(Theme::global().TEXT_DIM)
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .overflow_hidden()
                                .text_ellipsis()
                                .child(
                                    image
                                        .label
                                        .clone()
                                        .unwrap_or_else(|| {
                                            if zh {
                                                "图片预览".into()
                                            } else {
                                                "Image preview".into()
                                            }
                                        }),
                                ),
                        )
                        .when_some(active_feedback, |bar, (text, ok)| {
                            bar.child(
                                div()
                                    .debug_selector(|| "image-preview-feedback".into())
                                    .flex_none()
                                    .px_2()
                                    .py_1()
                                    .rounded_full()
                                    .bg(Theme::global().QUOTE_BG)
                                    .text_color(if ok {
                                        Theme::global().TEXT
                                    } else {
                                        Theme::global().ERROR
                                    })
                                    .child(text),
                            )
                        })
                        .child(
                            div()
                                .id("image-preview-copy")
                                .debug_selector(|| "image-preview-copy".into())
                                .flex_none()
                                .px_3()
                                .py_1()
                                .rounded_full()
                                .bg(Theme::global().QUOTE_BG)
                                .text_color(Theme::global().TEXT)
                                .cursor_pointer()
                                .hover(|style| style.bg(Theme::global().PANEL_BORDER))
                                .child(if zh { "复制图片" } else { "Copy" })
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.copy_image_preview(cx);
                                    cx.stop_propagation();
                                })),
                        )
                        .child(
                            div()
                                .id("image-preview-save")
                                .debug_selector(|| "image-preview-save".into())
                                .flex_none()
                                .px_3()
                                .py_1()
                                .rounded_full()
                                .bg(Theme::global().QUOTE_BG)
                                .text_color(Theme::global().TEXT)
                                .cursor_pointer()
                                .hover(|style| style.bg(Theme::global().PANEL_BORDER))
                                .child(if zh { "另存为" } else { "Save" })
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.save_image_preview(cx);
                                    cx.stop_propagation();
                                })),
                        )
                        .children(
                            [
                                ("image-preview-zoom-out", "−", -0.5),
                                (
                                    "image-preview-fit",
                                    if zh { "适应" } else { "Fit" },
                                    0.0,
                                ),
                                ("image-preview-zoom-in", "+", 0.5),
                            ]
                            .into_iter()
                            .map(|(id, label, delta)| {
                                div()
                                    .id(id)
                                    .debug_selector(move || id.into())
                                    .px_2()
                                    .py_1()
                                    .rounded_full()
                                    .cursor_pointer()
                                    .hover(|style| style.bg(Theme::global().QUOTE_BG))
                                    .child(label)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        let zoom = if delta == 0.0 {
                                            1.0
                                        } else {
                                            this.image_preview_zoom + delta
                                        };
                                        this.zoom_image_preview(zoom, cx);
                                        cx.stop_propagation();
                                    }))
                            }),
                        )
                        .child(format!("{:.0}%", self.image_preview_zoom * 100.0))
                        .child(if zh {
                            "按 Esc 关闭"
                        } else {
                            "Esc to close"
                        })
                        .child(
                            div()
                                .id("image-preview-close")
                                .debug_selector(|| "image-preview-close".into())
                                .px_3()
                                .py_1()
                                .rounded_full()
                                .cursor_pointer()
                                .hover(|style| style.bg(Theme::global().QUOTE_BG))
                                .child(if zh { "关闭 ×" } else { "Close ×" })
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.close_image_preview(window, cx);
                                    cx.stop_propagation();
                                })),
                        ),
                )
                .child(
                    div()
                        .id("image-preview-viewport")
                        .debug_selector(|| "image-preview-viewport".into())
                        .relative()
                        .flex_1()
                        .min_h_0()
                        .w_full()
                        .overflow_scroll()
                        .map(|mut view| {
                            view.style().allow_concurrent_scroll = Some(true);
                            view
                        })
                        .track_scroll(&self.image_preview_scroll)
                        .cursor(gpui::CursorStyle::OpenHand)
                        .when(self.image_preview_drag.is_some(), |view| {
                            view.cursor(gpui::CursorStyle::ClosedHand)
                        })
                        .on_pinch(cx.listener(|this, event: &gpui::PinchEvent, _, cx| {
                            this.zoom_image_preview_at(
                                this.image_preview_zoom * (1.0 + event.delta),
                                event.position,
                                cx,
                            );
                            cx.stop_propagation();
                        }))
                        .on_scroll_wheel(cx.listener(|this, event: &gpui::ScrollWheelEvent, window, cx| {
                            if crate::ui_scale::is_zoom_modifier(event.modifiers) {
                                let delta = event.delta.pixel_delta(px(20.0));
                                let factor = (f32::from(delta.y) * 0.01).clamp(-1.0, 1.0).exp();
                                this.zoom_image_preview_at(this.image_preview_zoom * factor, event.position, cx);
                                window.prevent_default();
                                cx.stop_propagation();
                            }
                        }))
                        .on_mouse_down(gpui::MouseButton::Left, cx.listener(|this, event: &gpui::MouseDownEvent, _, cx| {
                            this.image_preview_drag = Some(event.position);
                            cx.notify();
                            cx.stop_propagation();
                        }))
                        .on_mouse_move(cx.listener(|this, event: &gpui::MouseMoveEvent, _, cx| {
                            if event.pressed_button == Some(gpui::MouseButton::Left) {
                                if let Some(previous) = this.image_preview_drag {
                                    this.image_preview_drag = Some(event.position);
                                    let offset = this.image_preview_scroll.offset() + event.position - previous;
                                    this.image_preview_scroll.set_offset(offset);
                                    cx.notify();
                                    cx.stop_propagation();
                                }
                            } else if this.image_preview_drag.take().is_some() {
                                cx.notify();
                            }
                        }))
                        .on_mouse_up(gpui::MouseButton::Left, cx.listener(|this, _, _, cx| {
                            this.image_preview_drag = None;
                            cx.notify();
                        }))
                        .on_mouse_up_out(gpui::MouseButton::Left, cx.listener(|this, _, _, cx| {
                            this.image_preview_drag = None;
                            cx.notify();
                        }))
                        .on_click(cx.listener(|this, event: &gpui::ClickEvent, window, cx| {
                            this.image_preview_drag = None;
                            // GPUI also emits clicks after mouse drags. Keep pan
                            // gestures open, but let a regular click return to chat.
                            let dragged = matches!(event, gpui::ClickEvent::Mouse(event)
                                if (event.up.position - event.down.position).magnitude() > 4.0);
                            if !dragged {
                                this.close_image_preview(window, cx);
                            }
                            cx.notify();
                            cx.stop_propagation();
                        }))
                        .child(
                            div()
                                .w(gpui::relative(self.image_preview_zoom))
                                .h(gpui::relative(self.image_preview_zoom))
                                .flex_none()
                                .child(
                                    img(crate::image_cache::source(preview))
                                        .debug_selector(|| "image-preview-full".into())
                                        .size_full()
                                        .object_fit(gpui::ObjectFit::Contain),
                                ),
                        )
                        .child(crate::ui_scale::local_zoom_guard_for_scroll(&self.image_preview_scroll)),
                )
                .child(
                    div()
                        .flex_none()
                        .text_size(crate::ui_scale::px(11.0))
                        .text_color(Theme::global().TEXT_DIM)
                        .child(if zh {
                            "双指捏合或 Ctrl+滚轮缩放 · 拖拽或滚轮平移 · 点击图片关闭"
                        } else {
                            "Pinch or Ctrl+scroll to zoom · Drag or scroll to pan · Click image to close"
                        }),
                )
                .into_any_element();
        // Defer beyond panel clipping and anchor in window coordinates so the
        // viewer covers the sidebar and neighboring panels as well.
        Some(
            gpui::deferred(
                gpui::anchored()
                    .position(gpui::point(px(0.0), px(0.0)))
                    .child(overlay),
            )
            .with_priority(100)
            .into_any_element(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[gpui::test]
    fn inline_image_panel_hover_gestures_preserve_composer_and_route_scroll(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(|cx| crate::input::bind_keys(cx));
        let (workspace, vcx) = cx.add_window_view(|_, cx| {
            let mut workspace =
                crate::workspace::Workspace::for_test(crate::learning::Coach::new(), cx);
            workspace.push_test_panel("inline-gestures", cx);
            workspace
        });
        let panel = workspace
            .read_with(vcx, |workspace, _| workspace.test_panel(0))
            .unwrap();
        vcx.update(|window, cx| {
            panel.update(cx, |panel, cx| {
                *panel.items = (0..40)
                    .map(|i| Item::User(format!("earlier message {i}")))
                    .collect();
                panel.items.push(Item::Image(fixture_image()));
                panel
                    .input
                    .update(cx, |input, cx| input.set_content("draft".into(), cx));
                panel.focus_input(window, cx);
                cx.notify();
            })
        });
        vcx.run_until_parked();
        let viewport = vcx
            .debug_bounds("inline-image-viewport")
            .expect("inline viewport paints");
        let before = vcx.debug_bounds("inline-image-content").unwrap();
        assert_eq!(viewport.size.height, px(400.0));
        assert_eq!(before.size, viewport.size);
        let anchor = viewport.center();
        let transcript_before = panel.read_with(vcx, |panel, _| panel.test_scroll_offset_y());
        // No click/focus transfer precedes this hover pinch. Existing chat
        // momentum must be cancelled as the image takes ownership.
        panel.update(vcx, |panel, _| {
            panel.transcript_wheel_glide.remaining = 70.0
        });
        vcx.simulate_event(gpui::MouseMoveEvent {
            position: anchor,
            ..Default::default()
        });
        vcx.simulate_event(gpui::PinchEvent {
            position: anchor,
            delta: 1.0,
            phase: gpui::TouchPhase::Moved,
            ..Default::default()
        });
        vcx.run_until_parked();
        let zoomed = vcx.debug_bounds("inline-image-content").unwrap();
        assert_eq!(zoomed.size.height, before.size.height * 2.0);
        assert_eq!(
            panel.read_with(vcx, |panel, _| panel.transcript_wheel_glide.remaining),
            0.0
        );
        vcx.simulate_keystrokes("x");
        assert_eq!(
            panel.read_with(vcx, |panel, cx| panel.input.read(cx).snapshot().content),
            "draftx"
        );
        for (control, x, y) in [(true, 0.0, 10.0), (false, -15.0, -20.0)] {
            let old = vcx.debug_bounds("inline-image-content").unwrap();
            vcx.simulate_event(gpui::ScrollWheelEvent {
                position: anchor,
                delta: gpui::ScrollDelta::Pixels(gpui::point(px(x), px(y))),
                modifiers: gpui::Modifiers {
                    control,
                    ..Default::default()
                },
                touch_phase: gpui::TouchPhase::Moved,
            });
            vcx.run_until_parked();
            let new = vcx.debug_bounds("inline-image-content").unwrap();
            let expected = if control {
                anchor + (old.origin - anchor) * 0.1_f32.exp()
            } else {
                old.origin + gpui::point(px(x), px(y))
            };
            assert!((new.origin.x - expected.x).abs() < px(1.0));
            assert!((new.origin.y - expected.y).abs() < px(1.0));
            assert_eq!(
                panel.read_with(vcx, |panel, _| panel.test_scroll_offset_y()),
                transcript_before
            );
            assert_eq!(
                panel.read_with(vcx, |panel, _| panel.transcript_wheel_glide.remaining),
                0.0
            );
            assert!(panel.read_with(vcx, |panel, _| panel.image_preview.is_none()));
        }
        panel.update(vcx, |panel, _| {
            panel.transcript_wheel_glide.remaining = 25.0
        });
        vcx.simulate_event(gpui::MouseDownEvent {
            position: anchor,
            button: gpui::MouseButton::Left,
            ..Default::default()
        });
        assert_eq!(
            panel.read_with(vcx, |panel, _| panel.transcript_wheel_glide.remaining),
            0.0
        );
        vcx.run_until_parked();
        let moved = anchor + gpui::point(px(20.0), px(15.0));
        vcx.simulate_event(gpui::MouseMoveEvent {
            position: moved,
            pressed_button: Some(gpui::MouseButton::Left),
            ..Default::default()
        });
        vcx.run_until_parked();
        vcx.simulate_event(gpui::MouseUpEvent {
            position: moved,
            button: gpui::MouseButton::Left,
            ..Default::default()
        });
        vcx.run_until_parked();
        assert!(panel.read_with(vcx, |panel, _| panel.image_preview.is_none()));
        assert_eq!(
            panel.read_with(vcx, |panel, _| panel.test_scroll_offset_y()),
            transcript_before
        );
        let fit = vcx.debug_bounds("inline-image-fit").unwrap();
        vcx.simulate_click(fit.center(), gpui::Modifiers::default());
        vcx.run_until_parked();
        assert_eq!(vcx.debug_bounds("inline-image-content").unwrap(), before);
        // Ctrl-wheel must also bypass parent capture at fit, not just zoomed.
        vcx.simulate_event(gpui::ScrollWheelEvent {
            position: anchor,
            delta: gpui::ScrollDelta::Pixels(gpui::point(px(0.0), px(10.0))),
            modifiers: gpui::Modifiers {
                control: true,
                ..Default::default()
            },
            touch_phase: gpui::TouchPhase::Moved,
        });
        vcx.run_until_parked();
        assert!(
            vcx.debug_bounds("inline-image-content")
                .unwrap()
                .size
                .height
                > before.size.height
        );
        assert_eq!(
            panel.read_with(vcx, |panel, _| panel.test_scroll_offset_y()),
            transcript_before
        );
        let fit = vcx.debug_bounds("inline-image-fit").unwrap();
        vcx.simulate_click(fit.center(), gpui::Modifiers::default());
        vcx.run_until_parked();
        vcx.simulate_event(gpui::ScrollWheelEvent {
            position: anchor,
            delta: gpui::ScrollDelta::Lines(gpui::point(0.0, 3.0)),
            modifiers: Default::default(),
            touch_phase: gpui::TouchPhase::Moved,
        });
        assert!(
            panel.read_with(vcx, |panel, _| panel.transcript_wheel_glide.remaining
                != 0.0
                || panel.test_scroll_offset_y() != transcript_before),
            "fit wheel goes through transcript scrolling"
        );
    }

    #[gpui::test]
    fn image_click_opens_lightbox_and_preserves_draft(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| crate::input::bind_keys(cx));
        let (workspace, vcx) = cx.add_window_view(|_, cx| {
            let mut workspace =
                crate::workspace::Workspace::for_test(crate::learning::Coach::new(), cx);
            workspace.push_test_panel("image-session", cx);
            workspace
        });
        let panel = workspace
            .read_with(vcx, |workspace, _| workspace.test_panel(0))
            .unwrap();
        vcx.update(|window, cx| {
            panel.update(cx, |panel, cx| {
                *panel.items = vec![Item::Image(fixture_image())];
                panel
                    .input
                    .update(cx, |input, cx| input.set_content("draft".into(), cx));
                panel.focus_input(window, cx);
                cx.notify();
            })
        });
        vcx.run_until_parked();
        let before = vcx.debug_bounds("inline-image-viewport").unwrap();
        assert!(vcx.debug_bounds("inline-image-open").is_some());
        vcx.simulate_click(before.center(), gpui::Modifiers::default());
        vcx.run_until_parked();
        assert!(panel.read_with(vcx, |panel, _| panel.image_preview.is_some()));
        assert!(vcx.debug_bounds("image-preview").is_some());
        let copy_btn = vcx
            .debug_bounds("image-preview-copy")
            .expect("copy button paints");
        assert!(vcx.debug_bounds("image-preview-save").is_some());
        vcx.simulate_click(copy_btn.center(), gpui::Modifiers::default());
        vcx.run_until_parked();
        assert!(panel.read_with(vcx, |panel, _| {
            matches!(panel.image_preview_feedback, Some((_, true, _)))
        }));
        assert!(vcx.debug_bounds("image-preview-feedback").is_some());
        vcx.simulate_keystrokes("escape");
        vcx.run_until_parked();
        assert!(panel.read_with(vcx, |panel, _| panel.image_preview.is_none()));
        assert!(vcx.debug_bounds("image-preview").is_none());
        vcx.simulate_keystrokes("x");
        assert_eq!(
            panel.read_with(vcx, |panel, cx| panel.input.read(cx).snapshot().content),
            "draftx"
        );
    }

    #[gpui::test]
    fn image_preview_pinch_wheel_drag_and_click_to_close(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| crate::input::bind_keys(cx));
        let (workspace, vcx) = cx.add_window_view(|_, cx| {
            let mut workspace =
                crate::workspace::Workspace::for_test(crate::learning::Coach::new(), cx);
            workspace.push_test_panel("gesture-session", cx);
            workspace
        });
        let panel = workspace
            .read_with(vcx, |workspace, _| workspace.test_panel(0))
            .unwrap();
        panel.update(vcx, |panel, cx| {
            *panel.items = vec![Item::Image(fixture_image())];
            cx.notify();
        });
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            panel.update(cx, |panel, cx| {
                panel.open_image_preview(fixture_image(), window, cx);
            })
        });
        vcx.run_until_parked();
        let viewport = vcx.debug_bounds("image-preview-viewport").unwrap();
        let before = vcx.debug_bounds("image-preview-full").unwrap();
        let transcript_scroll = panel.read_with(vcx, |panel, _| panel.test_scroll_offset_y());
        let anchor =
            viewport.origin + gpui::point(viewport.size.width * 0.3, viewport.size.height * 0.4);
        for (phase, delta) in [
            (gpui::TouchPhase::Started, 0.0),
            (gpui::TouchPhase::Moved, 1.0),
            (gpui::TouchPhase::Ended, 0.0),
        ] {
            vcx.simulate_event(gpui::PinchEvent {
                position: anchor,
                delta,
                phase,
                ..Default::default()
            });
            vcx.run_until_parked();
        }
        assert_eq!(
            panel.read_with(vcx, |panel, _| panel.image_preview_zoom),
            2.0
        );
        let after = vcx.debug_bounds("image-preview-full").unwrap();
        let expected_origin = anchor + (before.origin - anchor) * 2.0;
        assert!((after.origin.x - expected_origin.x).abs() < px(1.0));
        assert!((after.origin.y - expected_origin.y).abs() < px(1.0));

        let offset = panel.read_with(vcx, |panel, _| panel.image_preview_scroll.offset());
        vcx.simulate_event(gpui::MouseDownEvent {
            position: anchor,
            button: gpui::MouseButton::Left,
            ..Default::default()
        });
        vcx.run_until_parked();
        let movement = gpui::point(px(30.0), px(20.0));
        vcx.simulate_event(gpui::MouseMoveEvent {
            position: anchor + movement,
            pressed_button: Some(gpui::MouseButton::Left),
            ..Default::default()
        });
        vcx.run_until_parked();
        assert_eq!(
            panel.read_with(vcx, |panel, _| panel.image_preview_scroll.offset()),
            offset + movement
        );
        vcx.simulate_event(gpui::MouseUpEvent {
            position: anchor + movement,
            button: gpui::MouseButton::Left,
            ..Default::default()
        });
        vcx.run_until_parked();
        assert!(
            panel.read_with(vcx, |panel, _| panel.image_preview_drag.is_none()
                && panel.image_preview.is_some())
        );

        vcx.simulate_event(gpui::ScrollWheelEvent {
            position: anchor,
            delta: gpui::ScrollDelta::Pixels(gpui::point(px(0.0), px(10.0))),
            modifiers: gpui::Modifiers {
                control: true,
                ..Default::default()
            },
            touch_phase: gpui::TouchPhase::Moved,
        });
        vcx.run_until_parked();
        let zoom = panel.read_with(vcx, |panel, _| panel.image_preview_zoom);
        assert!((zoom - 2.0 * 0.1_f32.exp()).abs() < 0.001);
        let offset = panel.read_with(vcx, |panel, _| panel.image_preview_scroll.offset());
        vcx.simulate_event(gpui::ScrollWheelEvent {
            position: anchor,
            delta: gpui::ScrollDelta::Pixels(gpui::point(px(-15.0), px(-20.0))),
            modifiers: Default::default(),
            touch_phase: gpui::TouchPhase::Moved,
        });
        vcx.run_until_parked();
        assert_eq!(
            panel.read_with(vcx, |panel, _| panel.image_preview_zoom),
            zoom
        );
        let panned = panel.read_with(vcx, |panel, _| panel.image_preview_scroll.offset());
        assert!(panned.x < offset.x && panned.y < offset.y);

        for (selector, expected_zoom) in
            [("image-preview-fit", 1.0), ("image-preview-zoom-in", 1.5)]
        {
            let button = vcx.debug_bounds(selector).unwrap();
            vcx.simulate_click(button.center(), gpui::Modifiers::default());
            vcx.run_until_parked();
            assert_eq!(
                panel.read_with(vcx, |panel, _| panel.image_preview_zoom),
                expected_zoom
            );
            assert!(panel.read_with(vcx, |panel, _| panel.image_preview.is_some()));
        }
        for (delta, expected) in [(100.0, 4.0), (f32::NAN, 4.0), (-0.99, 1.0)] {
            vcx.simulate_event(gpui::PinchEvent {
                position: anchor,
                delta,
                phase: gpui::TouchPhase::Moved,
                ..Default::default()
            });
            vcx.run_until_parked();
            assert_eq!(
                panel.read_with(vcx, |panel, _| panel.image_preview_zoom),
                expected
            );
        }
        assert_eq!(
            panel.read_with(vcx, |panel, _| panel.image_preview_scroll.offset()),
            gpui::point(px(0.0), px(0.0))
        );
        assert_eq!(
            panel.read_with(vcx, |panel, _| panel.test_scroll_offset_y()),
            transcript_scroll
        );
        let zoom_in = vcx.debug_bounds("image-preview-zoom-in").unwrap();
        vcx.simulate_click(zoom_in.center(), gpui::Modifiers::default());
        vcx.run_until_parked();
        assert!(panel.read_with(vcx, |panel, _| panel.image_preview.is_some()));
        vcx.simulate_click(anchor, gpui::Modifiers::default());
        vcx.run_until_parked();
        assert!(panel.read_with(vcx, |panel, _| panel.image_preview.is_none()));
    }
    #[gpui::test]
    fn mermaid_streamed_inline_zoom_pan_fit_preserves_transcript_and_draft(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(crate::input::bind_keys);
        let (workspace, vcx) = cx.add_window_view(|_, cx| {
            let mut workspace =
                crate::workspace::Workspace::for_test(crate::learning::Coach::new(), cx);
            workspace.push_test_panel("diagram-session", cx);
            workspace
        });
        let panel = workspace
            .read_with(vcx, |workspace, _| workspace.test_panel(0))
            .unwrap();
        vcx.update(|window, cx| {
            panel.update(cx, |panel, cx| {
                *panel.items = (0..5)
                    .map(|i| Item::User(format!("earlier message {i}")))
                    .collect();
                panel.input.update(cx, |input, cx| {
                    input.set_content("diagram draft".into(), cx)
                });
                panel.focus_input(window, cx);
                panel.apply(
                    &ApiEvent::TextDelta {
                        message_id: None,
                        session_id: "diagram-session".into(),
                        text: "```mermaid\nflowchart LR\nA[Start] --> B[Done]\n```".into(),
                    },
                    cx,
                );
            })
        });
        vcx.run_until_parked();
        let before = vcx
            .debug_bounds("inline-image-content")
            .expect("shared inline viewport paints");
        let viewport = vcx.debug_bounds("inline-image-viewport").unwrap();
        let anchor = viewport.center();
        let transcript_before = panel.read_with(vcx, |panel, _| panel.test_scroll_offset_y());
        panel.update(vcx, |panel, _| {
            panel.transcript_wheel_glide.remaining = 70.0
        });
        vcx.simulate_event(gpui::MouseMoveEvent {
            position: anchor,
            ..Default::default()
        });
        vcx.simulate_event(gpui::PinchEvent {
            position: anchor,
            delta: 1.0,
            phase: gpui::TouchPhase::Moved,
            ..Default::default()
        });
        vcx.run_until_parked();
        let zoomed = vcx.debug_bounds("inline-image-content").unwrap();
        assert!(
            (zoomed.size.width - before.size.width * 2.0).abs() < px(1.0),
            "pinch geometry: before={before:?}, zoomed={zoomed:?}, viewport={viewport:?}"
        );
        assert!((zoomed.size.height - before.size.height * 2.0).abs() < px(1.0));
        assert_eq!(
            vcx.debug_bounds("md-mermaid-native").unwrap().size,
            zoomed.size
        );
        assert_eq!(
            panel.read_with(vcx, |panel, _| panel.transcript_wheel_glide.remaining),
            0.0
        );
        for (control, x, y) in [(true, 0.0, 10.0), (false, -15.0, -20.0)] {
            let old = vcx.debug_bounds("inline-image-content").unwrap();
            vcx.simulate_event(gpui::ScrollWheelEvent {
                position: anchor,
                delta: gpui::ScrollDelta::Pixels(gpui::point(px(x), px(y))),
                modifiers: gpui::Modifiers {
                    control,
                    ..Default::default()
                },
                touch_phase: gpui::TouchPhase::Moved,
            });
            vcx.run_until_parked();
            let new = vcx.debug_bounds("inline-image-content").unwrap();
            if control {
                assert!(new.size.width > old.size.width);
            } else {
                assert!((new.origin.x - old.origin.x - px(x)).abs() < px(1.0));
                assert!((new.origin.y - old.origin.y - px(y)).abs() < px(1.0));
            }
            assert_eq!(
                panel.read_with(vcx, |panel, _| panel.test_scroll_offset_y()),
                transcript_before
            );
        }
        let old = vcx.debug_bounds("inline-image-content").unwrap();
        vcx.simulate_event(gpui::MouseDownEvent {
            position: anchor,
            button: gpui::MouseButton::Left,
            ..Default::default()
        });
        vcx.simulate_event(gpui::MouseMoveEvent {
            position: anchor + gpui::point(px(10.0), px(10.0)),
            pressed_button: Some(gpui::MouseButton::Left),
            ..Default::default()
        });
        vcx.simulate_event(gpui::MouseUpEvent {
            position: anchor + gpui::point(px(10.0), px(10.0)),
            button: gpui::MouseButton::Left,
            ..Default::default()
        });
        vcx.run_until_parked();
        let panned = vcx.debug_bounds("inline-image-content").unwrap();
        assert!((panned.origin.x - old.origin.x - px(10.0)).abs() < px(1.0));
        assert_eq!(panned.size, old.size, "drag must not toggle expansion");
        let fit = vcx.debug_bounds("inline-image-fit").unwrap();
        vcx.simulate_click(fit.center(), gpui::Modifiers::default());
        vcx.run_until_parked();
        assert_eq!(
            vcx.debug_bounds("inline-image-content").unwrap().size,
            before.size
        );
        let fitted_viewport = vcx.debug_bounds("inline-image-viewport").unwrap();
        // Copy a wire's endpoints, then a node label, via the real viewport.
        let click = |vcx: &mut gpui::VisualTestContext, selector: &'static str| {
            let center = vcx.debug_bounds(selector).expect(selector).center();
            vcx.simulate_click(center, gpui::Modifiers::default());
            vcx.run_until_parked();
        };
        for (target, expected) in [
            ("md-mermaid-edge-0", "Start → Done"),
            ("md-mermaid-node-1", "Done"),
        ] {
            click(vcx, target);
            click(vcx, "md-mermaid-copy");
            assert_eq!(
                vcx.update(|_, cx| cx.read_from_clipboard().and_then(|item| item.text()))
                    .as_deref(),
                Some(expected)
            );
            assert_eq!(
                vcx.debug_bounds("inline-image-viewport"),
                Some(fitted_viewport)
            );
        }
        click(vcx, "md-mermaid-zoom");
        assert_eq!(
            vcx.debug_bounds("inline-image-viewport"),
            Some(fitted_viewport)
        );
        let enlarged = vcx
            .debug_bounds("md-mermaid-node-1")
            .expect("zoom keeps selection visible");
        assert!(fitted_viewport.contains(&enlarged.center()));
        click(vcx, "inline-image-fit");
        click(vcx, "md-mermaid-node-1");
        // The center is now a wire. Click blank paper to expand in place.
        vcx.simulate_click(
            fitted_viewport.origin + gpui::point(px(5.), px(5.)),
            gpui::Modifiers::default(),
        );
        vcx.run_until_parked();
        assert!(
            vcx.debug_bounds("inline-image-viewport")
                .unwrap()
                .size
                .width
                > viewport.size.width
        );
        assert!(
            vcx.debug_bounds("image-preview").is_none(),
            "no separate SVG viewer"
        );
        vcx.simulate_keystrokes("x");
        assert_eq!(
            panel.read_with(vcx, |panel, cx| panel.input.read(cx).snapshot().content),
            "diagram draftx"
        );
    }
}
