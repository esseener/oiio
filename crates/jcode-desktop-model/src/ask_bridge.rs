//! Pure-Rust local authenticated IPC bridge and stdio MCP server for `oiio-ask`.
//!
//! The desktop UI runs [`AskBridgeServer`] bound to `127.0.0.1:0` and advertises
//! `{ pid, port, token, started_at }` in `<home_dir>/ask-bridge.json`.
//! The stdio MCP server (`oiio-ask`) reads that endpoint file on every tool call
//! so it automatically reconnects after UI restarts or hot reloads.

use std::collections::hash_map::RandomState;
use std::fs;
use std::hash::{BuildHasher, Hasher};
use std::io::{self, BufRead, BufReader, ErrorKind, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::platform_dirs;

const BRIDGE_FILE_NAME: &str = "ask-bridge.json";
const MAX_LINE_BYTES: usize = 512 * 1024;
const ACCEPT_POLL_INTERVAL: Duration = Duration::from_millis(20);
const CLIENT_PROBE_INTERVAL: Duration = Duration::from_millis(50);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);

const DEFAULT_PROTOCOL_VERSION: &str = "2024-11-05";
const DEFAULT_TITLE: &str = "需要你确认";
const DEFAULT_TIMEOUT_SECONDS: u64 = 300;
const MIN_TIMEOUT_SECONDS: u64 = 10;
const MAX_TIMEOUT_SECONDS: u64 = 1800;

