//! Windows WebView2 subprocess launcher for `--html-capture` and `--html-popup`.
//!
//! All Win32/COM unsafe code lives inside `jcode-desktop-sys`. This module only
//! handles safe process orchestration, environment allowlisting, concurrency
//! caps, PNG decoding, and one-shot live auto-popup tickets.

use super::{ACTIVE, MAX_SOURCE, Slot, Update};
use serde_json::json;
use std::collections::{HashSet, VecDeque};
use std::io::{Read, Write};
use std::os::windows::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, OnceLock, atomic::Ordering};
use std::time::{Duration, Instant};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const MAX_CAPTURE_CONCURRENCY: usize = 3;
const MAX_ACTIVE_POPUPS: usize = 4;
const MAX_PNG_BYTES: u64 = 16 * 1024 * 1024;
const CAPTURE_TIMEOUT: Duration = Duration::from_secs(15);
const LIVE_TICKET_TTL: Duration = Duration::from_secs(10);
const MAX_SEEN_TICKETS: usize = 256;

const ALLOWED_ENV_VARS: &[&str] = &[
    "SYSTEMROOT",
    "WINDIR",
    "TEMP",
    "TMP",
    "LOCALAPPDATA",
    "APPDATA",
    "COMSPEC",
    "PATH",
    "SYSTEMDRIVE",
    "PROGRAMDATA",
    "PROGRAMFILES",
    "PROGRAMFILES(X86)",
    "USERPROFILE",
];

#[derive(Default)]
struct LiveTicketState {
    pending: Vec<(String, Instant)>,
    seen: HashSet<String>,
    seen_order: VecDeque<String>,
}

impl LiveTicketState {
    fn mark(&mut self, call_id: &str, name: &str, ok: bool, now: Instant) {
        if !ok || name != jcode_sdk::api::inline_html::NAME || call_id.is_empty() {
            return;
        }
        self.pending
            .retain(|(_, at)| now.duration_since(*at) <= LIVE_TICKET_TTL);
        if self.seen.contains(call_id) {
            return;
        }
        while self.seen.len() >= MAX_SEEN_TICKETS {
            if let Some(oldest) = self.seen_order.pop_front() {
                self.seen.remove(&oldest);
            } else {
                break;
            }
        }
        self.seen.insert(call_id.to_owned());
        self.seen_order.push_back(call_id.to_owned());
        self.pending.push((call_id.to_owned(), now));
    }

    fn consume(&mut self, call_id: Option<&str>, now: Instant) -> bool {
        self.pending
            .retain(|(_, at)| now.duration_since(*at) <= LIVE_TICKET_TTL);
        match call_id {
            Some(id) => {
                if let Some(idx) = self.pending.iter().position(|(cid, _)| cid == id) {
                    self.pending.remove(idx);
                    true
                } else {
                    false
                }
            }
            None => self.pending.pop().is_some(),
        }
    }
}

fn live_tickets() -> &'static Mutex<LiveTicketState> {
    static STATE: OnceLock<Mutex<LiveTicketState>> = OnceLock::new();
    STATE.get_or_init(|| Mutex::new(LiveTicketState::default()))
}

#[derive(Default)]
struct PopupTracker {
    children: Vec<Child>,
    in_flight: usize,
}

fn active_popups() -> &'static Mutex<PopupTracker> {
    static POPUPS: OnceLock<Mutex<PopupTracker>> = OnceLock::new();
    POPUPS.get_or_init(|| Mutex::new(PopupTracker::default()))
}

fn reap_and_count_popups(list: &mut Vec<Child>) -> usize {
    list.retain_mut(|child| matches!(child.try_wait(), Ok(None)));
    list.len()
}

struct PopupSlotGuard;
impl Drop for PopupSlotGuard {
    fn drop(&mut self) {
        if let Ok(mut tracker) = active_popups().lock() {
            tracker.in_flight = tracker.in_flight.saturating_sub(1);
        }
    }
}

/// Record a live `inline_html` tool completion so only newly completed tool
/// calls may trigger an automatic popup (never history replay or hot reload).
pub(super) fn mark_live_tool_done(call_id: &str, name: &str, ok: bool) {
    let Ok(mut state) = live_tickets().lock() else {
        return;
    };
    state.mark(call_id, name, ok, Instant::now());
}

/// Consume a single fresh auto-popup ticket if one is available within its TTL.
/// When `call_id` is `Some`, only that exact ticket is consumed.
pub(super) fn consume_live_auto_popup(call_id: Option<&str>) -> bool {
    let Ok(mut state) = live_tickets().lock() else {
        return false;
    };
    state.consume(call_id, Instant::now())
}

