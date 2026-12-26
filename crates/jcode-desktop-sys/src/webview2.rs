//! Sandboxed Microsoft Edge WebView2 worker for Windows HTML previews and popups.
//!
//! All Win32, COM, and WebView2 `unsafe` code is isolated here. Both
//! `--html-capture` (offscreen PNG snapshot for the inline chat card) and
//! `--html-popup` (interactive native window) share the same ephemeral profile
//! and strict double-layer sandbox.

use serde::Deserialize;
use std::cell::RefCell;
use std::io::{Read, Write};
use std::ptr;
use std::rc::Rc;
use std::time::{Duration, Instant};

use webview2_com::Microsoft::Web::WebView2::Win32::{
    COREWEBVIEW2_CAPTURE_PREVIEW_IMAGE_FORMAT_PNG, COREWEBVIEW2_PERMISSION_STATE_DENY,
    CreateCoreWebView2EnvironmentWithOptions, GetAvailableCoreWebView2BrowserVersionString,
    ICoreWebView2, ICoreWebView2Controller, ICoreWebView2Environment, ICoreWebView2Settings2,
};
use webview2_com::{
    CapturePreviewCompletedHandler, CreateCoreWebView2ControllerCompletedHandler,
    CreateCoreWebView2EnvironmentCompletedHandler, NavigationCompletedEventHandler,
    NavigationStartingEventHandler, NewWindowRequestedEventHandler,
    PermissionRequestedEventHandler, WebMessageReceivedEventHandler, take_pwstr,
};
use windows::Win32::Foundation::{COLORREF, GlobalFree, HGLOBAL, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{DWMWA_USE_IMMERSIVE_DARK_MODE, DwmSetWindowAttribute};
use windows::Win32::Graphics::Gdi::{CreateSolidBrush, DeleteObject, HBRUSH};
use windows::Win32::System::Com::StructuredStorage::CreateStreamOnHGlobal;
use windows::Win32::System::Com::{
    COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize, IStream,
    STATFLAG_NONAME, STATSTG, STREAM_SEEK_SET,
};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Memory::{
    GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock,
};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::{
    AdjustWindowRectEx, CREATESTRUCTW, CreateWindowExW, DefWindowProcW,
    DestroyWindow, DispatchMessageW, GWLP_USERDATA, GetClientRect, GetForegroundWindow,
    GetMessageW, GetWindowLongPtrW, IsChild, KillTimer, LoadCursorW, MINMAXINFO, MSG, PostMessageW,
    PostQuitMessage,
    RegisterClassW, SPI_GETWORKAREA, SW_SHOW, SW_SHOWNORMAL, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS,
    SetForegroundWindow, SetTimer, SetWindowLongPtrW, ShowWindow, SystemParametersInfoW,
    TranslateMessage, WM_CLOSE, WM_CREATE, WM_DESTROY, WM_GETMINMAXINFO, WM_SIZE, WM_TIMER,
    WNDCLASSW, WS_EX_TOOLWINDOW, WS_OVERLAPPEDWINDOW, WS_POPUP,
};
use windows::core::{BOOL, Interface, PCWSTR, PWSTR, w};

const MAX_STDIN_BYTES: usize = 512 * 1024;
const MAX_HTML_BYTES: usize = 256 * 1024;
const MAX_CSS_BYTES: usize = 32 * 1024;
const MAX_COPY_BYTES: usize = 64 * 1024;
const MAX_URL_BYTES: usize = 2048;
const COPY_MIN_INTERVAL: Duration = Duration::from_millis(300);
const OPEN_URL_MIN_INTERVAL: Duration = Duration::from_millis(1000);

const CAPTURE_MIN_W: u32 = 240;
const CAPTURE_MAX_W: u32 = 1600;
const CAPTURE_MIN_H: u32 = 200;
const CAPTURE_MAX_H: u32 = 1200;

const POPUP_DEFAULT_W: u32 = 960;
const POPUP_DEFAULT_H: u32 = 720;
const POPUP_MIN_W: i32 = 360;
const POPUP_MIN_H: i32 = 260;

const CF_UNICODETEXT_FMT: u32 = 13;

const TIMER_SETTLE: usize = 1;
const TIMER_WATCHDOG: usize = 2;
const TIMER_AUTO_CLOSE: usize = 3;

const SETTLE_DELAY_MS: u32 = 220;
const CAPTURE_WATCHDOG_MS: u32 = 12_000;

/// Strict CSP applied to the outer shell document.
const OUTER_CSP: &str = "default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; img-src data: blob:; font-src data:; connect-src 'none'; frame-src 'none'; object-src 'none'; base-uri 'none'; form-action 'none'";

/// Strict CSP applied inside the sandboxed srcdoc iframe.
const INNER_CSP: &str = "default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; img-src data: blob:; font-src data:; connect-src 'none'; frame-src 'none'; object-src 'none'; base-uri 'none'; form-action 'none'; media-src 'none'; worker-src 'none'";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum WorkerMode {
    Capture,
    Popup { auto_close_ms: Option<u64> },
}

#[derive(Debug, Deserialize)]
struct WorkerPayload {
    #[serde(default)]
    title: String,
    html: String,
    #[serde(default)]
    css: String,
    #[serde(default = "default_dark")]
    dark: bool,
    #[serde(default = "default_width")]
    width: u32,
    #[serde(default = "default_height")]
    height: u32,
}

fn default_dark() -> bool {
    true
}
fn default_width() -> u32 {
    POPUP_DEFAULT_W
}
fn default_height() -> u32 {
    POPUP_DEFAULT_H
}

#[derive(Debug, Eq, PartialEq)]
enum WebAction {
    Ready,
    Copy(String),
    OpenUrl(String),
}

/// Whether the Microsoft Edge WebView2 runtime is installed and usable.
pub fn has_webview2_runtime() -> bool {
    let mut version = PWSTR::null();
    // SAFETY: `PCWSTR::null()` asks WebView2 for the default system runtime
    // and `version` is a valid out-pointer that we free with `CoTaskMemFree`
    // (via `take_pwstr`) when the call succeeds.
    let hr = unsafe { GetAvailableCoreWebView2BrowserVersionString(PCWSTR::null(), &mut version) };
    if hr.is_err() || version.is_null() {
        return false;
    }
    let text = take_pwstr(version);
    !text.trim().is_empty()
}

/// If the process was launched with `--html-capture` or `--html-popup`, run
/// the isolated WebView2 worker and return its process exit code.
pub fn run_html_worker_if_requested() -> Option<i32> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mode = parse_worker_args(&args)?;
    let code = match run_worker(mode) {
        Ok(()) => 0,
        Err(err) => {
            let _ = writeln!(std::io::stderr(), "{err}");
            1
        }
    };
    Some(code)
}

