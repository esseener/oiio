//! Lightweight auto-snapshot & one-click rollback popover attached to the
//! session composer toolbar for local Git repositories.

use super::*;
use jcode_desktop_model::git_snapshot::{self, CaptureOutcome, GitSnapshot};
use std::path::PathBuf;

const POPOVER_LIMIT: usize = 10;

#[derive(Clone, Default)]
pub(super) struct CheckpointsState {
    pub(super) open: bool,
    pub(super) loading: bool,
    pub(super) busy: bool,
    pub(super) items: Vec<GitSnapshot>,
    pub(super) error: Option<String>,
}

impl Panel {
    pub(super) fn checkpoints_available(&self) -> bool {
        !crate::harness::screenshot_mode()
            && crate::harness::remote_host(&self.session_id).is_none()
            && self
                .working_dir
                .as_deref()
                .is_some_and(|d| !d.trim().is_empty())
    }

    pub(super) fn toggle_checkpoints_popover(&mut self, cx: &mut Context<Self>) {
        if self.checkpoints.open {
            self.checkpoints.open = false;
            cx.notify();
            return;
        }
        self.checkpoints.open = true;
        self.refresh_checkpoints(cx);
    }

    pub(super) fn refresh_checkpoints(&mut self, cx: &mut Context<Self>) {
        let Some(dir) = self.working_dir.clone().filter(|d| !d.trim().is_empty()) else {
            self.checkpoints.items.clear();
            self.checkpoints.error = Some(crate::tr("No working directory").to_string());
            cx.notify();
            return;
        };
        self.checkpoints.loading = true;
        self.checkpoints.error = None;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { git_snapshot::list_snapshots(PathBuf::from(dir).as_path()) })
                .await;
            let _ = this.update(cx, |panel, cx| {
                panel.checkpoints.loading = false;
                match result {
                    Ok(items) => {
                        panel.checkpoints.items = items;
                        panel.checkpoints.error = None;
                    }
                    Err(err) => {
                        panel.checkpoints.items.clear();
                        panel.checkpoints.error = Some(err.to_string());
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn save_manual_checkpoint(&mut self, cx: &mut Context<Self>) {
        let Some(dir) = self.working_dir.clone().filter(|d| !d.trim().is_empty()) else {
            return;
        };
        self.checkpoints.busy = true;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    git_snapshot::capture_snapshot(PathBuf::from(dir).as_path(), "手动快照")
                })
                .await;
            let _ = this.update(cx, |panel, cx| {
                panel.checkpoints.busy = false;
                match result {
                    Ok(CaptureOutcome::Created(_)) | Ok(CaptureOutcome::Unchanged(_)) => {
                        panel.refresh_checkpoints(cx);
                    }
                    Ok(CaptureOutcome::NotAGitRepo) => {
                        panel.checkpoints.error =
                            Some(crate::tr("Not a Git repository").to_string());
                    }
                    Err(err) => {
                        panel.checkpoints.error = Some(err.to_string());
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn restore_checkpoint_from_ui(&mut self, selector: String, cx: &mut Context<Self>) {
        let Some(dir) = self.working_dir.clone().filter(|d| !d.trim().is_empty()) else {
            return;
        };
        self.checkpoints.busy = true;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    git_snapshot::restore_snapshot(PathBuf::from(dir).as_path(), &selector)
                })
                .await;
            let _ = this.update(cx, |panel, cx| {
                panel.checkpoints.busy = false;
                panel.checkpoints.open = false;
                match result {
                    Ok(report) => {
                        let backup_note = report
                            .backup
                            .as_ref()
                            .map(|b| format!("\n\n如需撤销本次回退，可执行 `/rollback {}`。", b.id))
                            .unwrap_or_default();
                        panel.items.push(Item::Notice {
                            text: format!(
                                "已恢复快照「{}」（`{}`），移除新增未跟踪文件 {} 个。{}",
                                report.restored.label,
                                &report.restored.id[..report.restored.id.len().min(20)],
                                report.removed_files,
                                backup_note
                            ),
                            warning: false,
                        });
                    }
                    Err(err) => {
                        panel.items.push(Item::Error(format!("恢复快照失败：{err}")));
                    }
                }
                panel.transcript_measurements.dirty = true;
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn render_checkpoints_popover(&self, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        if !self.checkpoints.open {
            return None;
        }
        let theme = Theme::global();
        let header = div()
            .flex()
            .items_center()
            .justify_between()
            .gap_2()
            .pb_1p5()
            .border_b_1()
            .border_color(theme.PANEL_BORDER)
            .child(
                div()
                    .text_size(crate::ui_scale::px(11.5))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme.TEXT)
                    .child(crate::tr("Snapshots")),
            )
            .child(
                div()
                    .id("checkpoints-save-now")
                    .debug_selector(|| "checkpoints-save-now".into())
                    .px_2()
                    .py(px(2.))
                    .rounded_full()
                    .cursor_pointer()
                    .bg(theme.ACCENT_DIM)
                    .text_color(theme.ACCENT)
                    .text_size(crate::ui_scale::px(10.5))
                    .child(crate::tr("Save snapshot"))
                    .on_click(cx.listener(|this, _, _, cx| {
                        cx.stop_propagation();
                        if !this.checkpoints.busy {
                            this.save_manual_checkpoint(cx);
                        }
                    })),
            );

        let body = if self.checkpoints.loading {
            div()
                .py_2()
                .text_size(crate::ui_scale::px(11.))
                .text_color(theme.TEXT_DIM)
                .child(crate::tr("Loading snapshots…"))
                .into_any_element()
        } else if let Some(err) = &self.checkpoints.error {
            div()
                .py_2()
                .text_size(crate::ui_scale::px(11.))
                .text_color(theme.ERROR)
                .child(err.clone())
                .into_any_element()
        } else if self.checkpoints.items.is_empty() {
            div()
                .py_2()
                .text_size(crate::ui_scale::px(11.))
                .text_color(theme.TEXT_DIM)
                .child(crate::tr(
                    "No snapshots yet. OiiO saves one automatically before each prompt in Git repos.",
                ))
                .into_any_element()
        } else {
            div()
                .flex()
                .flex_col()
                .gap_1()
                .max_h(px(260.))
                .overflow_hidden()
                .children(
                    self.checkpoints
                        .items
                        .iter()
                        .take(POPOVER_LIMIT)
                        .enumerate()
                        .map(|(idx, snap)| {
                            let snap_id = snap.id.clone();
                            let age = git_snapshot::format_relative_age(snap.created_at_unix);
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap_2()
                                .px_2()
                                .py_1()
                                .rounded_full()
                                .hover(|el| el.bg(theme.QUOTE_BG))
                                .child(
                                    div()
                                        .min_w_0()
                                        .flex_1()
                                        .flex()
                                        .flex_col()
                                        .child(
                                            div()
                                                .truncate()
                                                .text_size(crate::ui_scale::px(11.))
                                                .text_color(theme.TEXT)
                                                .child(snap.label.clone()),
                                        )
                                        .child(
                                            div()
                                                .text_size(crate::ui_scale::px(10.))
                                                .text_color(theme.TEXT_DIM)
                                                .child(format!("#{} · {age}", idx + 1)),
                                        ),
                                )
                                .child(
                                    div()
                                        .id(("checkpoint-restore", idx))
                                        .debug_selector(move || {
                                            format!("checkpoint-restore-{}", idx + 1)
                                        })
                                        .flex_none()
                                        .px_2()
                                        .py(px(2.))
                                        .rounded_full()
                                        .cursor_pointer()
                                        .bg(theme.TOOL_BG)
                                        .text_color(theme.TEXT)
                                        .text_size(crate::ui_scale::px(10.5))
                                        .hover(|el| {
                                            el.bg(Theme::global().ACCENT_DIM)
                                                .text_color(Theme::global().ACCENT)
                                        })
                                        .child(crate::tr("Restore"))
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            cx.stop_propagation();
                                            if !this.checkpoints.busy {
                                                this.restore_checkpoint_from_ui(
                                                    snap_id.clone(),
                                                    cx,
                                                );
                                            }
                                        })),
                                )
                        }),
                )
                .into_any_element()
        };

        Some(
            div()
                .debug_selector(|| "checkpoints-popover".into())
                .w(px(320.))
                .max_w(gpui::relative(0.92))
                .mb_1p5()
                .ml_auto()
                .p_2p5()
                .rounded(Theme::radius_card())
                .border_1()
                .border_color(theme.PANEL_BORDER)
                .bg({
                    let mut surface = theme.PANEL_BG;
                    if surface.a < 1.0 {
                        surface.a = surface.a.max(0.95);
                    }
                    surface
                })
                .flex()
                .flex_col()
                .gap_1p5()
                .child(header)
                .child(body)
                .into_any_element(),
        )
    }
}