fn build_worker_command(flag: &str) -> Result<Command, String> {
    let exe = std::env::current_exe().map_err(|e| format!("Cannot locate current_exe: {e}"))?;
    let mut cmd = Command::new(exe);
    cmd.arg(flag)
        .env_clear()
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::piped())
        .stderr(Stdio::null());
    for key in ALLOWED_ENV_VARS {
        if let Ok(val) = std::env::var(key) {
            cmd.env(key, val);
        }
    }
    Ok(cmd)
}

fn payload_json(title: &str, html: &str, css: &str, dark: bool, width: u32, height: u32) -> Vec<u8> {
    serde_json::to_vec(&json!({
        "title": title,
        "html": html,
        "css": css,
        "dark": dark,
        "width": width,
        "height": height,
    }))
    .unwrap_or_default()
}

pub(super) fn is_theme_dark() -> bool {
    let bg = crate::theme::Theme::selected().PANEL_BG;
    bg.r + bg.g + bg.b < 1.5
}

/// Launch an isolated `--html-popup` WebView2 window for interactive use.
pub(super) fn spawn_popup(title: Option<&str>, html: &str, css: &str) -> Result<(), String> {
    if cfg!(test) {
        return Ok(());
    }
    if html.len() > MAX_SOURCE {
        return Err(if jcode_desktop_i18n::is_zh() {
            "HTML 超过 256 KiB 上限。".into()
        } else {
            "Preview exceeds the 256 KiB limit.".into()
        });
    }
    if !jcode_desktop_sys::has_webview2_runtime() {
        return Err(if jcode_desktop_i18n::is_zh() {
            "未检测到 Microsoft Edge WebView2 Runtime，无法弹出交互窗口。".into()
        } else {
            "Microsoft Edge WebView2 Runtime is not installed.".into()
        });
    }
    let _slot = {
        let mut tracker = active_popups()
            .lock()
            .map_err(|_| "Popup tracker lock poisoned".to_owned())?;
        if reap_and_count_popups(&mut tracker.children) + tracker.in_flight >= MAX_ACTIVE_POPUPS {
            return Err(if jcode_desktop_i18n::is_zh() {
                "已达到最多 4 个同时打开的交互网页窗口，请先关闭一个。".into()
            } else {
                "Four interactive HTML popup windows are already open. Close one first.".into()
            });
        }
        tracker.in_flight += 1;
        PopupSlotGuard
    };

    let mut cmd = build_worker_command("--html-popup")?;
    cmd.stdout(Stdio::null());
    let mut child = cmd.spawn().map_err(|e| {
        if jcode_desktop_i18n::is_zh() {
            format!("无法启动 WebView2 弹窗进程：{e}")
        } else {
            format!("Failed to launch WebView2 popup: {e}")
        }
    })?;
    let bytes = payload_json(
        title.unwrap_or(""),
        html,
        css,
        is_theme_dark(),
        960,
        720,
    );
    if let Some(mut stdin) = child.stdin.take() {
        if let Err(e) = stdin.write_all(&bytes).and_then(|()| stdin.flush()) {
            let _ = child.kill();
            let _ = child.wait();
            return Err(if jcode_desktop_i18n::is_zh() {
                format!("写入 WebView2 弹窗负载失败：{e}")
            } else {
                format!("Failed to write popup payload: {e}")
            });
        }
    }
    if let Ok(mut tracker) = active_popups().lock() {
        reap_and_count_popups(&mut tracker.children);
        tracker.children.push(child);
    }
    Ok(())
}

/// Start an asynchronous `--html-capture` worker that snapshots the HTML card
/// into a PNG and sends the decoded `RenderImage` back over the channel.
pub(super) fn start_capture(
    title: Option<String>,
    source: String,
    css: String,
    viewport: (u32, u32),
    ids: crate::image_cache::ImageIds,
) -> Result<async_channel::Receiver<Update>, String> {
    if source.len() > MAX_SOURCE {
        return Err("Preview exceeds the 256 KiB limit.".into());
    }
    if !jcode_desktop_sys::has_webview2_runtime() {
        return Err(if jcode_desktop_i18n::is_zh() {
            "未检测到 Microsoft Edge WebView2 Runtime，仍可查看源码或复制。".into()
        } else {
            "Microsoft Edge WebView2 Runtime is unavailable. Source is still available.".into()
        });
    }
    if ACTIVE
        .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| {
            (n < MAX_CAPTURE_CONCURRENCY).then_some(n + 1)
        })
        .is_err()
    {
        return Err(if jcode_desktop_i18n::is_zh() {
            "已有 3 个 HTML 预览正在渲染，请稍后重试。".into()
        } else {
            "Three previews are already rendering. Retry shortly.".into()
        });
    }

    let slot = Slot;
    let dark = is_theme_dark();
    let (updates, output) = async_channel::bounded(1);
    std::thread::spawn(move || {
        let _slot = slot;
        let result = run_capture(
            title.as_deref().unwrap_or(""),
            &source,
            &css,
            dark,
            viewport,
            ids,
        );
        match result {
            Ok(img) => {
                let _ = updates.force_send(Update::Frame(img));
            }
            Err(err) => {
                let _ = updates.force_send(Update::Error(err));
            }
        }
    });
    Ok(output)
}