fn default_allow_custom() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AskOption {
    pub label: String,
    #[serde(default)]
    pub description: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AskQuestion {
    pub id: String,
    pub question: String,
    #[serde(default)]
    pub options: Vec<AskOption>,
    #[serde(default)]
    pub multi_select: bool,
    #[serde(default = "default_allow_custom")]
    pub allow_custom: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AskUserRequest {
    pub title: String,
    pub questions: Vec<AskQuestion>,
    pub timeout_seconds: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AskAnswer {
    pub id: String,
    pub question: String,
    #[serde(default)]
    pub selected: Vec<String>,
    #[serde(default)]
    pub custom_text: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AskStatus {
    Submitted,
    Cancelled,
    Timeout,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AskUserResult {
    pub status: AskStatus,
    #[serde(default)]
    pub answers: Vec<AskAnswer>,
    #[serde(default)]
    pub meta: serde_json::Value,
}

impl AskUserResult {
    fn error_result(message: impl Into<String>) -> Self {
        Self {
            status: AskStatus::Cancelled,
            answers: Vec::new(),
            meta: json!({
                "error": message.into(),
                "bridge_available": false,
            }),
        }
    }
}

pub struct ReplyHandle {
    tx: mpsc::SyncSender<AskUserResult>,
}

impl ReplyHandle {
    pub fn send(self, res: AskUserResult) -> bool {
        self.tx.send(res).is_ok()
    }
}

pub enum BridgeEvent {
    Opened {
        request_id: u64,
        request: AskUserRequest,
        deadline: Instant,
        reply: ReplyHandle,
    },
    Cancelled {
        request_id: u64,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct BridgeEndpoint {
    pid: u32,
    port: u16,
    token: String,
    started_at: u64,
}

#[derive(Debug, Serialize, Deserialize)]
struct BridgeWireRequest {
    token: String,
    request: AskUserRequest,
}

pub struct AskBridgeServer {
    home_dir: PathBuf,
    port: u16,
    shutdown: Arc<AtomicBool>,
    accept_thread: Option<JoinHandle<()>>,
}

impl AskBridgeServer {
    pub fn start(
        on_event: impl Fn(BridgeEvent) + Send + Sync + 'static,
    ) -> io::Result<Self> {
        let home_dir = platform_dirs::jcode_home().ok_or_else(|| {
            io::Error::new(
                ErrorKind::NotFound,
                "could not resolve OiiO home directory",
            )
        })?;
        Self::start_in(&home_dir, on_event)
    }

    pub fn start_in(
        home_dir: &Path,
        on_event: impl Fn(BridgeEvent) + Send + Sync + 'static,
    ) -> io::Result<Self> {
        fs::create_dir_all(home_dir)?;

        let listener = TcpListener::bind(("127.0.0.1", 0))?;
        let port = listener.local_addr()?.port();
        listener.set_nonblocking(true)?;

        let token = generate_token();
        let started_at = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);

        let endpoint = BridgeEndpoint {
            pid: std::process::id(),
            port,
            token: token.clone(),
            started_at,
        };
        write_endpoint(home_dir, &endpoint)?;

        let shutdown = Arc::new(AtomicBool::new(false));
        let shutdown_thread = Arc::clone(&shutdown);
        let on_event = Arc::new(on_event);
        let next_id = Arc::new(AtomicU64::new(0));
        let expected_token = Arc::new(token);

        let accept_thread = thread::Builder::new()
            .name("oiio-ask-bridge-accept".to_string())
            .spawn(move || {
                accept_loop(listener, shutdown_thread, expected_token, next_id, on_event);
            })?;

        Ok(Self {
            home_dir: home_dir.to_path_buf(),
            port,
            shutdown,
            accept_thread: Some(accept_thread),
        })
    }

    pub fn port(&self) -> u16 {
        self.port
    }
}

impl Drop for AskBridgeServer {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        if let Some(handle) = self.accept_thread.take() {
            let _ = handle.join();
        }
        remove_endpoint_if_port_matches(&self.home_dir, self.port);
    }
}

fn endpoint_path(home_dir: &Path) -> PathBuf {
    home_dir.join(BRIDGE_FILE_NAME)
}

fn write_endpoint(home_dir: &Path, endpoint: &BridgeEndpoint) -> io::Result<()> {
    let target = endpoint_path(home_dir);
    let data = serde_json::to_vec_pretty(endpoint)
        .map_err(|err| io::Error::new(ErrorKind::InvalidData, err))?;

    let mut tmp = tempfile::NamedTempFile::new_in(home_dir)?;
    tmp.write_all(&data)?;
    tmp.flush()?;
    tmp.as_file().sync_all().ok();

    match tmp.persist(&target) {
        Ok(_) => Ok(()),
        Err(persist_err) => {
            // Fallback for filesystems where replacing an existing file fails.
            let _ = fs::remove_file(&target);
            persist_err
                .file
                .persist(&target)
                .map(|_| ())
                .map_err(|err| err.error)
        }
    }
}

fn read_endpoint(home_dir: &Path) -> io::Result<BridgeEndpoint> {
    let path = endpoint_path(home_dir);
    let raw = fs::read_to_string(&path)?;
    serde_json::from_str(&raw).map_err(|err| io::Error::new(ErrorKind::InvalidData, err))
}

fn remove_endpoint_if_port_matches(home_dir: &Path, port: u16) {
    let path = endpoint_path(home_dir);
    if let Ok(endpoint) = read_endpoint(home_dir) {
        if endpoint.port == port {
            let _ = fs::remove_file(path);
        }
    }
}

#[cfg(windows)]
#[allow(unsafe_code)]
fn windows_csprng_fill(bytes: &mut [u8]) -> bool {
    const BCRYPT_USE_SYSTEM_PREFERRED_RNG: u32 = 0x0000_0002;
    #[link(name = "bcrypt")]
    unsafe extern "system" {
        fn BCryptGenRandom(
            h_algorithm: *mut core::ffi::c_void,
            pb_buffer: *mut u8,
            cb_buffer: u32,
            dw_flags: u32,
        ) -> i32;
    }
    let Ok(len) = u32::try_from(bytes.len()) else {
        return false;
    };
    // SAFETY: `h_algorithm` is null with `BCRYPT_USE_SYSTEM_PREFERRED_RNG`,
    // `bytes` is a valid mutable slice of exact length `len`.
    let status = unsafe {
        BCryptGenRandom(
            core::ptr::null_mut(),
            bytes.as_mut_ptr(),
            len,
            BCRYPT_USE_SYSTEM_PREFERRED_RNG,
        )
    };
    status == 0
}

fn generate_token() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let mut bytes = [0u8; 32];

    #[cfg(unix)]
    let filled_from_os = fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut bytes))
        .is_ok();
    #[cfg(windows)]
    let filled_from_os = windows_csprng_fill(&mut bytes);
    #[cfg(not(any(unix, windows)))]
    let filled_from_os = false;

    let now_nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let pid = std::process::id() as u64;
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let addr = (&bytes as *const [u8; 32] as usize) as u64;

    if !filled_from_os {
        for (i, chunk) in bytes.chunks_exact_mut(8).enumerate() {
            let mut hasher = RandomState::new().build_hasher();
            hasher.write_u64(pid);
            hasher.write_u128(now_nanos);
            hasher.write_u64(seq);
            hasher.write_u64(addr.wrapping_add(i as u64));
            hasher.write_usize(i);
            chunk.copy_from_slice(&hasher.finish().to_le_bytes());
        }
    } else {
        // Mix in per-call entropy as well.
        let mut hasher = RandomState::new().build_hasher();
        hasher.write_u64(pid);
        hasher.write_u128(now_nanos);
        hasher.write_u64(seq);
        let mix = hasher.finish().to_le_bytes();
        for (b, m) in bytes[..8].iter_mut().zip(mix.iter()) {
            *b ^= *m;
        }
    }

    let mut hex = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{b:02x}");
    }
    hex
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let max_len = a.len().max(b.len());
    let mut diff = a.len() ^ b.len();
    for i in 0..max_len {
        let ab = a.get(i).copied().unwrap_or(0);
        let bb = b.get(i).copied().unwrap_or(0);
        diff |= usize::from(ab ^ bb);
    }
    diff == 0
}

fn accept_loop(
    listener: TcpListener,
    shutdown: Arc<AtomicBool>,
    expected_token: Arc<String>,
    next_id: Arc<AtomicU64>,
    on_event: Arc<dyn Fn(BridgeEvent) + Send + Sync>,
) {
    while !shutdown.load(Ordering::SeqCst) {
        match listener.accept() {
            Ok((stream, _peer)) => {
                let expected_token = Arc::clone(&expected_token);
                let next_id = Arc::clone(&next_id);
                let on_event = Arc::clone(&on_event);
                let _ = thread::Builder::new()
                    .name("oiio-ask-bridge-conn".to_string())
                    .spawn(move || {
                        handle_client(stream, &expected_token, &next_id, on_event.as_ref());
                    });
            }
            Err(err) if err.kind() == ErrorKind::WouldBlock => {
                thread::sleep(ACCEPT_POLL_INTERVAL);
            }
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(_) => {
                thread::sleep(ACCEPT_POLL_INTERVAL);
            }
        }
    }
}

fn read_line_limited(reader: &mut impl BufRead, max_bytes: usize) -> io::Result<Option<Vec<u8>>> {
    let mut buf = Vec::new();
    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            if buf.is_empty() {
                return Ok(None);
            }
            return Ok(Some(buf));
        }

        if let Some(pos) = available.iter().position(|&b| b == b'\n') {
            let take = pos + 1;
            if buf.len() + take > max_bytes {
                return Err(io::Error::new(
                    ErrorKind::InvalidData,
                    "message line exceeds maximum allowed size",
                ));
            }
            buf.extend_from_slice(&available[..take]);
            reader.consume(take);
            return Ok(Some(buf));
        }

        let len = available.len();
        if buf.len() + len > max_bytes {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                "message line exceeds maximum allowed size",
            ));
        }
        buf.extend_from_slice(available);
        reader.consume(len);
    }
}

fn write_json_line(stream: &mut TcpStream, value: &impl Serialize) -> io::Result<()> {
    let mut bytes = serde_json::to_vec(value)
        .map_err(|err| io::Error::new(ErrorKind::InvalidData, err))?;
    bytes.push(b'\n');
    stream.write_all(&bytes)?;
    stream.flush()
}