fn parse_worker_args(args: &[String]) -> Option<WorkerMode> {
    let mut is_capture = false;
    let mut is_popup = false;
    let mut auto_close_ms: Option<u64> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--html-capture" => is_capture = true,
            "--html-popup" => is_popup = true,
            "--auto-close-ms" => {
                if let Some(val) = args.get(i + 1) {
                    if let Ok(ms) = val.parse::<u64>() {
                        auto_close_ms = Some(ms.clamp(100, 3_600_000));
                    }
                    i += 1;
                }
            }
            _ => {}
        }
        i += 1;
    }
    if is_capture {
        Some(WorkerMode::Capture)
    } else if is_popup {
        Some(WorkerMode::Popup { auto_close_ms })
    } else {
        None
    }
}

fn read_payload_from_stdin() -> Result<WorkerPayload, String> {
    let mut buf = Vec::new();
    std::io::stdin()
        .take((MAX_STDIN_BYTES as u64) + 1)
        .read_to_end(&mut buf)
        .map_err(|e| format!("Failed to read HTML worker payload: {e}"))?;
    if buf.len() > MAX_STDIN_BYTES {
        return Err("HTML worker payload exceeds 512 KiB limit.".into());
    }
    serde_json::from_slice(&buf).map_err(|e| format!("Invalid HTML worker JSON payload: {e}"))
}

fn escape_html_attr(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + 64);
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(ch),
        }
    }
    out
}

fn json_script_literal(input: &str) -> String {
    serde_json::to_string(input)
        .unwrap_or_else(|_| "\"\"".into())
        .replace('<', "\\u003c")
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029")
}

/// Build the double-layer sandboxed HTML document loaded via `NavigateToString`.
fn build_sandbox_html(html: &str, css: &str, dark: bool) -> Result<String, String> {
    if html.len() > MAX_HTML_BYTES {
        return Err("HTML preview exceeds 256 KiB limit.".into());
    }
    if css.len() > MAX_CSS_BYTES {
        return Err("HTML preview CSS exceeds 32 KiB limit.".into());
    }
    let bg = if dark { "#111318" } else { "#ffffff" };
    let css_json = json_script_literal(css);

    let child = format!(
        concat!(
            "<!doctype html><html><head><meta charset=\"utf-8\">",
            "<meta http-equiv=\"Content-Security-Policy\" content=\"{inner_csp}\">",
            "<style id=\"jc-theme-sheet\"></style>",
            "<script>(()=>{{",
            "const s=document.getElementById('jc-theme-sheet');",
            "s.textContent={css_json};",
            "const post=(m)=>{{try{{parent.postMessage(Object.assign({{__jc:1}},m),'*');}}catch(_){{}}}};",
            "const hasActivation=()=>!!(navigator.userActivation&&navigator.userActivation.isActive);",
            "window.jcode=Object.freeze({{",
            "copyToClipboard:(t)=>{{if(!hasActivation())return;post({{type:'copy',text:String(t??'')}});}},",
            "openURL:(u)=>{{if(!hasActivation())return;post({{type:'open_url',url:String(u??'')}});}}",
            "}});",
            "const ready=()=>requestAnimationFrame(()=>requestAnimationFrame(()=>post({{type:'ready'}})));",
            "if(document.readyState==='loading'){{addEventListener('DOMContentLoaded',()=>{{document.documentElement.append(s);ready();}},{{once:true}});}}",
            "else{{document.documentElement.append(s);ready();}}",
            "}})()</script></head><body>{html}</body></html>"
        ),
        inner_csp = INNER_CSP,
        css_json = css_json,
        html = html,
    );

    let escaped_child = escape_html_attr(&child);
    let outer = format!(
        concat!(
            "<!doctype html><html><head><meta charset=\"utf-8\">",
            "<meta http-equiv=\"Content-Security-Policy\" content=\"{outer_csp}\">",
            "<style>html,body{{margin:0;padding:0;width:100%;height:100%;overflow:hidden;background:{bg};}}",
            "iframe{{border:0;display:block;width:100%;height:100%;background:{bg};}}</style>",
            "</head><body>",
            "<iframe id=\"sandbox\" sandbox=\"allow-scripts\" referrerpolicy=\"no-referrer\" srcdoc=\"{escaped_child}\"></iframe>",
            "<script>(()=>{{",
            "const f=document.getElementById('sandbox');",
            "addEventListener('message',(e)=>{{",
            "if(e.source!==f.contentWindow)return;",
            "const d=e.data;if(!d||d.__jc!==1||typeof d.type!=='string')return;",
            "const w=window.chrome&&window.chrome.webview;if(!w)return;",
            "if(d.type==='ready'){{w.postMessage({{type:'ready'}});}}",
            "else if(d.type==='copy'&&typeof d.text==='string'){{if(!(navigator.userActivation&&navigator.userActivation.isActive))return;w.postMessage({{type:'copy',text:d.text}});}}",
            "else if(d.type==='open_url'&&typeof d.url==='string'){{if(!(navigator.userActivation&&navigator.userActivation.isActive))return;w.postMessage({{type:'open_url',url:d.url}});}}",
            "}});",
            "}})()</script></body></html>"
        ),
        outer_csp = OUTER_CSP,
        bg = bg,
        escaped_child = escaped_child,
    );
    Ok(outer)
}

fn is_safe_external_url(url: &str) -> bool {
    if url.is_empty() || url.len() > MAX_URL_BYTES {
        return false;
    }
    if url.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return false;
    }
    url.starts_with("http://") || url.starts_with("https://")
}

/// Strictly whitelist messages coming out of WebView2 `WebMessageReceived`.
fn parse_web_message(raw_json: &str) -> Option<WebAction> {
    let val: serde_json::Value = serde_json::from_str(raw_json).ok()?;
    let obj = val.as_object()?;
    match obj.get("type")?.as_str()? {
        "ready" => Some(WebAction::Ready),
        "copy" => {
            let text = obj.get("text")?.as_str()?;
            if text.len() > MAX_COPY_BYTES {
                return None;
            }
            Some(WebAction::Copy(text.to_owned()))
        }
        "open_url" => {
            let url = obj.get("url")?.as_str()?;
            if !is_safe_external_url(url) {
                return None;
            }
            Some(WebAction::OpenUrl(url.to_owned()))
        }
        _ => None,
    }
}

fn is_allowed_initial_uri(uri: &str) -> bool {
    uri.is_empty()
        || uri == "about:blank"
        || uri == "about:srcdoc"
        || uri.starts_with("data:text/html")
}

fn is_allowed_frame_uri(uri: &str) -> bool {
    uri.is_empty() || uri == "about:blank" || uri == "about:srcdoc"
}