fn run_capture(
    title: &str,
    html: &str,
    css: &str,
    dark: bool,
    viewport: (u32, u32),
    ids: crate::image_cache::ImageIds,
) -> Result<Arc<gpui::RenderImage>, String> {
    let mut cmd = build_worker_command("--html-capture")?;
    cmd.stdout(Stdio::piped());
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("Failed to start WebView2 capture worker: {e}"))?;

    let bytes = payload_json(
        title,
        html,
        css,
        dark,
        viewport.0.clamp(240, 1600),
        viewport.1.clamp(200, 1200),
    );
    if let Some(mut stdin) = child.stdin.take() {
        if let Err(e) = stdin.write_all(&bytes) {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!("Failed to write capture payload: {e}"));
        }
        let _ = stdin.flush();
    }

    let stdout = child
        .stdout
        .take()
        .ok_or("WebView2 capture stdout unavailable")?;
    let reader = std::thread::spawn(move || -> Result<Vec<u8>, String> {
        let mut buf = Vec::new();
        stdout
            .take(MAX_PNG_BYTES + 1)
            .read_to_end(&mut buf)
            .map_err(|e| format!("Failed reading capture PNG: {e}"))?;
        if buf.len() as u64 > MAX_PNG_BYTES {
            return Err("Captured PNG exceeded 16 MiB limit.".into());
        }
        Ok(buf)
    });

    let deadline = Instant::now() + CAPTURE_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(30));
            }
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = reader.join();
                return Err(if jcode_desktop_i18n::is_zh() {
                    "WebView2 预览截图超时，请重试或直接弹出交互窗口。".into()
                } else {
                    "WebView2 preview capture timed out. Retry or pop out the window.".into()
                });
            }
            Err(e) => {
                let _ = child.kill();
                let _ = reader.join();
                return Err(format!("WebView2 capture wait failed: {e}"));
            }
        }
    };

    let png = reader
        .join()
        .map_err(|_| "Capture reader thread panicked".to_owned())??;
    if !status.success() || png.is_empty() {
        return Err(if jcode_desktop_i18n::is_zh() {
            format!("WebView2 预览渲染失败（退出码 {status}），仍可查看源码或弹出窗口。")
        } else {
            format!("WebView2 capture failed ({status}). Source or pop-out is still available.")
        });
    }

    let decoded = image::load_from_memory_with_format(&png, image::ImageFormat::Png)
        .map_err(|e| format!("Invalid PNG from WebView2 capture: {e}"))?
        .into_rgba8();
    Ok(ids.render(vec![image::Frame::new(decoded)]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn live_ticket_state_deduplicates_and_caps_seen_at_256() {
        let mut st = LiveTicketState::default();
        let t0 = Instant::now();
        let name = jcode_sdk::api::inline_html::NAME;
        st.mark("call-1", name, true, t0);
        // Duplicate call_id must be ignored.
        st.mark("call-1", name, true, t0);
        assert_eq!(st.pending.len(), 1);
        assert!(st.consume(Some("call-1"), t0));
        assert!(!st.consume(Some("call-1"), t0));
        // Even after consumption, call-1 remains deduplicated while within capacity.
        st.mark("call-1", name, true, t0);
        assert_eq!(st.pending.len(), 0);

        // Fill beyond MAX_SEEN_TICKETS so oldest entry ("call-1") is evicted.
        for i in 0..MAX_SEEN_TICKETS {
            st.mark(&format!("bulk-{i}"), name, true, t0);
        }
        assert_eq!(st.seen.len(), MAX_SEEN_TICKETS);
        assert!(!st.seen.contains("call-1"));
        assert!(st.seen.contains(&format!("bulk-{}", MAX_SEEN_TICKETS - 1)));
    }

    #[test]
    fn live_ticket_state_supports_exact_call_id_and_ttl() {
        let mut st = LiveTicketState::default();
        let t0 = Instant::now();
        let name = jcode_sdk::api::inline_html::NAME;
        st.mark("a", name, true, t0);
        st.mark("b", name, true, t0);
        assert!(!st.consume(Some("missing"), t0));
        assert!(st.consume(Some("a"), t0));
        assert!(!st.consume(Some("a"), t0));
        assert!(st.consume(Some("b"), t0));

        // Expired tickets must not be consumed.
        st.mark("expired", name, true, t0);
        assert!(!st.consume(Some("expired"), t0 + LIVE_TICKET_TTL + Duration::from_secs(1)));
    }
}