fn handle_client(
    mut stream: TcpStream,
    expected_token: &str,
    next_id: &AtomicU64,
    on_event: &(dyn Fn(BridgeEvent) + Send + Sync),
) {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));

    let read_stream = match stream.try_clone() {
        Ok(s) => s,
        Err(_) => return,
    };
    let mut reader = BufReader::new(read_stream);

    let line = match read_line_limited(&mut reader, MAX_LINE_BYTES) {
        Ok(Some(bytes)) => bytes,
        _ => return,
    };

    let mut wire_req: BridgeWireRequest = match serde_json::from_slice(&line) {
        Ok(req) => req,
        Err(err) => {
            let _ = write_json_line(
                &mut stream,
                &AskUserResult::error_result(format!("invalid request payload: {err}")),
            );
            let _ = stream.shutdown(Shutdown::Both);
            return;
        }
    };

    if !constant_time_eq(wire_req.token.as_bytes(), expected_token.as_bytes()) {
        let _ = write_json_line(
            &mut stream,
            &AskUserResult::error_result("invalid bridge token"),
        );
        let _ = stream.shutdown(Shutdown::Both);
        return;
    }

    let request_id = next_id.fetch_add(1, Ordering::Relaxed) + 1;
    // Clamp untrusted wire timeouts so 0 never expires instantly and huge values
    // (such as u64::MAX) cannot overflow Instant::checked_add. Lower bound is 1s
    // (matching direct TCP timeout tests); MCP callers enforce MIN_TIMEOUT_SECONDS.
    let timeout_seconds = wire_req
        .request
        .timeout_seconds
        .clamp(1, MAX_TIMEOUT_SECONDS);
    wire_req.request.timeout_seconds = timeout_seconds;
    let now = Instant::now();
    let deadline = now
        .checked_add(Duration::from_secs(timeout_seconds))
        .unwrap_or_else(|| now + Duration::from_secs(MAX_TIMEOUT_SECONDS));
    let (tx, rx) = mpsc::sync_channel::<AskUserResult>(1);

    on_event(BridgeEvent::Opened {
        request_id,
        request: wire_req.request,
        deadline,
        reply: ReplyHandle { tx },
    });

    // Switch to a short read timeout so we can notice client disconnects promptly.
    let probe_stream = reader.get_mut();
    let _ = probe_stream.set_read_timeout(Some(CLIENT_PROBE_INTERVAL));
    let mut probe_buf = [0u8; 1];

    loop {
        match rx.try_recv() {
            Ok(res) => {
                let _ = write_json_line(&mut stream, &res);
                let _ = stream.shutdown(Shutdown::Both);
                return;
            }
            Err(mpsc::TryRecvError::Disconnected) => {
                let res = AskUserResult {
                    status: AskStatus::Cancelled,
                    answers: Vec::new(),
                    meta: json!({}),
                };
                let _ = write_json_line(&mut stream, &res);
                let _ = stream.shutdown(Shutdown::Both);
                return;
            }
            Err(mpsc::TryRecvError::Empty) => {}
        }

        if Instant::now() >= deadline {
            on_event(BridgeEvent::Cancelled { request_id });
            let res = AskUserResult {
                status: AskStatus::Timeout,
                answers: Vec::new(),
                meta: json!({}),
            };
            let _ = write_json_line(&mut stream, &res);
            let _ = stream.shutdown(Shutdown::Both);
            return;
        }

        // Wait up to CLIENT_PROBE_INTERVAL while also detecting peer disconnect.
        match probe_stream.read(&mut probe_buf) {
            Ok(0) => {
                on_event(BridgeEvent::Cancelled { request_id });
                return;
            }
            Ok(_) => {
                // Unexpected extra client bytes; ignore and continue waiting.
            }
            Err(err)
                if matches!(
                    err.kind(),
                    ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted
                ) => {}
            Err(_) => {
                on_event(BridgeEvent::Cancelled { request_id });
                return;
            }
        }
    }
}