fn is_popup_foreground(hwnd: HWND) -> bool {
    // SAFETY: `GetForegroundWindow` and `IsChild` are read-only Win32 window queries.
    let fg = unsafe { GetForegroundWindow() };
    !fg.0.is_null() && (fg == hwnd || unsafe { IsChild(hwnd, fg).as_bool() })
}

fn should_allow_web_action(
    mode: WorkerMode,
    action: &WebAction,
    now: Instant,
    last_copy_at: &mut Option<Instant>,
    last_open_url_at: &mut Option<Instant>,
) -> bool {
    match (mode, action) {
        (_, WebAction::Ready) => true,
        (WorkerMode::Capture, WebAction::Copy(_) | WebAction::OpenUrl(_)) => false,
        (WorkerMode::Popup { .. }, WebAction::Copy(_)) => {
            if last_copy_at.is_some_and(|t| now.duration_since(t) < COPY_MIN_INTERVAL) {
                return false;
            }
            *last_copy_at = Some(now);
            true
        }
        (WorkerMode::Popup { .. }, WebAction::OpenUrl(_)) => {
            if last_open_url_at.is_some_and(|t| now.duration_since(t) < OPEN_URL_MIN_INTERVAL) {
                return false;
            }
            *last_open_url_at = Some(now);
            true
        }
    }
}

fn format_popup_title(title: &str) -> String {
    let trimmed = title.trim();
    if trimmed.is_empty() {
        "OiiO 交互网页预览".to_owned()
    } else {
        format!("{trimmed} · OiiO 交互预览")
    }
}

fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn copy_text_to_clipboard(hwnd: HWND, text: &str) {
    if text.len() > MAX_COPY_BYTES {
        return;
    }
    let wide = to_wide(text);
    let byte_len = wide.len() * std::mem::size_of::<u16>();
    // SAFETY: `hwnd` is our live window handle; `OpenClipboard` is balanced by
    // `CloseClipboard` before returning.
    if unsafe { OpenClipboard(Some(hwnd)) }.is_err() {
        return;
    }
    // SAFETY: We hold the open clipboard lock.
    unsafe {
        let _ = EmptyClipboard();
    }
    // SAFETY: Allocate moveable global memory sized for the null-terminated UTF-16 buffer.
    let Ok(hmem) = (unsafe { GlobalAlloc(GMEM_MOVEABLE, byte_len) }) else {
        // SAFETY: Balance OpenClipboard on allocation failure.
        unsafe {
            let _ = CloseClipboard();
        }
        return;
    };
    // SAFETY: `hmem` is freshly allocated and valid for `byte_len` bytes.
    let dst = unsafe { GlobalLock(hmem) };
    if dst.is_null() {
        // SAFETY: Free unused allocation and release clipboard lock.
        unsafe {
            let _ = GlobalFree(Some(hmem));
            let _ = CloseClipboard();
        }
        return;
    }
    // SAFETY: `wide` is `byte_len` bytes and `dst` is locked for `byte_len` bytes with no overlap.
    unsafe {
        ptr::copy_nonoverlapping(wide.as_ptr().cast::<u8>(), dst.cast::<u8>(), byte_len);
        let _ = GlobalUnlock(hmem);
    }
    let handle = windows::Win32::Foundation::HANDLE(hmem.0);
    // SAFETY: `CF_UNICODETEXT_FMT` matches the UTF-16 null-terminated buffer.
    // On success the system owns `hmem`; on failure we free it ourselves.
    if unsafe { SetClipboardData(CF_UNICODETEXT_FMT, Some(handle)) }.is_err() {
        // SAFETY: System rejected ownership, so we must free `hmem`.
        unsafe {
            let _ = GlobalFree(Some(hmem));
        }
    }
    // SAFETY: Release the clipboard lock acquired above.
    unsafe {
        let _ = CloseClipboard();
    }
}

fn open_external_url(hwnd: HWND, url: &str) {
    if !is_safe_external_url(url) {
        return;
    }
    let wide = to_wide(url);
    // SAFETY: `hwnd` is our live window handle; `open` verb and `wide` URL are
    // valid null-terminated UTF-16 strings that have already passed scheme and
    // control-character validation.
    unsafe {
        let _ = ShellExecuteW(
            Some(hwnd),
            w!("open"),
            PCWSTR(wide.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        );
    }
}

fn read_stream_all(stream: &IStream) -> Result<Vec<u8>, String> {
    let mut stat = STATSTG::default();
    // SAFETY: `stat` is a valid initialized out-parameter for `IStream::Stat`.
    unsafe {
        stream
            .Stat(&mut stat, STATFLAG_NONAME)
            .map_err(|e| format!("IStream::Stat failed: {e}"))?;
    }
    let size = stat.cbSize as usize;
    if size == 0 || size > 32 * 1024 * 1024 {
        return Err(format!("Unexpected PNG capture stream size: {size}"));
    }
    // SAFETY: Seek back to offset 0 before reading the captured PNG bytes.
    unsafe {
        stream
            .Seek(0, STREAM_SEEK_SET, None)
            .map_err(|e| format!("IStream::Seek failed: {e}"))?;
    }
    let mut out = vec![0u8; size];
    let mut offset = 0usize;
    while offset < size {
        let chunk = (size - offset).min(64 * 1024) as u32;
        let mut read = 0u32;
        // SAFETY: `out[offset..]` has at least `chunk` writable bytes.
        let hr = unsafe {
            stream.Read(
                out[offset..].as_mut_ptr().cast(),
                chunk,
                Some(&mut read),
            )
        };
        if hr.is_err() || read == 0 {
            break;
        }
        offset += read as usize;
    }
    out.truncate(offset);
    if out.is_empty() {
        return Err("Captured PNG stream was empty.".into());
    }
    Ok(out)
}

struct WindowState {
    mode: WorkerMode,
    hwnd: HWND,
    controller: Option<ICoreWebView2Controller>,
    webview: Option<ICoreWebView2>,
    initial_nav_allowed: bool,
    capture_started: bool,
    capture_scheduled: bool,
    error: Option<String>,
    png_bytes: Option<Vec<u8>>,
    last_copy_at: Option<Instant>,
    last_open_url_at: Option<Instant>,
}

impl WindowState {
    fn sync_bounds(&self) {
        let Some(controller) = &self.controller else {
            return;
        };
        let mut rect = RECT::default();
        // SAFETY: `self.hwnd` is our live window handle and `rect` is valid.
        if unsafe { GetClientRect(self.hwnd, &mut rect) }.is_ok() {
            // SAFETY: `controller` is a live `ICoreWebView2Controller`.
            unsafe {
                let _ = controller.SetBounds(rect);
            }
        }
    }

    fn close_webview(&mut self) {
        self.webview = None;
        if let Some(controller) = self.controller.take() {
            // SAFETY: `controller` is owned by this window and closed once on teardown.
            unsafe {
                let _ = controller.Close();
            }
        }
    }

    fn schedule_capture(&mut self) {
        if !matches!(self.mode, WorkerMode::Capture)
            || self.capture_scheduled
            || self.capture_started
        {
            return;
        }
        self.capture_scheduled = true;
        // SAFETY: `self.hwnd` is our live window; `TIMER_SETTLE` fires on the UI thread.
        unsafe {
            SetTimer(Some(self.hwnd), TIMER_SETTLE, SETTLE_DELAY_MS, None);
        }
    }

    fn begin_capture(state: &Rc<RefCell<Self>>) {
        let (hwnd, webview) = {
            let mut st = state.borrow_mut();
            if st.capture_started {
                return;
            }
            st.capture_started = true;
            let Some(wv) = st.webview.clone() else {
                st.error = Some("WebView2 instance missing during capture.".into());
                let hwnd = st.hwnd;
                drop(st);
                // SAFETY: Post WM_CLOSE to exit message loop cleanly.
                unsafe {
                    let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
                }
                return;
            };
            (st.hwnd, wv)
        };

        // SAFETY: `CreateStreamOnHGlobal(HGLOBAL::default(), true)` creates an
        // in-memory COM stream that owns and frees its backing global memory.
        let stream: IStream = match unsafe { CreateStreamOnHGlobal(HGLOBAL::default(), true) } {
            Ok(s) => s,
            Err(e) => {
                state.borrow_mut().error = Some(format!("CreateStreamOnHGlobal failed: {e}"));
                // SAFETY: Post WM_CLOSE to exit message loop cleanly.
                unsafe {
                    let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
                }
                return;
            }
        };

        let state_cb = state.clone();
        let stream_cb = stream.clone();
        let handler = CapturePreviewCompletedHandler::create(Box::new(move |hr| {
            let mut st = state_cb.borrow_mut();
            match hr.map_err(|e| format!("CapturePreview failed: {e}")).and_then(|()| {
                read_stream_all(&stream_cb)
            }) {
                Ok(bytes) => st.png_bytes = Some(bytes),
                Err(err) => st.error = Some(err),
            }
            let hwnd = st.hwnd;
            drop(st);
            // SAFETY: Close the offscreen host window so the worker exits cleanly.
            unsafe {
                let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
            }
            Ok(())
        }));

        // SAFETY: `webview`, `stream`, and `handler` are live COM objects on the UI thread.
        let hr = unsafe {
            webview.CapturePreview(
                COREWEBVIEW2_CAPTURE_PREVIEW_IMAGE_FORMAT_PNG,
                &stream,
                &handler,
            )
        };
        if let Err(e) = hr {
            state.borrow_mut().error = Some(format!("CapturePreview call failed: {e}"));
            // SAFETY: Exit message loop on immediate COM failure.
            unsafe {
                let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
            }
        }
    }
}

struct StateHolder(Rc<RefCell<WindowState>>);

unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_CREATE {
        // SAFETY: On `WM_CREATE`, `lparam` points to a valid `CREATESTRUCTW`.
        let cs = unsafe { &*(lparam.0 as *const CREATESTRUCTW) };
        if !cs.lpCreateParams.is_null() {
            // SAFETY: Store our `StateHolder` pointer in window user data.
            unsafe {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, cs.lpCreateParams as isize);
            }
        }
        return LRESULT(0);
    }

    // SAFETY: Retrieve the `StateHolder` pointer stored during `WM_CREATE`.
    let holder_ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const StateHolder };
    if holder_ptr.is_null() {
        // SAFETY: Forward unhandled messages before user data is attached.
        return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
    }
    // SAFETY: `holder_ptr` lives for the entire lifetime of the window loop in `run_worker`.
    let state = unsafe { (*holder_ptr).0.clone() };

    match msg {
        WM_SIZE => {
            state.borrow().sync_bounds();
            LRESULT(0)
        }
        WM_GETMINMAXINFO => {
            let mode = state.borrow().mode;
            if matches!(mode, WorkerMode::Popup { .. }) {
                // SAFETY: On `WM_GETMINMAXINFO`, `lparam` points to a valid `MINMAXINFO`.
                let info = unsafe { &mut *(lparam.0 as *mut MINMAXINFO) };
                info.ptMinTrackSize = POINT {
                    x: POPUP_MIN_W,
                    y: POPUP_MIN_H,
                };
            }
            LRESULT(0)
        }
        WM_TIMER => {
            let timer_id = wparam.0;
            // SAFETY: Cancel one-shot timer on the live window.
            unsafe {
                let _ = KillTimer(Some(hwnd), timer_id);
            }
            match timer_id {
                TIMER_SETTLE => {
                    WindowState::begin_capture(&state);
                }
                TIMER_WATCHDOG => {
                    let mut st = state.borrow_mut();
                    if st.png_bytes.is_none() && st.error.is_none() {
                        st.error = Some("WebView2 capture timed out after 12s.".into());
                    }
                    drop(st);
                    // SAFETY: Force window shutdown on watchdog timeout.
                    unsafe {
                        let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
                    }
                }
                TIMER_AUTO_CLOSE => {
                    // SAFETY: Gracefully close popup window when `--auto-close-ms` elapses.
                    unsafe {
                        let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
                    }
                }
                _ => {}
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            state.borrow_mut().close_webview();
            // SAFETY: Destroy our window to trigger `WM_DESTROY` and exit loop.
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            state.borrow_mut().close_webview();
            // SAFETY: Signal message loop termination.
            unsafe {
                PostQuitMessage(0);
            }
            LRESULT(0)
        }
        // SAFETY: Delegate all remaining window messages to the OS default handler.
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

fn configure_webview(
    webview: &ICoreWebView2,
    state: &Rc<RefCell<WindowState>>,
    sandbox_html: &str,
) -> Result<(), String> {
    // SAFETY: `Settings()` returns the live settings object for this WebView2.
    let settings = unsafe { webview.Settings() }.map_err(|e| format!("Settings() failed: {e}"))?;
    // SAFETY: Disable DevTools, host objects, status bar, built-in error pages, and context menus.
    unsafe {
        let _ = settings.SetAreDevToolsEnabled(false);
        let _ = settings.SetAreDefaultContextMenusEnabled(false);
        let _ = settings.SetAreHostObjectsAllowed(false);
        let _ = settings.SetIsStatusBarEnabled(false);
        let _ = settings.SetIsBuiltInErrorPageEnabled(false);
        let _ = settings.SetIsScriptEnabled(true);
        let _ = settings.SetIsWebMessageEnabled(true);
        if let Ok(s2) = settings.cast::<ICoreWebView2Settings2>() {
            let _ = s2;
        }
    }

    // Intercept NavigationStarting: allow only the initial shell load, block all navigations & file://.
    let nav_state = state.clone();
    let nav_handler = NavigationStartingEventHandler::create(Box::new(move |_, args| {
        let Some(args) = args else {
            return Ok(());
        };
        let mut uri_ptr = PWSTR::null();
        // SAFETY: `args.Uri` populates a CoTaskMem-allocated PWSTR freed by `take_pwstr`.
        let hr = unsafe { args.Uri(&mut uri_ptr) };
        let uri = if hr.is_ok() && !uri_ptr.is_null() {
            take_pwstr(uri_ptr)
        } else {
            String::new()
        };
        let mut st = nav_state.borrow_mut();
        let allow = if st.initial_nav_allowed && is_allowed_initial_uri(&uri) {
            st.initial_nav_allowed = false;
            true
        } else {
            false
        };
        if !allow {
            // SAFETY: Cancel disallowed navigation inside the sandbox.
            unsafe {
                let _ = args.SetCancel(true);
            }
        }
        Ok(())
    }));
    let mut nav_token = 0i64;
    // Safety: Register NavigationStarting event handler on live WebView2.
    unsafe {
        webview
            .add_NavigationStarting(&nav_handler, &mut nav_token)
            .map_err(|e| format!("add_NavigationStarting failed: {e}"))?;
    }

    // Intercept FrameNavigationStarting: cancel any iframe navigation outside about:srcdoc / about:blank.
    let frame_nav_handler = NavigationStartingEventHandler::create(Box::new(move |_, args| {
        let Some(args) = args else {
            return Ok(());
        };
        let mut uri_ptr = PWSTR::null();
        // SAFETY: `args.Uri` populates a CoTaskMem-allocated PWSTR freed by `take_pwstr`.
        let hr = unsafe { args.Uri(&mut uri_ptr) };
        let uri = if hr.is_ok() && !uri_ptr.is_null() {
            take_pwstr(uri_ptr)
        } else {
            String::new()
        };
        if !is_allowed_frame_uri(&uri) {
            // SAFETY: Cancel disallowed iframe navigation inside the sandbox.
            unsafe {
                let _ = args.SetCancel(true);
            }
        }
        Ok(())
    }));
    let mut frame_nav_token = 0i64;
    // SAFETY: Register event handler on live WebView2.
    unsafe {
        webview
            .add_FrameNavigationStarting(&frame_nav_handler, &mut frame_nav_token)
            .map_err(|e| format!("add_FrameNavigationStarting failed: {e}"))?;
    }

    // Block all new window / popup requests.
    let nw_handler = NewWindowRequestedEventHandler::create(Box::new(move |_, args| {
        if let Some(args) = args {
            // SAFETY: Mark the new-window request as handled without opening a window.
            unsafe {
                let _ = args.SetHandled(true);
            }
        }
        Ok(())
    }));
    let mut nw_token = 0i64;
    // SAFETY: Register event handler on live WebView2.
    unsafe {
        webview
            .add_NewWindowRequested(&nw_handler, &mut nw_token)
            .map_err(|e| format!("add_NewWindowRequested failed: {e}"))?;
    }

    // Deny all permission requests (camera, mic, geolocation, notifications, etc.).
    let perm_handler = PermissionRequestedEventHandler::create(Box::new(move |_, args| {
        if let Some(args) = args {
            // SAFETY: Always deny requested permissions.
            unsafe {
                let _ = args.SetState(COREWEBVIEW2_PERMISSION_STATE_DENY);
            }
        }
        Ok(())
    }));
    let mut perm_token = 0i64;
    // SAFETY: Register event handler on live WebView2.
    unsafe {
        webview
            .add_PermissionRequested(&perm_handler, &mut perm_token)
            .map_err(|e| format!("add_PermissionRequested failed: {e}"))?;
    }

    // Strict WebMessageReceived whitelist: ready / copy / open_url only.
    let msg_state = state.clone();
    let msg_handler = WebMessageReceivedEventHandler::create(Box::new(move |_, args| {
        let Some(args) = args else {
            return Ok(());
        };
        let mut msg_ptr = PWSTR::null();
        // SAFETY: `WebMessageAsJson` returns a CoTaskMem-allocated JSON string freed by `take_pwstr`.
        let hr = unsafe { args.WebMessageAsJson(&mut msg_ptr) };
        if hr.is_err() || msg_ptr.is_null() {
            return Ok(());
        }
        let raw = take_pwstr(msg_ptr);
        let Some(action) = parse_web_message(&raw) else {
            return Ok(());
        };
        let allowed_hwnd = {
            let mut st_guard = msg_state.borrow_mut();
            let st = &mut *st_guard;
            let now = Instant::now();
            let mode = st.mode;
            let is_privileged_popup = matches!(mode, WorkerMode::Popup { .. })
                && matches!(action, WebAction::Copy(_) | WebAction::OpenUrl(_));
            let foreground_ok = !is_privileged_popup || is_popup_foreground(st.hwnd);
            let allowed = foreground_ok
                && should_allow_web_action(
                    mode,
                    &action,
                    now,
                    &mut st.last_copy_at,
                    &mut st.last_open_url_at,
                );
            if !allowed {
                None
            } else {
                if matches!(action, WebAction::Ready) {
                    st.schedule_capture();
                }
                Some(st.hwnd)
            }
        };
        let Some(hwnd) = allowed_hwnd else {
            return Ok(());
        };
        match action {
            WebAction::Ready => {}
            WebAction::Copy(text) => {
                copy_text_to_clipboard(hwnd, &text);
            }
            WebAction::OpenUrl(url) => {
                open_external_url(hwnd, &url);
            }
        }
        Ok(())
    }));
    let mut msg_token = 0i64;
    // SAFETY: Register event handler on live WebView2.
    unsafe {
        webview
            .add_WebMessageReceived(&msg_handler, &mut msg_token)
            .map_err(|e| format!("add_WebMessageReceived failed: {e}"))?;
    }

    // Fallback capture trigger if the inner script never sends `ready`.
    let done_state = state.clone();
    let done_handler = NavigationCompletedEventHandler::create(Box::new(move |_, _| {
        done_state.borrow_mut().schedule_capture();
        Ok(())
    }));
    let mut done_token = 0i64;
    // SAFETY: Register event handler on live WebView2.
    unsafe {
        webview
            .add_NavigationCompleted(&done_handler, &mut done_token)
            .map_err(|e| format!("add_NavigationCompleted failed: {e}"))?;
    }

    let wide_html = to_wide(sandbox_html);
    // SAFETY: `wide_html` is null-terminated UTF-16 containing our double-layer sandbox shell.
    unsafe {
        webview
            .NavigateToString(PCWSTR(wide_html.as_ptr()))
            .map_err(|e| format!("NavigateToString failed: {e}"))?;
    }
    Ok(())
}

fn create_host_window(
    mode: WorkerMode,
    payload: &WorkerPayload,
    holder_ptr: *mut StateHolder,
    bg_brush: HBRUSH,
) -> Result<(HWND, PCWSTR), String> {
    let class_name = match mode {
        WorkerMode::Capture => w!("OiiOWebView2CaptureClass"),
        WorkerMode::Popup { .. } => w!("OiiOWebView2PopupClass"),
    };
    // SAFETY: Get the current executable module handle for registering the window class.
    let hinstance: HINSTANCE = unsafe { GetModuleHandleW(None) }
        .map_err(|e| format!("GetModuleHandleW failed: {e}"))?
        .into();
    // SAFETY: Load the standard arrow cursor.
    let cursor = unsafe { LoadCursorW(None, windows::Win32::UI::WindowsAndMessaging::IDC_ARROW) }
        .unwrap_or_default();

    let wc = WNDCLASSW {
        lpfnWndProc: Some(wnd_proc),
        hInstance: hinstance,
        hCursor: cursor,
        hbrBackground: bg_brush,
        lpszClassName: class_name,
        ..Default::default()
    };
    // SAFETY: Register the window class with our valid `wnd_proc` and background brush.
    unsafe {
        let _ = RegisterClassW(&wc);
    }

    let hwnd = match mode {
        WorkerMode::Capture => {
            let w = payload.width.clamp(CAPTURE_MIN_W, CAPTURE_MAX_W) as i32;
            let h = payload.height.clamp(CAPTURE_MIN_H, CAPTURE_MAX_H) as i32;
            let mut rect = RECT {
                left: 0,
                top: 0,
                right: w,
                bottom: h,
            };
            // SAFETY: Adjust desired client rectangle for popup window styles.
            unsafe {
                let _ = AdjustWindowRectEx(&mut rect, WS_POPUP, false, WS_EX_TOOLWINDOW);
            }
            let title = w!("OiiO HTML Capture");
            // SAFETY: Create an offscreen tool window sized to the requested capture dimensions.
            unsafe {
                CreateWindowExW(
                    WS_EX_TOOLWINDOW,
                    class_name,
                    title,
                    WS_POPUP,
                    -32000,
                    -32000,
                    rect.right - rect.left,
                    rect.bottom - rect.top,
                    None,
                    None,
                    Some(hinstance),
                    Some(holder_ptr.cast()),
                )
            }
            .map_err(|e| format!("CreateWindowExW (capture) failed: {e}"))?
        }
        WorkerMode::Popup { .. } => {
            let mut work = RECT {
                left: 0,
                top: 0,
                right: 1280,
                bottom: 800,
            };
            // SAFETY: Query primary monitor work area to center the popup window.
            unsafe {
                let _ = SystemParametersInfoW(
                    SPI_GETWORKAREA,
                    0,
                    Some((&mut work as *mut RECT).cast()),
                    SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
                );
            }
            let work_w = (work.right - work.left).max(POPUP_MIN_W);
            let work_h = (work.bottom - work.top).max(POPUP_MIN_H);
            let w = (payload.width.clamp(POPUP_MIN_W as u32, 1600) as i32).min(work_w - 40).max(POPUP_MIN_W);
            let h = (payload.height.clamp(POPUP_MIN_H as u32, 1200) as i32).min(work_h - 40).max(POPUP_MIN_H);
            let x = work.left + (work_w - w) / 2;
            let y = work.top + (work_h - h) / 2;
            let title_wide = to_wide(&format_popup_title(&payload.title));
            // SAFETY: Create a centered resizable top-level popup window.
            unsafe {
                CreateWindowExW(
                    Default::default(),
                    class_name,
                    PCWSTR(title_wide.as_ptr()),
                    WS_OVERLAPPEDWINDOW,
                    x,
                    y,
                    w,
                    h,
                    None,
                    None,
                    Some(hinstance),
                    Some(holder_ptr.cast()),
                )
            }
            .map_err(|e| format!("CreateWindowExW (popup) failed: {e}"))?
        }
    };

    if matches!(mode, WorkerMode::Popup { .. }) {
        let dark_val: BOOL = BOOL::from(payload.dark);
        // SAFETY: Apply Windows 10/11 immersive dark/light title bar attribute matching theme.
        unsafe {
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_USE_IMMERSIVE_DARK_MODE,
                (&dark_val as *const BOOL).cast(),
                std::mem::size_of::<BOOL>() as u32,
            );
        }
    }

    Ok((hwnd, class_name))
}

fn run_worker(mode: WorkerMode) -> Result<(), String> {
    if !has_webview2_runtime() {
        return Err("Microsoft Edge WebView2 Runtime is not installed.".into());
    }
    let payload = read_payload_from_stdin()?;
    let sandbox_html = build_sandbox_html(&payload.html, &payload.css, payload.dark)?;

    // Create an ephemeral userDataFolder deleted automatically when dropped.
    let user_data_dir = tempfile::Builder::new()
        .prefix("oiio-wv2-")
        .tempdir()
        .map_err(|e| format!("Failed to create temporary WebView2 profile dir: {e}"))?;

    // SAFETY: Enable PerMonitorV2 DPI awareness before creating windows; ignore if already set.
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
    // SAFETY: WebView2 requires STA COM on the UI thread.
    let com_hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
    let need_co_uninit = com_hr.is_ok();

    let color: COLORREF = if payload.dark {
        COLORREF(0x0018_1311) // #111318 in BGR
    } else {
        COLORREF(0x00FF_FFFF)
    };
    // SAFETY: Create a solid GDI background brush deleted before returning.
    let bg_brush = unsafe { CreateSolidBrush(color) };

    let state = Rc::new(RefCell::new(WindowState {
        mode,
        hwnd: HWND::default(),
        controller: None,
        webview: None,
        initial_nav_allowed: true,
        capture_started: false,
        capture_scheduled: false,
        error: None,
        png_bytes: None,
        last_copy_at: None,
        last_open_url_at: None,
    }));
    let holder = Box::new(StateHolder(state.clone()));
    let holder_ptr = Box::into_raw(holder);

    let result = (|| -> Result<(), String> {
        // SAFETY: `holder_ptr` stays valid until after the message loop ends and window is destroyed.
        let (hwnd, _class_name) = create_host_window(mode, &payload, holder_ptr, bg_brush)?;
        state.borrow_mut().hwnd = hwnd;

        match mode {
            WorkerMode::Capture => {
                // SAFETY: Hard watchdog ensures the capture worker exits within 12s.
                unsafe {
                    SetTimer(Some(hwnd), TIMER_WATCHDOG, CAPTURE_WATCHDOG_MS, None);
                }
                // Offscreen capture windows still need to be shown (Wait: placed at -32000,-32000)
                // so WebView2 renders frames reliably.
                // SAFETY: Show offscreen tool window without activating focus.
                unsafe {
                    let _ = ShowWindow(hwnd, windows::Win32::UI::WindowsAndMessaging::SW_SHOWNOACTIVATE);
                }
            }
            WorkerMode::Popup { auto_close_ms } => {
                if let Some(ms) = auto_close_ms {
                    // SAFETY: Schedule automatic close timer for headless smoke tests.
                    unsafe {
                        SetTimer(Some(hwnd), TIMER_AUTO_CLOSE, ms as u32, None);
                    }
                }
                // SAFETY: Show and focus the interactive popup window.
                unsafe {
                    let _ = ShowWindow(hwnd, SW_SHOW);
                    let _ = SetForegroundWindow(hwnd);
                }
            }
        }

        let user_data_wide = to_wide(&user_data_dir.path().to_string_lossy());
        let env_state = state.clone();
        let html_for_cb = sandbox_html.clone();
        let env_handler = CreateCoreWebView2EnvironmentCompletedHandler::create(Box::new(
            move |hr, env: Option<ICoreWebView2Environment>| {
                let fail = |st: &Rc<RefCell<WindowState>>, msg: String| {
                    st.borrow_mut().error = Some(msg);
                    let hwnd = st.borrow().hwnd;
                    // SAFETY: Close window to abort worker cleanly.
                    unsafe {
                        let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
                    }
                };
                if let Err(e) = hr {
                    fail(&env_state, format!("CreateCoreWebView2Environment failed: {e}"));
                    return Ok(());
                }
                let Some(env) = env else {
                    fail(&env_state, "WebView2 environment was null.".into());
                    return Ok(());
                };
                let hwnd = env_state.borrow().hwnd;
                let ctrl_state = env_state.clone();
                let html_inner = html_for_cb.clone();
                let ctrl_handler =
                    CreateCoreWebView2ControllerCompletedHandler::create(Box::new(
                        move |hr, controller: Option<ICoreWebView2Controller>| {
                            if let Err(e) = hr {
                                ctrl_state.borrow_mut().error =
                                    Some(format!("CreateCoreWebView2Controller failed: {e}"));
                                let hwnd = ctrl_state.borrow().hwnd;
                                // SAFETY: Close window on controller creation failure.
                                unsafe {
                                    let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
                                }
                                return Ok(());
                            }
                            let Some(controller) = controller else {
                                ctrl_state.borrow_mut().error =
                                    Some("WebView2 controller was null.".into());
                                let hwnd = ctrl_state.borrow().hwnd;
                                // SAFETY: Close window on null controller.
                                unsafe {
                                    let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
                                }
                                return Ok(());
                            };
                            // SAFETY: Acquire the inner `ICoreWebView2` from the live controller.
                            let webview = match unsafe { controller.CoreWebView2() } {
                                Ok(wv) => wv,
                                Err(e) => {
                                    ctrl_state.borrow_mut().error =
                                        Some(format!("CoreWebView2() failed: {e}"));
                                    let hwnd = ctrl_state.borrow().hwnd;
                                    // SAFETY: Close window on CoreWebView2 error.
                                    unsafe {
                                        let _ = PostMessageW(
                                            Some(hwnd),
                                            WM_CLOSE,
                                            WPARAM(0),
                                            LPARAM(0),
                                        );
                                    }
                                    return Ok(());
                                }
                            };
                            {
                                let mut st = ctrl_state.borrow_mut();
                                st.controller = Some(controller);
                                st.webview = Some(webview.clone());
                                st.sync_bounds();
                            }
                            if let Err(err) = configure_webview(&webview, &ctrl_state, &html_inner)
                            {
                                ctrl_state.borrow_mut().error = Some(err);
                                let hwnd = ctrl_state.borrow().hwnd;
                                // SAFETY: Close window on sandbox configuration failure.
                                unsafe {
                                    let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
                                }
                            }
                            Ok(())
                        },
                    ));
                // SAFETY: `env`, `hwnd`, and `ctrl_handler` are live on the UI thread.
                if let Err(e) = unsafe { env.CreateCoreWebView2Controller(hwnd, &ctrl_handler) } {
                    fail(&env_state, format!("CreateCoreWebView2Controller call failed: {e}"));
                }
                Ok(())
            },
        ));

        // SAFETY: Create WebView2 environment using the ephemeral `user_data_dir`.
        unsafe {
            CreateCoreWebView2EnvironmentWithOptions(
                PCWSTR::null(),
                PCWSTR(user_data_wide.as_ptr()),
                None,
                &env_handler,
            )
            .map_err(|e| format!("CreateCoreWebView2EnvironmentWithOptions failed: {e}"))?;
        }

        // Standard Win32 UI message loop.
        let mut msg = MSG::default();
        // SAFETY: Pump messages until `PostQuitMessage` is called from `WM_DESTROY`.
        while unsafe { GetMessageW(&mut msg, None, 0, 0) }.0 > 0 {
            // SAFETY: Translate and dispatch queued Win32 messages.
            unsafe {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }

        // Ensure controller is fully released before deleting the temporary profile directory.
        state.borrow_mut().close_webview();

        let st = state.borrow();
        if let Some(err) = &st.error {
            return Err(err.clone());
        }
        if matches!(mode, WorkerMode::Capture) {
            let png = st
                .png_bytes
                .as_ref()
                .ok_or_else(|| "No PNG bytes captured before exit.".to_owned())?;
            let mut stdout = std::io::stdout().lock();
            stdout
                .write_all(png)
                .map_err(|e| format!("Failed to write PNG to stdout: {e}"))?;
            stdout
                .flush()
                .map_err(|e| format!("Failed to flush stdout: {e}"))?;
        }
        Ok(())
    })();

    // SAFETY: The window is destroyed and no more `wnd_proc` calls can access `holder_ptr`.
    unsafe {
        drop(Box::from_raw(holder_ptr));
    }
    if !bg_brush.0.is_null() {
        // SAFETY: Delete the GDI brush created for this window class.
        unsafe {
            let _ = DeleteObject(bg_brush.into());
        }
    }
    // Give WebView2 child processes a brief moment to release file handles inside `user_data_dir`.
    let user_data_path = user_data_dir.path().to_path_buf();
    drop(user_data_dir);
    for _ in 0..20 {
        if !user_data_path.exists() {
            break;
        }
        if std::fs::remove_dir_all(&user_data_path).is_ok() {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    if need_co_uninit {
        // SAFETY: Balance `CoInitializeEx` on this thread.
        unsafe {
            CoUninitialize();
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runtime_probe_detects_webview2_on_windows() {
        assert!(
            has_webview2_runtime(),
            "Expected Microsoft Edge WebView2 Runtime to be installed on Windows"
        );
    }

    #[test]
    fn parses_capture_and_popup_worker_args() {
        assert_eq!(parse_worker_args(&[]), None);
        assert_eq!(
            parse_worker_args(&["--html-capture".into()]),
            Some(WorkerMode::Capture)
        );
        assert_eq!(
            parse_worker_args(&[
                "--html-popup".into(),
                "--auto-close-ms".into(),
                "1200".into()
            ]),
            Some(WorkerMode::Popup {
                auto_close_ms: Some(1200)
            })
        );
    }

    #[test]
    fn sandbox_envelope_enforces_csp_and_jcode_bridge() {
        let doc = build_sandbox_html("<p>Hello</p>", "body{color:red}", true).unwrap();
        assert!(doc.contains(OUTER_CSP));
        assert!(doc.contains("sandbox=\"allow-scripts\""));
        assert!(doc.contains("referrerpolicy=\"no-referrer\""));
        assert!(doc.contains("window.chrome.webview"));
        assert!(doc.contains("copyToClipboard"));
        assert!(doc.contains("openURL"));
        assert!(doc.contains("#111318"));
        assert!(doc.contains("&lt;p&gt;Hello&lt;/p&gt;"));
    }

    #[test]
    fn sandbox_rejects_oversized_html_or_css() {
        assert!(build_sandbox_html(&"a".repeat(MAX_HTML_BYTES + 1), "", true).is_err());
        assert!(build_sandbox_html("<p>ok</p>", &"a".repeat(MAX_CSS_BYTES + 1), true).is_err());
    }

    #[test]
    fn web_message_whitelist_allows_only_safe_actions() {
        assert_eq!(parse_web_message(r#"{"type":"ready"}"#), Some(WebAction::Ready));
        assert_eq!(
            parse_web_message(r#"{"type":"copy","text":"hi"}"#),
            Some(WebAction::Copy("hi".into()))
        );
        assert_eq!(
            parse_web_message(r#"{"type":"open_url","url":"https://example.com"}"#),
            Some(WebAction::OpenUrl("https://example.com".into()))
        );
        assert_eq!(
            parse_web_message(r#"{"type":"open_url","url":"javascript:alert(1)"}"#),
            None
        );
        assert_eq!(
            parse_web_message(r#"{"type":"open_url","url":"file:///C:/Windows/win.ini"}"#),
            None
        );
        assert_eq!(
            parse_web_message(r#"{"type":"open_url","url":"https://evil.com/\r\nfoo"}"#),
            None
        );
        assert_eq!(
            parse_web_message(r#"{"type":"exec","cmd":"calc.exe"}"#),
            None
        );
    }

    #[test]
    fn popup_title_uses_bilingual_fallback() {
        assert_eq!(format_popup_title(""), "OiiO 交互网页预览");
        assert_eq!(format_popup_title("Dashboard"), "Dashboard · OiiO 交互预览");
    }

    #[test]
    fn sandbox_bridge_checks_user_activation() {
        let doc = build_sandbox_html("<p>Hello</p>", "", true).unwrap();
        // Inner srcdoc bridge check.
        assert!(doc.contains("navigator.userActivation&amp;&amp;navigator.userActivation.isActive"));
        // Outer trusted bridge check (outside the escaped srcdoc attribute).
        let outer_bridge = doc
            .split("</iframe>")
            .nth(1)
            .expect("missing outer bridge script after iframe");
        assert!(
            outer_bridge.contains("e.source!==f.contentWindow"),
            "outer bridge must verify message source matches iframe contentWindow"
        );
        assert!(
            outer_bridge.contains("navigator.userActivation&&navigator.userActivation.isActive"),
            "outer bridge must enforce userActivation before forwarding copy/open_url"
        );
    }

    #[test]
    fn frame_navigation_filter_allows_only_about_blank_and_srcdoc() {
        assert!(is_allowed_frame_uri(""));
        assert!(is_allowed_frame_uri("about:blank"));
        assert!(is_allowed_frame_uri("about:srcdoc"));
        assert!(!is_allowed_frame_uri("https://example.com"));
        assert!(!is_allowed_frame_uri("http://127.0.0.1:8080"));
        assert!(!is_allowed_frame_uri("file:///C:/Windows/win.ini"));
        assert!(!is_allowed_frame_uri("data:text/html,<script>alert(1)</script>"));
    }

    #[test]
    fn capture_mode_drops_copy_and_open_url_and_popup_rate_limits() {
        let t0 = Instant::now();
        let mut last_copy = None;
        let mut last_open = None;

        // Capture mode must only allow Ready.
        assert!(should_allow_web_action(
            WorkerMode::Capture,
            &WebAction::Ready,
            t0,
            &mut last_copy,
            &mut last_open
        ));
        assert!(!should_allow_web_action(
            WorkerMode::Capture,
            &WebAction::Copy("hi".into()),
            t0,
            &mut last_copy,
            &mut last_open
        ));
        assert!(!should_allow_web_action(
            WorkerMode::Capture,
            &WebAction::OpenUrl("https://example.com".into()),
            t0,
            &mut last_copy,
            &mut last_open
        ));

        // Popup mode rate limits Copy (300ms) and OpenUrl (1000ms).
        let popup = WorkerMode::Popup { auto_close_ms: None };
        assert!(should_allow_web_action(
            popup,
            &WebAction::Copy("a".into()),
            t0,
            &mut last_copy,
            &mut last_open
        ));
        assert!(!should_allow_web_action(
            popup,
            &WebAction::Copy("b".into()),
            t0 + Duration::from_millis(100),
            &mut last_copy,
            &mut last_open
        ));
        assert!(should_allow_web_action(
            popup,
            &WebAction::Copy("c".into()),
            t0 + COPY_MIN_INTERVAL,
            &mut last_copy,
            &mut last_open
        ));

        assert!(should_allow_web_action(
            popup,
            &WebAction::OpenUrl("https://example.com".into()),
            t0,
            &mut last_copy,
            &mut last_open
        ));
        assert!(!should_allow_web_action(
            popup,
            &WebAction::OpenUrl("https://example.org".into()),
            t0 + Duration::from_millis(500),
            &mut last_copy,
            &mut last_open
        ));
        assert!(should_allow_web_action(
            popup,
            &WebAction::OpenUrl("https://example.org".into()),
            t0 + OPEN_URL_MIN_INTERVAL,
            &mut last_copy,
            &mut last_open
        ));
    }
}