pub fn request_via_bridge_in(home_dir: &Path, req: &AskUserRequest) -> AskUserResult {
    let endpoint = match read_endpoint(home_dir) {
        Ok(ep) => ep,
        Err(err) => {
            return AskUserResult::error_result(format!(
                "failed to read ask bridge endpoint: {err}"
            ));
        }
    };

    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], endpoint.port));
    let mut stream = match TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT) {
        Ok(s) => s,
        Err(err) => {
            return AskUserResult::error_result(format!(
                "failed to connect to ask bridge on port {}: {err}",
                endpoint.port
            ));
        }
    };

    let _ = stream.set_nodelay(true);
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
    let read_timeout = Duration::from_secs(req.timeout_seconds.saturating_add(5));
    let _ = stream.set_read_timeout(Some(read_timeout));

    let wire_req = BridgeWireRequest {
        token: endpoint.token,
        request: req.clone(),
    };
    if let Err(err) = write_json_line(&mut stream, &wire_req) {
        return AskUserResult::error_result(format!("failed to send request to ask bridge: {err}"));
    }

    let mut reader = BufReader::new(stream);
    let line = match read_line_limited(&mut reader, MAX_LINE_BYTES) {
        Ok(Some(bytes)) => bytes,
        Ok(None) => {
            return AskUserResult::error_result("ask bridge closed connection before replying");
        }
        Err(err) => {
            return AskUserResult::error_result(format!("failed to read ask bridge response: {err}"));
        }
    };

    match serde_json::from_slice::<AskUserResult>(&line) {
        Ok(res) => res,
        Err(err) => {
            AskUserResult::error_result(format!("invalid ask bridge response JSON: {err}"))
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FrameMode {
    Ndjson,
    ContentLength,
}

fn read_mcp_frame(reader: &mut impl BufRead) -> io::Result<Option<(FrameMode, String)>> {
    loop {
        let Some(raw) = read_line_limited(reader, MAX_LINE_BYTES)? else {
            return Ok(None);
        };
        let line = String::from_utf8(raw)
            .map_err(|err| io::Error::new(ErrorKind::InvalidData, err))?;
        let trimmed = line.trim_end_matches(&['\r', '\n'][..]);
        if trimmed.is_empty() {
            continue;
        }

        if let Some(len) = parse_content_length_header(trimmed) {
            let mut content_length = len?;
            // Consume remaining headers until the blank line.
            loop {
                let Some(header_raw) = read_line_limited(reader, MAX_LINE_BYTES)? else {
                    return Err(io::Error::new(
                        ErrorKind::UnexpectedEof,
                        "unexpected EOF while reading MCP headers",
                    ));
                };
                let header = String::from_utf8(header_raw)
                    .map_err(|err| io::Error::new(ErrorKind::InvalidData, err))?;
                let header_trimmed = header.trim_end_matches(&['\r', '\n'][..]);
                if header_trimmed.is_empty() {
                    break;
                }
                if let Some(next_len) = parse_content_length_header(header_trimmed) {
                    content_length = next_len?;
                }
            }

            if content_length > MAX_LINE_BYTES {
                return Err(io::Error::new(
                    ErrorKind::InvalidData,
                    "Content-Length exceeds maximum allowed size",
                ));
            }
            let mut body = vec![0u8; content_length];
            reader.read_exact(&mut body)?;
            let body_str = String::from_utf8(body)
                .map_err(|err| io::Error::new(ErrorKind::InvalidData, err))?;
            return Ok(Some((FrameMode::ContentLength, body_str)));
        }

        return Ok(Some((FrameMode::Ndjson, trimmed.to_string())));
    }
}

fn parse_content_length_header(line: &str) -> Option<io::Result<usize>> {
    let (name, value) = line.split_once(':')?;
    if !name.trim().eq_ignore_ascii_case("content-length") {
        return None;
    }
    Some(value.trim().parse::<usize>().map_err(|err| {
        io::Error::new(
            ErrorKind::InvalidData,
            format!("invalid Content-Length header: {err}"),
        )
    }))
}

fn write_mcp_frame(writer: &mut impl Write, mode: FrameMode, payload: &Value) -> io::Result<()> {
    let bytes = serde_json::to_vec(payload)
        .map_err(|err| io::Error::new(ErrorKind::InvalidData, err))?;
    match mode {
        FrameMode::Ndjson => {
            writer.write_all(&bytes)?;
            writer.write_all(b"\n")?;
        }
        FrameMode::ContentLength => {
            write!(writer, "Content-Length: {}\r\n\r\n", bytes.len())?;
            writer.write_all(&bytes)?;
        }
    }
    writer.flush()
}

fn ask_user_tool_schema() -> Value {
    json!({
        "name": "ask_user",
        "description": "在 OiiO 输入框上方弹出问答卡片，向用户收集确认、单选、多选或自定义输入。",
        "inputSchema": {
            "type": "object",
            "required": ["questions"],
            "properties": {
                "title": {
                    "type": "string",
                    "description": "卡片标题，默认为「需要你确认」"
                },
                "questions": {
                    "type": "array",
                    "minItems": 1,
                    "items": {
                        "type": "object",
                        "required": ["question"],
                        "properties": {
                            "id": { "type": "string" },
                            "question": { "type": "string" },
                            "options": {
                                "type": "array",
                                "items": {
                                    "type": "object",
                                    "required": ["label"],
                                    "properties": {
                                        "label": { "type": "string" },
                                        "description": { "type": "string" }
                                    }
                                }
                            },
                            "multi_select": { "type": "boolean" },
                            "allow_custom": { "type": "boolean" }
                        }
                    }
                },
                "timeout_seconds": {
                    "type": "integer",
                    "minimum": MIN_TIMEOUT_SECONDS,
                    "maximum": MAX_TIMEOUT_SECONDS,
                    "default": DEFAULT_TIMEOUT_SECONDS
                }
            }
        }
    })
}

fn parse_ask_user_args(args: Option<&Value>) -> Result<AskUserRequest, String> {
    let obj = args
        .and_then(Value::as_object)
        .ok_or_else(|| "arguments must be an object".to_string())?;

    let title = obj
        .get("title")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_TITLE)
        .to_string();

    let raw_questions = obj
        .get("questions")
        .and_then(Value::as_array)
        .ok_or_else(|| "missing or invalid 'questions' array".to_string())?;
    if raw_questions.is_empty() {
        return Err("'questions' must contain at least one question".to_string());
    }

    let mut questions = Vec::with_capacity(raw_questions.len());
    for (idx, q) in raw_questions.iter().enumerate() {
        let q_obj = q
            .as_object()
            .ok_or_else(|| format!("questions[{idx}] must be an object"))?;

        let question_text = q_obj
            .get("question")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| format!("questions[{idx}].question must be a non-empty string"))?
            .to_string();

        let id = q_obj
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| format!("q{}", idx + 1));

        let multi_select = q_obj
            .get("multi_select")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        let allow_custom = q_obj
            .get("allow_custom")
            .and_then(Value::as_bool)
            .unwrap_or(true);

        let mut options = Vec::new();
        if let Some(raw_opts) = q_obj.get("options").and_then(Value::as_array) {
            for (opt_idx, opt) in raw_opts.iter().enumerate() {
                if let Some(label) = opt.as_str() {
                    let trimmed = label.trim();
                    if !trimmed.is_empty() {
                        options.push(AskOption {
                            label: trimmed.to_string(),
                            description: String::new(),
                        });
                    }
                } else if let Some(opt_obj) = opt.as_object() {
                    let label = opt_obj
                        .get("label")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .ok_or_else(|| {
                            format!(
                                "questions[{idx}].options[{opt_idx}].label must be a non-empty string"
                            )
                        })?
                        .to_string();
                    let description = opt_obj
                        .get("description")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    options.push(AskOption { label, description });
                } else {
                    return Err(format!(
                        "questions[{idx}].options[{opt_idx}] must be an object or string"
                    ));
                }
            }
        }

        questions.push(AskQuestion {
            id,
            question: question_text,
            options,
            multi_select,
            allow_custom,
        });
    }

    let timeout_seconds = obj
        .get("timeout_seconds")
        .and_then(Value::as_u64)
        .unwrap_or(DEFAULT_TIMEOUT_SECONDS)
        .clamp(MIN_TIMEOUT_SECONDS, MAX_TIMEOUT_SECONDS);

    Ok(AskUserRequest {
        title,
        questions,
        timeout_seconds,
        session_id: None,
        cwd: None,
    })
}

fn non_empty_trimmed(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

fn extract_routing_field(params: Option<&Value>, key: &str) -> Option<String> {
    let p = params?;
    non_empty_trimmed(
        p.get("_meta")
            .and_then(|m| m.get(key))
            .and_then(Value::as_str),
    )
    .or_else(|| non_empty_trimmed(p.get(key).and_then(Value::as_str)))
    .or_else(|| {
        non_empty_trimmed(
            p.get("arguments")
                .and_then(|a| a.get(key))
                .and_then(Value::as_str),
        )
    })
}

fn populate_request_routing_metadata(req: &mut AskUserRequest, params: Option<&Value>) {
    if req.session_id.is_none() {
        req.session_id = extract_routing_field(params, "session_id")
            .or_else(|| non_empty_trimmed(std::env::var("JCODE_SESSION_ID").ok().as_deref()));
    }
    if req.cwd.is_none() {
        req.cwd = extract_routing_field(params, "cwd").or_else(|| {
            std::env::current_dir()
                .ok()
                .and_then(|p| non_empty_trimmed(p.to_str()))
        });
    }
}

fn jsonrpc_ok(id: Value, result: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result,
    })
}

fn jsonrpc_error(id: Value, code: i64, message: impl Into<String>) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message.into(),
        },
    })
}

fn tool_error_result(message: impl Into<String>) -> Value {
    json!({
        "content": [{ "type": "text", "text": message.into() }],
        "isError": true,
    })
}

fn handle_jsonrpc_message(home_dir: &Path, msg: &Value) -> Option<Value> {
    let method = msg.get("method").and_then(Value::as_str)?;
    if method.starts_with("notifications/") {
        return None;
    }

    let id = msg.get("id").cloned()?;
    let params = msg.get("params");

    let response = match method {
        "initialize" => {
            let protocol_version = params
                .and_then(|p| p.get("protocolVersion"))
                .and_then(Value::as_str)
                .unwrap_or(DEFAULT_PROTOCOL_VERSION);
            jsonrpc_ok(
                id,
                json!({
                    "protocolVersion": protocol_version,
                    "capabilities": { "tools": {} },
                    "serverInfo": {
                        "name": "oiio-ask",
                        "version": "1.0.0",
                    },
                }),
            )
        }
        "ping" => jsonrpc_ok(id, json!({})),
        "tools/list" => jsonrpc_ok(id, json!({ "tools": [ask_user_tool_schema()] })),
        "tools/call" => {
            let name = params
                .and_then(|p| p.get("name"))
                .and_then(Value::as_str)
                .unwrap_or("");
            if name != "ask_user" {
                return Some(jsonrpc_ok(
                    id,
                    tool_error_result(format!("unknown tool: {name}")),
                ));
            }
            let args = params.and_then(|p| p.get("arguments"));
            let mut req = match parse_ask_user_args(args) {
                Ok(req) => req,
                Err(err) => {
                    return Some(jsonrpc_ok(id, tool_error_result(err)));
                }
            };
            populate_request_routing_metadata(&mut req, params);
            let res = request_via_bridge_in(home_dir, &req);
            let is_error = res.meta.get("error").is_some();
            let text = serde_json::to_string(&res).unwrap_or_else(|err| {
                json!({ "status": "cancelled", "meta": { "error": err.to_string() } }).to_string()
            });
            jsonrpc_ok(
                id,
                json!({
                    "content": [{ "type": "text", "text": text }],
                    "isError": is_error,
                }),
            )
        }
        other => jsonrpc_error(id, -32601, format!("Method not found: {other}")),
    };

    Some(response)
}

pub fn run_stdio_mcp_io(home_dir: &Path, mut r: impl BufRead, mut w: impl Write) -> i32 {
    loop {
        let frame = match read_mcp_frame(&mut r) {
            Ok(Some(frame)) => frame,
            Ok(None) => return 0,
            Err(err) => {
                eprintln!("oiio-ask read error: {err}");
                return 1;
            }
        };

        let (mode, body) = frame;
        let msg: Value = match serde_json::from_str(&body) {
            Ok(value) => value,
            Err(err) => {
                let resp = jsonrpc_error(Value::Null, -32700, format!("Parse error: {err}"));
                if let Err(write_err) = write_mcp_frame(&mut w, mode, &resp) {
                    eprintln!("oiio-ask write error: {write_err}");
                    return 1;
                }
                continue;
            }
        };

        if let Some(resp) = handle_jsonrpc_message(home_dir, &msg) {
            if let Err(write_err) = write_mcp_frame(&mut w, mode, &resp) {
                eprintln!("oiio-ask write error: {write_err}");
                return 1;
            }
        }
    }
}

pub fn run_stdio_mcp_server() -> i32 {
    let Some(home_dir) = platform_dirs::jcode_home() else {
        eprintln!("oiio-ask: failed to resolve OiiO home directory");
        return 1;
    };
    let stdin = io::stdin();
    let stdout = io::stdout();
    run_stdio_mcp_io(&home_dir, stdin.lock(), stdout.lock())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn sample_request(timeout_seconds: u64) -> AskUserRequest {
        AskUserRequest {
            title: "部署确认".to_string(),
            questions: vec![AskQuestion {
                id: "env".to_string(),
                question: "选择目标环境".to_string(),
                options: vec![
                    AskOption {
                        label: "staging".to_string(),
                        description: "预发".to_string(),
                    },
                    AskOption {
                        label: "prod".to_string(),
                        description: "生产".to_string(),
                    },
                ],
                multi_select: false,
                allow_custom: true,
            }],
            timeout_seconds,
            session_id: None,
            cwd: None,
        }
    }

    fn encode_content_length(value: &Value) -> Vec<u8> {
        let body = serde_json::to_vec(value).expect("serialize JSON-RPC");
        let mut out = Vec::new();
        write!(out, "Content-Length: {}\r\n\r\n", body.len()).expect("write header");
        out.extend_from_slice(&body);
        out
    }

    fn decode_content_length_all(bytes: &[u8]) -> Vec<Value> {
        let mut cursor = Cursor::new(bytes);
        let mut out = Vec::new();
        while let Some((mode, body)) = read_mcp_frame(&mut cursor).expect("read frame") {
            assert_eq!(mode, FrameMode::ContentLength);
            out.push(serde_json::from_str(&body).expect("parse response JSON"));
        }
        out
    }

    #[test]
    fn mcp_ndjson_full_loop() {
        let dir = tempfile::tempdir().expect("tempdir");
        let _server = AskBridgeServer::start_in(dir.path(), |event| {
            if let BridgeEvent::Opened { reply, .. } = event {
                assert!(reply.send(AskUserResult {
                    status: AskStatus::Submitted,
                    answers: vec![AskAnswer {
                        id: "q1".to_string(),
                        question: "继续吗？".to_string(),
                        selected: vec!["是".to_string()],
                        custom_text: String::new(),
                    }],
                    meta: json!({ "source": "test" }),
                }));
            }
        })
        .expect("start server");

        let msgs = vec![
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26"}}),
            json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
            json!({"jsonrpc":"2.0","id":2,"method":"ping"}),
            json!({"jsonrpc":"2.0","id":3,"method":"tools/list"}),
            json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"ask_user","arguments":{"questions":[{"question":"继续吗？","options":[{"label":"是"}]}]}}}),
            json!({"jsonrpc":"2.0","id":5,"method":"unknown/method"}),
        ];

        let mut input = String::new();
        for msg in msgs {
            input.push_str(&serde_json::to_string(&msg).unwrap());
            input.push('\n');
        }

        let mut output = Vec::new();
        let code = run_stdio_mcp_io(dir.path(), Cursor::new(input.into_bytes()), &mut output);
        assert_eq!(code, 0);

        let lines: Vec<Value> = String::from_utf8(output)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        // notification produces no reply
        assert_eq!(lines.len(), 5);
        assert_eq!(lines[0]["id"], 1);
        assert_eq!(lines[0]["result"]["protocolVersion"], "2025-03-26");
        assert_eq!(lines[0]["result"]["serverInfo"]["name"], "oiio-ask");
        assert_eq!(lines[1]["id"], 2);
        assert_eq!(lines[1]["result"], json!({}));
        assert_eq!(lines[2]["id"], 3);
        assert_eq!(lines[2]["result"]["tools"][0]["name"], "ask_user");
        assert_eq!(lines[3]["id"], 4);
        assert_eq!(lines[3]["result"]["isError"], false);
        let text = lines[3]["result"]["content"][0]["text"].as_str().unwrap();
        let parsed: AskUserResult = serde_json::from_str(text).unwrap();
        assert_eq!(parsed.status, AskStatus::Submitted);
        assert_eq!(parsed.answers[0].id, "q1");
        assert_eq!(parsed.answers[0].selected, vec!["是"]);
        assert_eq!(lines[4]["id"], 5);
        assert_eq!(lines[4]["error"]["code"], -32601);
    }

    #[test]
    fn mcp_content_length_full_loop() {
        let dir = tempfile::tempdir().expect("tempdir");
        let _server = AskBridgeServer::start_in(dir.path(), |event| {
            if let BridgeEvent::Opened { reply, request, .. } = event {
                assert_eq!(request.title, DEFAULT_TITLE);
                assert_eq!(request.timeout_seconds, MAX_TIMEOUT_SECONDS);
                assert!(request.questions[0].allow_custom);
                assert!(!request.questions[0].multi_select);
                let _ = reply.send(AskUserResult {
                    status: AskStatus::Submitted,
                    answers: vec![AskAnswer {
                        id: request.questions[0].id.clone(),
                        question: request.questions[0].question.clone(),
                        selected: vec![],
                        custom_text: "自定义答案".to_string(),
                    }],
                    meta: json!({}),
                });
            }
        })
        .expect("start server");

        let mut input = Vec::new();
        for msg in [
            json!({"jsonrpc":"2.0","id":10,"method":"initialize"}),
            json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
            json!({"jsonrpc":"2.0","id":11,"method":"ping"}),
            json!({"jsonrpc":"2.0","id":12,"method":"tools/list"}),
            json!({"jsonrpc":"2.0","id":13,"method":"tools/call","params":{"name":"ask_user","arguments":{"timeout_seconds":99999,"questions":[{"question":"输入备注"}]}}}),
        ] {
            input.extend_from_slice(&encode_content_length(&msg));
        }

        let mut output = Vec::new();
        let code = run_stdio_mcp_io(dir.path(), Cursor::new(input), &mut output);
        assert_eq!(code, 0);

        let responses = decode_content_length_all(&output);
        assert_eq!(responses.len(), 4);
        assert_eq!(responses[0]["result"]["protocolVersion"], DEFAULT_PROTOCOL_VERSION);
        assert_eq!(responses[1]["result"], json!({}));
        assert_eq!(responses[2]["result"]["tools"][0]["name"], "ask_user");
        assert_eq!(responses[3]["result"]["isError"], false);
        let res: AskUserResult = serde_json::from_str(
            responses[3]["result"]["content"][0]["text"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(res.status, AskStatus::Submitted);
        assert_eq!(res.answers[0].custom_text, "自定义答案");
    }

    #[test]
    fn valid_token_submits_and_preserves_answers() {
        let dir = tempfile::tempdir().expect("tempdir");
        let _server = AskBridgeServer::start_in(dir.path(), |event| {
            if let BridgeEvent::Opened { reply, request, .. } = event {
                assert_eq!(request.title, "部署确认");
                assert!(reply.send(AskUserResult {
                    status: AskStatus::Submitted,
                    answers: vec![AskAnswer {
                        id: "env".to_string(),
                        question: "选择目标环境".to_string(),
                        selected: vec!["staging".to_string()],
                        custom_text: "晚上发布".to_string(),
                    }],
                    meta: json!({ "ok": true }),
                }));
            }
        })
        .expect("start server");

        let res = request_via_bridge_in(dir.path(), &sample_request(30));
        assert_eq!(res.status, AskStatus::Submitted);
        assert_eq!(res.answers.len(), 1);
        assert_eq!(res.answers[0].selected, vec!["staging"]);
        assert_eq!(res.answers[0].custom_text, "晚上发布");
        assert_eq!(res.meta["ok"], true);
    }

    #[test]
    fn invalid_token_is_rejected_without_emitting_event() {
        let dir = tempfile::tempdir().expect("tempdir");
        let event_seen = Arc::new(AtomicBool::new(false));
        let event_seen_clone = Arc::clone(&event_seen);
        let server = AskBridgeServer::start_in(dir.path(), move |_| {
            event_seen_clone.store(true, Ordering::SeqCst);
        })
        .expect("start server");

        let mut stream =
            TcpStream::connect(("127.0.0.1", server.port())).expect("connect to bridge");
        let wire = BridgeWireRequest {
            token: "wrong-token".to_string(),
            request: sample_request(30),
        };
        write_json_line(&mut stream, &wire).expect("send bad request");
        let mut reader = BufReader::new(stream);
        let line = read_line_limited(&mut reader, MAX_LINE_BYTES)
            .expect("read reply")
            .expect("reply line");
        let res: AskUserResult = serde_json::from_slice(&line).expect("parse result");
        assert_eq!(res.status, AskStatus::Cancelled);
        assert!(res.meta.get("error").is_some());
        assert!(!event_seen.load(Ordering::SeqCst));
    }

    #[test]
    fn reconnects_after_ui_restart() {
        let dir = tempfile::tempdir().expect("tempdir");
        let server1 = AskBridgeServer::start_in(dir.path(), |event| {
            if let BridgeEvent::Opened { reply, .. } = event {
                let _ = reply.send(AskUserResult {
                    status: AskStatus::Submitted,
                    answers: vec![],
                    meta: json!({ "instance": 1 }),
                });
            }
        })
        .expect("start server1");
        let port1 = server1.port();
        drop(server1);

        let server2 = AskBridgeServer::start_in(dir.path(), |event| {
            if let BridgeEvent::Opened { reply, .. } = event {
                let _ = reply.send(AskUserResult {
                    status: AskStatus::Submitted,
                    answers: vec![],
                    meta: json!({ "instance": 2 }),
                });
            }
        })
        .expect("start server2");
        assert_ne!(port1, server2.port());

        let res = request_via_bridge_in(dir.path(), &sample_request(30));
        assert_eq!(res.status, AskStatus::Submitted);
        assert_eq!(res.meta["instance"], 2);
    }

    #[test]
    fn emits_cancelled_on_client_disconnect_and_timeout() {
        // Case 1: early TCP disconnect.
        let dir = tempfile::tempdir().expect("tempdir");
        let (tx, rx) = mpsc::channel();
        let server = AskBridgeServer::start_in(dir.path(), move |event| {
            let _ = tx.send(event);
        })
        .expect("start server");
        let ep = read_endpoint(dir.path()).expect("read endpoint");
        let mut stream = TcpStream::connect(("127.0.0.1", server.port())).expect("connect");
        write_json_line(
            &mut stream,
            &BridgeWireRequest {
                token: ep.token,
                request: sample_request(30),
            },
        )
        .expect("send request");

        let opened_id = match rx.recv_timeout(Duration::from_secs(2)).expect("opened event") {
            BridgeEvent::Opened {
                request_id,
                reply,
                ..
            } => {
                // Keep reply alive so server must detect disconnect.
                thread::spawn(move || {
                    thread::sleep(Duration::from_secs(1));
                    drop(reply);
                });
                request_id
            }
            BridgeEvent::Cancelled { .. } => panic!("expected Opened first"),
        };

        drop(stream);

        match rx
            .recv_timeout(Duration::from_secs(2))
            .expect("cancelled event on disconnect")
        {
            BridgeEvent::Cancelled { request_id } => assert_eq!(request_id, opened_id),
            BridgeEvent::Opened { .. } => panic!("expected Cancelled"),
        }

        // Case 2: deadline timeout.
        let (tx2, rx2) = mpsc::channel();
        let server2 = AskBridgeServer::start_in(dir.path(), move |event| {
            let _ = tx2.send(event);
        })
        .expect("start server2");
        let ep2 = read_endpoint(dir.path()).expect("read endpoint2");
        let stream2 = TcpStream::connect(("127.0.0.1", server2.port())).expect("connect2");
        let mut writer2 = stream2.try_clone().expect("clone");
        write_json_line(
            &mut writer2,
            &BridgeWireRequest {
                token: ep2.token,
                request: sample_request(1),
            },
        )
        .expect("send timeout request");

        let (opened_id2, _keep_reply) =
            match rx2.recv_timeout(Duration::from_secs(2)).expect("opened2") {
                BridgeEvent::Opened {
                    request_id, reply, ..
                } => (request_id, reply),
                BridgeEvent::Cancelled { .. } => panic!("expected Opened2 first"),
            };

        match rx2
            .recv_timeout(Duration::from_secs(3))
            .expect("cancelled event on timeout")
        {
            BridgeEvent::Cancelled { request_id } => assert_eq!(request_id, opened_id2),
            BridgeEvent::Opened { .. } => panic!("expected Cancelled2"),
        }

        let mut reader2 = BufReader::new(stream2);
        let line = read_line_limited(&mut reader2, MAX_LINE_BYTES)
            .expect("read timeout resp")
            .expect("timeout resp line");
        let res: AskUserResult = serde_json::from_slice(&line).expect("parse timeout resp");
        assert_eq!(res.status, AskStatus::Timeout);
    }

    #[test]
    fn drop_does_not_remove_newer_server_endpoint() {
        let dir = tempfile::tempdir().expect("tempdir");
        let old_server = AskBridgeServer::start_in(dir.path(), |_| {}).expect("start old");
        let new_server = AskBridgeServer::start_in(dir.path(), |_| {}).expect("start new");
        let new_port = new_server.port();

        drop(old_server);

        let ep = read_endpoint(dir.path()).expect("endpoint should still exist");
        assert_eq!(ep.port, new_port);

        drop(new_server);
        assert!(!endpoint_path(dir.path()).exists());
    }

    #[test]
    fn tools_call_without_bridge_returns_is_error() {
        let dir = tempfile::tempdir().expect("tempdir");
        let call = json!({
            "jsonrpc": "2.0",
            "id": 99,
            "method": "tools/call",
            "params": {
                "name": "ask_user",
                "arguments": {
                    "questions": [{ "question": "没有桥接时?" }]
                }
            }
        });
        let input = format!("{}\n", serde_json::to_string(&call).unwrap());
        let mut output = Vec::new();
        let code = run_stdio_mcp_io(dir.path(), Cursor::new(input.into_bytes()), &mut output);
        assert_eq!(code, 0);

        let resp: Value =
            serde_json::from_str(String::from_utf8(output).unwrap().trim()).unwrap();
        assert_eq!(resp["id"], 99);
        assert_eq!(resp["result"]["isError"], true);
        let text = resp["result"]["content"][0]["text"].as_str().unwrap();
        let res: AskUserResult = serde_json::from_str(text).unwrap();
        assert_eq!(res.status, AskStatus::Cancelled);
        assert!(res.meta.get("error").is_some());
        assert_eq!(res.meta["bridge_available"], false);
    }

    #[test]
    fn generate_token_returns_unique_64_char_hex() {
        let t1 = generate_token();
        let t2 = generate_token();
        assert_eq!(t1.len(), 64);
        assert_eq!(t2.len(), 64);
        assert_ne!(t1, t2);
        assert!(t1.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)));
        assert!(t2.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)));
        #[cfg(windows)]
        {
            let mut buf = [0u8; 32];
            assert!(windows_csprng_fill(&mut buf));
        }
    }

    #[test]
    fn ask_user_request_routing_metadata_is_backward_compatible() {
        let legacy_json = json!({
            "title": "Legacy",
            "questions": [],
            "timeout_seconds": 30
        });
        let parsed: AskUserRequest =
            serde_json::from_value(legacy_json).expect("legacy payload should deserialize");
        assert_eq!(parsed.session_id, None);
        assert_eq!(parsed.cwd, None);

        let serialized = serde_json::to_value(&parsed).expect("serialize");
        assert!(serialized.get("session_id").is_none());
        assert!(serialized.get("cwd").is_none());

        let mut req = sample_request(60);
        let params = json!({
            "_meta": {
                "session_id": "sess-meta-1",
                "cwd": "D:\\work\\oiio"
            }
        });
        populate_request_routing_metadata(&mut req, Some(&params));
        assert_eq!(req.session_id.as_deref(), Some("sess-meta-1"));
        assert_eq!(req.cwd.as_deref(), Some("D:\\work\\oiio"));
    }

    #[test]
    fn server_clamps_extreme_timeout_seconds_without_overflow() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (tx, rx) = mpsc::channel();
        let server = AskBridgeServer::start_in(dir.path(), move |event| {
            let _ = tx.send(event);
        })
        .expect("start server");
        let ep = read_endpoint(dir.path()).expect("read endpoint");

        for (raw_timeout, expected) in [
            (0u64, 1u64),
            (u64::MAX, MAX_TIMEOUT_SECONDS),
        ] {
            let stream = TcpStream::connect(("127.0.0.1", server.port())).expect("connect");
            let mut writer = stream.try_clone().expect("clone");
            write_json_line(
                &mut writer,
                &BridgeWireRequest {
                    token: ep.token.clone(),
                    request: sample_request(raw_timeout),
                },
            )
            .expect("send wire request");
            let ev = rx
                .recv_timeout(Duration::from_secs(2))
                .expect("bridge event");
            match ev {
                BridgeEvent::Opened {
                    request,
                    deadline,
                    reply,
                    ..
                } => {
                    assert_eq!(request.timeout_seconds, expected);
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    assert!(remaining <= Duration::from_secs(expected + 1));
                    assert!(remaining >= Duration::from_secs(expected.saturating_sub(2)));
                    reply.send(AskUserResult {
                        status: AskStatus::Cancelled,
                        answers: Vec::new(),
                        meta: json!({}),
                    });
                }
                BridgeEvent::Cancelled { .. } => panic!("expected Opened event"),
            }
            let mut reader = BufReader::new(stream);
            let line = read_line_limited(&mut reader, MAX_LINE_BYTES)
                .expect("read reply")
                .expect("reply line");
            let res: AskUserResult = serde_json::from_slice(&line).expect("parse reply");
            assert_eq!(res.status, AskStatus::Cancelled);
        }
    }
}
