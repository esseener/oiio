//! [INPUT]: 依赖 reqwest 阻塞客户端、serde/serde_json、base64、rand 与 anyhow。
//! [OUTPUT]: 提供腾讯 iLink Bot 的线协议常量、消息结构、JSON 构造器与带鉴权头的 HTTP 客户端。
//! [POS]: 协议层；media 复用其结构与客户端，bridge 通过它完成扫码、长轮询、发消息、输入状态与上传凭据申请。
//! [PROTOCOL]: Update this header on change, then check CLAUDE.md

use anyhow::{Context, Result, anyhow, bail};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use rand::Rng;
use reqwest::blocking::{Client, Response};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Value, json};
use std::fmt::Write as _;
use std::time::Duration;

pub const FIXED_BASE_URL: &str = "https://ilinkai.weixin.qq.com";
pub const CDN_BASE_URL: &str = "https://novac2c.cdn.weixin.qq.com/c2c";
pub const ILINK_APP_ID: &str = "bot";
pub const CHANNEL_VERSION: &str = "2.4.6";
pub const ILINK_APP_CLIENT_VERSION: u32 = (2 << 16) | (4 << 8) | 6;
pub const BOT_TYPE: &str = "3";
pub const BOT_AGENT: &str = "jcode-weixin-bridge/0.8.2";
pub const LONG_POLL_TIMEOUT_SECS: u64 = 35;
pub const DEFAULT_API_TIMEOUT_SECS: u64 = 30;
pub const API_TIMEOUT_SECS: u64 = 30;
pub const CDN_TIMEOUT_SECS: u64 = 120;
pub const LOGIN_TIMEOUT_SECS: u64 = 480;

pub const MSG_TYPE_USER: u32 = 1;
pub const MSG_TYPE_BOT: u32 = 2;
pub const MSG_STATE_FINISH: u32 = 2;

pub const ITEM_TEXT: u32 = 1;
pub const ITEM_IMAGE: u32 = 2;
pub const ITEM_VOICE: u32 = 3;
pub const ITEM_FILE: u32 = 4;
pub const ITEM_VIDEO: u32 = 5;

pub const MEDIA_TYPE_IMAGE: u32 = 1;
pub const MEDIA_TYPE_FILE: u32 = 3;

pub const TYPING_STATUS_TYPING: u32 = 1;
pub const TYPING_STATUS_CANCEL: u32 = 2;

pub const ERR_RATE_LIMITED: i64 = -2;
pub const ERR_SESSION_EXPIRED: i64 = -14;
#[cfg(test)]
pub const SESSION_TIMEOUT_CODE: i64 = ERR_SESSION_EXPIRED;

/// 每个 POST JSON 请求都携带的客户端基础信息（`get_bot_qrcode` 除外）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BaseInfo {
    pub channel_version: String,
    pub bot_agent: String,
}

impl BaseInfo {
    pub fn current() -> Self {
        Self {
            channel_version: CHANNEL_VERSION.to_string(),
            bot_agent: BOT_AGENT.to_string(),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaInfo {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub encrypt_query_param: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub aes_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub encrypt_type: Option<u32>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub full_url: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TextItem {
    #[serde(default)]
    pub text: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VoiceItem {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageItem {
    #[serde(default)]
    pub media: MediaInfo,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mid_size: Option<u64>,
    /// 入站图片的 32 位十六进制 AES 密钥，优先级高于 `media.aes_key`。
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub aeskey: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileItem {
    #[serde(default)]
    pub media: MediaInfo,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub file_name: String,
    /// 线上类型为字符串；入站兼容数字写法。
    #[serde(default, deserialize_with = "deserialize_len_string")]
    pub len: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VideoItem {
    #[serde(default)]
    pub media: MediaInfo,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub video_size: Option<u64>,
}

fn deserialize_len_string<'de, D>(deserializer: D) -> std::result::Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum LenValue {
        Text(String),
        Number(u64),
    }
    Ok(match Option::<LenValue>::deserialize(deserializer)? {
        Some(LenValue::Text(text)) => text,
        Some(LenValue::Number(number)) => number.to_string(),
        None => String::new(),
    })
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageItem {
    #[serde(rename = "type", default)]
    pub item_type: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text_item: Option<TextItem>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_item: Option<ImageItem>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub voice_item: Option<VoiceItem>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_item: Option<FileItem>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub video_item: Option<VideoItem>,
}

/// iLink 消息信封，入站与出站共用。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct WeixinMessage {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seq: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_id: Option<Value>,
    #[serde(default)]
    pub from_user_id: String,
    #[serde(default)]
    pub to_user_id: String,
    #[serde(default)]
    pub client_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub create_time_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub update_time_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub session_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub group_id: String,
    #[serde(default)]
    pub message_type: u32,
    #[serde(default)]
    pub message_state: u32,
    #[serde(default)]
    pub context_token: String,
    #[serde(default)]
    pub item_list: Vec<MessageItem>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct QrCodeResponse {
    #[serde(default)]
    pub qrcode: String,
    #[serde(default)]
    pub qrcode_img_content: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct QrStatusResponse {
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub redirect_host: Option<String>,
    #[serde(default)]
    pub bot_token: Option<String>,
    #[serde(default)]
    pub ilink_bot_id: Option<String>,
    #[serde(default)]
    pub baseurl: Option<String>,
    #[serde(default)]
    pub ilink_user_id: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct GetUpdatesResponse {
    #[serde(default)]
    pub ret: Option<i64>,
    #[serde(default)]
    pub errcode: Option<i64>,
    #[serde(default)]
    pub errmsg: Option<String>,
    #[serde(default)]
    pub msgs: Vec<WeixinMessage>,
    #[serde(default)]
    pub get_updates_buf: Option<String>,
    #[serde(default)]
    pub longpolling_timeout_ms: Option<u64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AckResponse {
    #[serde(default)]
    pub ret: Option<i64>,
    #[serde(default)]
    pub errcode: Option<i64>,
    #[serde(default)]
    pub errmsg: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GetConfigResponse {
    #[serde(default)]
    pub ret: Option<i64>,
    #[serde(default)]
    pub errcode: Option<i64>,
    #[serde(default)]
    pub errmsg: Option<String>,
    #[serde(default)]
    pub typing_ticket: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct GetUploadUrlRequest {
    pub filekey: String,
    pub media_type: u32,
    pub to_user_id: String,
    pub rawsize: usize,
    pub rawfilemd5: String,
    pub filesize: usize,
    pub no_need_thumb: bool,
    pub aeskey: String,
    pub base_info: BaseInfo,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GetUploadUrlResponse {
    #[serde(default)]
    pub ret: Option<i64>,
    #[serde(default)]
    pub errcode: Option<i64>,
    #[serde(default)]
    pub errmsg: Option<String>,
    #[serde(default)]
    pub upload_param: Option<String>,
    #[serde(default)]
    pub upload_full_url: Option<String>,
}

/// 归一化服务地址：空值回退官方固定域名，缺少协议时补 `https://`，去掉尾部斜杠。
pub fn normalize_base_url(raw: &str) -> String {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return FIXED_BASE_URL.to_string();
    }
    if trimmed.starts_with("https://") || trimmed.starts_with("http://") {
        trimmed.to_string()
    } else {
        format!("https://{trimmed}")
    }
}

/// 仅保留 RFC 3986 非保留字符，其余字节按 `%XX` 编码。
pub fn url_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for &byte in input.as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char);
            }
            other => {
                let _ = write!(out, "%{other:02X}");
            }
        }
    }
    out
}

/// `X-WECHAT-UIN`：随机 u32 的十进制 ASCII 文本再做标准 Base64。
pub fn uin_header_value() -> String {
    let value: u32 = rand::rng().random();
    STANDARD.encode(value.to_string().as_bytes())
}

/// 生成 `jcode-weixin:<毫秒时间戳>-<8位十六进制>` 形式的出站消息 ID。
pub fn new_client_id() -> String {
    let millis = crate::state::now_ms();
    let random: u32 = rand::rng().random();
    format!("jcode-weixin:{millis}-{random:08x}")
}

fn media_wire(encrypt_query_param: &str, aes_key_hex: &str) -> MediaInfo {
    MediaInfo {
        encrypt_query_param: encrypt_query_param.to_string(),
        // 线上字段是 32 位十六进制密钥字符串的 Base64，而非密钥原文。
        aes_key: STANDARD.encode(aes_key_hex.as_bytes()),
        encrypt_type: Some(1),
        full_url: String::new(),
    }
}

fn outbound_message(to_user_id: &str, context_token: &str, item: MessageItem) -> WeixinMessage {
    WeixinMessage {
        from_user_id: String::new(),
        to_user_id: to_user_id.to_string(),
        client_id: new_client_id(),
        message_type: MSG_TYPE_BOT,
        message_state: MSG_STATE_FINISH,
        context_token: context_token.to_string(),
        item_list: vec![item],
        ..Default::default()
    }
}

pub fn build_text_message(to_user_id: &str, context_token: &str, text: &str) -> WeixinMessage {
    outbound_message(
        to_user_id,
        context_token,
        MessageItem {
            item_type: ITEM_TEXT,
            text_item: Some(TextItem {
                text: text.to_string(),
            }),
            ..Default::default()
        },
    )
}

pub fn build_image_message(
    to_user_id: &str,
    context_token: &str,
    encrypt_query_param: &str,
    aes_key_hex: &str,
    ciphertext_len: usize,
) -> WeixinMessage {
    outbound_message(
        to_user_id,
        context_token,
        MessageItem {
            item_type: ITEM_IMAGE,
            image_item: Some(ImageItem {
                media: media_wire(encrypt_query_param, aes_key_hex),
                mid_size: Some(ciphertext_len as u64),
                aeskey: String::new(),
            }),
            ..Default::default()
        },
    )
}

pub fn build_file_message(
    to_user_id: &str,
    context_token: &str,
    encrypt_query_param: &str,
    aes_key_hex: &str,
    file_name: &str,
    raw_size: usize,
) -> WeixinMessage {
    outbound_message(
        to_user_id,
        context_token,
        MessageItem {
            item_type: ITEM_FILE,
            file_item: Some(FileItem {
                media: media_wire(encrypt_query_param, aes_key_hex),
                file_name: file_name.to_string(),
                len: raw_size.to_string(),
            }),
            ..Default::default()
        },
    )
}

/// 提取文本：非空 TEXT 项优先；没有文本时回退到语音项的服务端转写文字。
pub fn extract_text(items: &[MessageItem]) -> String {
    let mut parts: Vec<String> = Vec::new();
    for item in items {
        if item.item_type != ITEM_TEXT {
            continue;
        }
        if let Some(text_item) = &item.text_item {
            let text = text_item.text.trim();
            if !text.is_empty() {
                parts.push(text.to_string());
            }
        }
    }
    if parts.is_empty() {
        for item in items {
            if item.item_type != ITEM_VOICE {
                continue;
            }
            if let Some(voice_item) = &item.voice_item {
                if let Some(text) = &voice_item.text {
                    let text = text.trim();
                    if !text.is_empty() {
                        parts.push(text.to_string());
                    }
                }
            }
        }
    }
    parts.join("\n")
}

/// 入站去重标识：优先 `message_id`，缺失时退回 `client_id`。
pub fn message_identity(message: &WeixinMessage) -> Option<String> {
    if let Some(id) = &message.message_id {
        let text = match id {
            Value::String(text) => text.trim().to_string(),
            other => other.to_string(),
        };
        if !text.is_empty() && text != "null" {
            return Some(format!("id:{text}"));
        }
    }
    let client_id = message.client_id.trim();
    if !client_id.is_empty() {
        return Some(format!("cid:{client_id}"));
    }
    None
}

pub fn is_session_timeout(response: &GetUpdatesResponse) -> bool {
    is_session_expired(response.ret, response.errcode)
}

/// 命中频控错误码 `-2`（`ret` 或 `errcode` 任一命中即为频控）。
pub fn is_rate_limited(ret: Option<i64>, errcode: Option<i64>) -> bool {
    ret == Some(ERR_RATE_LIMITED) || errcode == Some(ERR_RATE_LIMITED)
}

/// 命中会话过期错误码 `-14`（`ret` 或 `errcode` 任一命中），与 [`is_session_timeout`] 一致。
pub fn is_session_expired(ret: Option<i64>, errcode: Option<i64>) -> bool {
    ret == Some(ERR_SESSION_EXPIRED) || errcode == Some(ERR_SESSION_EXPIRED)
}

/// 从错误文案识别会话过期（`-14` / `session expired` / `session timeout`），大小写不敏感。
pub fn is_session_expired_error(err: &str) -> bool {
    let lower = err.to_ascii_lowercase();
    lower.contains("-14")
        || lower.contains("session expired")
        || lower.contains("session_expired")
        || lower.contains("session timeout")
        || lower.contains("session_timeout")
}

/// 从发送错误文案识别 `context_token` 异常：仅当文案明确包含令牌缺失/无效或
/// 会话未就绪特征时才为真。频控码 `ret=-2`/`errcode=-2` 本身不算令牌异常，
/// 否则会把频控当作令牌失效而误清除有效令牌。
pub fn is_context_token_error(err: &str) -> bool {
    let lower = err.to_ascii_lowercase();
    lower.contains("context_token")
        || lower.contains("context token")
        || lower.contains("context-token")
        || lower.contains("contexttoken")
        || lower.contains("session not ready")
        || lower.contains("session_not_ready")
        || lower.contains("session-not-ready")
}

/// 长轮询请求级总超时：服务端时长加 15 秒余量，夹紧到 `[50, 120]` 秒。
///
/// 无服务端超时时按默认的 [`LONG_POLL_TIMEOUT_SECS`]（35 秒）计算，结果为下限 50 秒，
/// 保证客户端超时始终高于服务端长轮询时长，避免半开连接先于服务端返回而误判。
pub fn compute_poll_timeout_secs(longpolling_timeout_ms: Option<u64>) -> u64 {
    let server_secs = longpolling_timeout_ms
        .map(|millis| millis.div_ceil(1000))
        .unwrap_or(LONG_POLL_TIMEOUT_SECS);
    server_secs.saturating_add(15).clamp(50, 120)
}

/// 轮询失败退避秒数：0 次失败为 0 不等待；常规失败依次 2、5、10、20 秒后 30 秒封顶；
/// 频控（[`ERR_RATE_LIMITED`]）时依次 10、20 秒后 30 秒封顶。
pub fn poll_backoff_secs(consecutive_failures: u32, rate_limited: bool) -> u64 {
    if consecutive_failures == 0 {
        return 0;
    }
    if rate_limited {
        return match consecutive_failures {
            1 => 10,
            2 => 20,
            _ => 30,
        };
    }
    match consecutive_failures {
        1 => 2,
        2 => 5,
        3 => 10,
        4 => 20,
        _ => 30,
    }
}

/// 返回非零业务错误描述；`-14` 由调用方按登录过期单独处理。
pub fn api_error(response: &GetUpdatesResponse) -> Option<String> {
    let ret = response.ret.unwrap_or(0);
    let errcode = response.errcode.unwrap_or(0);
    if ret == 0 && errcode == 0 {
        return None;
    }
    let detail = response.errmsg.as_deref().unwrap_or("").trim();
    Some(format!(
        "ret={ret} errcode={errcode}{}",
        if detail.is_empty() {
            String::new()
        } else {
            format!(" errmsg={detail}")
        }
    ))
}

fn ensure_ack(
    path: &str,
    ret: Option<i64>,
    errcode: Option<i64>,
    errmsg: Option<&str>,
) -> Result<()> {
    let ret = ret.unwrap_or(0);
    let errcode = errcode.unwrap_or(0);
    if ret != 0 || errcode != 0 {
        let detail = errmsg.unwrap_or("").trim();
        bail!(
            "{path} 返回错误 ret={ret} errcode={errcode}{}",
            if detail.is_empty() {
                String::new()
            } else {
                format!(" errmsg={detail}")
            }
        );
    }
    Ok(())
}

fn parse_and_check_ack(path: &str, text: &str) -> Result<()> {
    if text.trim().is_empty() {
        return Ok(());
    }
    let ack: AckResponse = serde_json::from_str(text)
        .map_err(|error| anyhow!("解析 {path} 响应失败: {error}（{}）", snippet(text)))?;
    ensure_ack(path, ack.ret, ack.errcode, ack.errmsg.as_deref())
}

fn snippet(text: &str) -> String {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return "<空响应>".to_string();
    }
    trimmed.chars().take(200).collect()
}

pub fn http_client() -> Result<Client> {
    // 不禁用系统/环境代理（本机经 127.0.0.1:7897 联网），仅加固连接与总超时。
    // 长轮询、扫码与 CDN 上传下载在请求级另行覆盖更长的超时。
    Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(DEFAULT_API_TIMEOUT_SECS))
        .user_agent(BOT_AGENT)
        .build()
        .context("创建 HTTP 客户端失败")
}

/// iLink Bot HTTP 客户端；`login` 阶段 `bot_token` 为空，`serve` 阶段携带持久化令牌。
#[derive(Clone)]
pub struct IlinkClient {
    http: Client,
    base_url: String,
    bot_token: String,
}

impl IlinkClient {
    pub fn new(base_url: &str, bot_token: &str) -> Result<Self> {
        Ok(Self {
            http: http_client()?,
            base_url: normalize_base_url(base_url),
            bot_token: bot_token.trim().to_string(),
        })
    }

    pub fn http(&self) -> &Client {
        &self.http
    }

    fn post_raw(
        &self,
        base: &str,
        path: &str,
        body: &Value,
        timeout_secs: u64,
    ) -> std::result::Result<Response, reqwest::Error> {
        let url = format!("{}{}", base.trim_end_matches('/'), path);
        let mut request = self
            .http
            .post(url)
            .timeout(Duration::from_secs(timeout_secs))
            .header("Content-Type", "application/json")
            .header("AuthorizationType", "ilink_bot_token")
            .header("X-WECHAT-UIN", uin_header_value())
            .header("iLink-App-Id", ILINK_APP_ID)
            .header("iLink-App-ClientVersion", ILINK_APP_CLIENT_VERSION.to_string());
        if !self.bot_token.is_empty() {
            request = request.header("Authorization", format!("Bearer {}", self.bot_token));
        }
        request.json(body).send()
    }

    fn parse_json<R: DeserializeOwned>(path: &str, response: Response) -> Result<R> {
        let status = response.status();
        let text = response
            .text()
            .with_context(|| format!("读取 {path} 响应失败"))?;
        if !status.is_success() {
            bail!("{path} 返回 HTTP {status}: {}", snippet(&text));
        }
        serde_json::from_str(&text)
            .map_err(|error| anyhow!("解析 {path} 响应失败: {error}（{}）", snippet(&text)))
    }

    /// 请求登录二维码；该接口不携带 `base_info` 与鉴权头。
    pub fn fetch_qr_code(&self) -> Result<QrCodeResponse> {
        let path = format!("/ilink/bot/get_bot_qrcode?bot_type={BOT_TYPE}");
        let body = json!({ "local_token_list": [] });
        let response = self
            .post_raw(FIXED_BASE_URL, &path, &body, API_TIMEOUT_SECS)
            .map_err(|error| anyhow!("get_bot_qrcode 请求失败: {error}"))?;
        Self::parse_json("get_bot_qrcode", response)
    }

    /// 轮询扫码状态；35 秒长轮询超时按 `status = "wait"` 处理。
    pub fn poll_qr_status(
        &self,
        poll_base_url: &str,
        qrcode: &str,
        verify_code: Option<&str>,
    ) -> Result<QrStatusResponse> {
        let mut url = format!(
            "{}/ilink/bot/get_qrcode_status?qrcode={}",
            poll_base_url.trim_end_matches('/'),
            url_encode(qrcode)
        );
        if let Some(code) = verify_code.map(str::trim).filter(|code| !code.is_empty()) {
            url.push_str("&verify_code=");
            url.push_str(&url_encode(code));
        }
        let result = self
            .http
            .get(&url)
            .timeout(Duration::from_secs(LONG_POLL_TIMEOUT_SECS))
            .header("iLink-App-Id", ILINK_APP_ID)
            .header("iLink-App-ClientVersion", ILINK_APP_CLIENT_VERSION.to_string())
            .send();
        match result {
            Ok(response) => Self::parse_json("get_qrcode_status", response),
            Err(error) if error.is_timeout() => Ok(QrStatusResponse {
                status: "wait".to_string(),
                ..Default::default()
            }),
            Err(error) => Err(anyhow!("get_qrcode_status 请求失败: {error}")),
        }
    }

    /// 长轮询新消息；超时返回空消息列表，由调用方继续下一轮。
    pub fn get_updates(
        &self,
        cursor: &str,
        longpoll_timeout_ms: Option<u64>,
    ) -> Result<GetUpdatesResponse> {
        let timeout_secs = compute_poll_timeout_secs(longpoll_timeout_ms);
        let body = json!({
            "get_updates_buf": cursor,
            "base_info": BaseInfo::current(),
        });
        let result = self.post_raw(&self.base_url, "/ilink/bot/getupdates", &body, timeout_secs);
        match result {
            Ok(response) => Self::parse_json("getupdates", response),
            Err(error) if error.is_timeout() => Ok(GetUpdatesResponse::default()),
            Err(error) => Err(anyhow!("getupdates 请求失败: {error}")),
        }
    }

    pub fn send_message(&self, message: &WeixinMessage) -> Result<()> {
        let body = json!({
            "msg": message,
            "base_info": BaseInfo::current(),
        });
        let response = self
            .post_raw(&self.base_url, "/ilink/bot/sendmessage", &body, API_TIMEOUT_SECS)
            .map_err(|error| anyhow!("sendmessage 请求失败: {error}"))?;
        let status = response.status();
        let text = response.text().context("读取 sendmessage 响应失败")?;
        if !status.is_success() {
            bail!("sendmessage 返回 HTTP {status}: {}", snippet(&text));
        }
        parse_and_check_ack("sendmessage", &text)
    }

    pub fn get_config(&self, user_id: &str, context_token: &str) -> Result<Option<String>> {
        let body = json!({
            "ilink_user_id": user_id,
            "context_token": context_token,
            "base_info": BaseInfo::current(),
        });
        let response = self
            .post_raw(&self.base_url, "/ilink/bot/getconfig", &body, API_TIMEOUT_SECS)
            .map_err(|error| anyhow!("getconfig 请求失败: {error}"))?;
        let parsed: GetConfigResponse = Self::parse_json("getconfig", response)?;
        ensure_ack(
            "getconfig",
            parsed.ret,
            parsed.errcode,
            parsed.errmsg.as_deref(),
        )?;
        Ok(parsed
            .typing_ticket
            .map(|ticket| ticket.trim().to_string())
            .filter(|ticket| !ticket.is_empty()))
    }

    pub fn send_typing(&self, user_id: &str, typing_ticket: &str, typing: bool) -> Result<()> {
        let status = if typing {
            TYPING_STATUS_TYPING
        } else {
            TYPING_STATUS_CANCEL
        };
        let body = json!({
            "ilink_user_id": user_id,
            "typing_ticket": typing_ticket,
            "status": status,
            "base_info": BaseInfo::current(),
        });
        let response = self
            .post_raw(&self.base_url, "/ilink/bot/sendtyping", &body, API_TIMEOUT_SECS)
            .map_err(|error| anyhow!("sendtyping 请求失败: {error}"))?;
        let status_code = response.status();
        let text = response.text().context("读取 sendtyping 响应失败")?;
        if !status_code.is_success() {
            bail!("sendtyping 返回 HTTP {status_code}: {}", snippet(&text));
        }
        parse_and_check_ack("sendtyping", &text)
    }

    pub fn get_upload_url(&self, request: &GetUploadUrlRequest) -> Result<GetUploadUrlResponse> {
        let body = serde_json::to_value(request).context("序列化 getuploadurl 请求失败")?;
        let response = self
            .post_raw(&self.base_url, "/ilink/bot/getuploadurl", &body, API_TIMEOUT_SECS)
            .map_err(|error| anyhow!("getuploadurl 请求失败: {error}"))?;
        let parsed: GetUploadUrlResponse = Self::parse_json("getuploadurl", response)?;
        ensure_ack(
            "getuploadurl",
            parsed.ret,
            parsed.errcode,
            parsed.errmsg.as_deref(),
        )?;
        Ok(parsed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    fn text_item(text: &str) -> MessageItem {
        MessageItem {
            item_type: ITEM_TEXT,
            text_item: Some(TextItem {
                text: text.to_string(),
            }),
            ..Default::default()
        }
    }

    fn voice_item(text: Option<&str>) -> MessageItem {
        MessageItem {
            item_type: ITEM_VOICE,
            voice_item: Some(VoiceItem {
                text: text.map(str::to_string),
            }),
            ..Default::default()
        }
    }

    #[test]
    fn extract_text_prefers_text_items() {
        let items = vec![text_item("  你好  "), voice_item(Some("语音转写"))];
        assert_eq!(extract_text(&items), "你好");
    }

    #[test]
    fn extract_text_falls_back_to_voice_stt() {
        let items = vec![text_item("   "), voice_item(Some("  明天开会  "))];
        assert_eq!(extract_text(&items), "明天开会");
    }

    #[test]
    fn extract_text_empty_when_voice_has_no_stt() {
        let items = vec![voice_item(None), voice_item(Some("   "))];
        assert!(extract_text(&items).is_empty());
    }

    #[test]
    fn extract_text_joins_multiple_text_items() {
        let items = vec![text_item("第一行"), text_item("第二行")];
        assert_eq!(extract_text(&items), "第一行\n第二行");
    }

    #[test]
    fn build_text_message_wire_format() {
        let message = build_text_message("user-1", "ctx-1", "你好");
        let value = serde_json::to_value(&message).unwrap();
        assert_eq!(value["from_user_id"], "");
        assert_eq!(value["to_user_id"], "user-1");
        assert_eq!(value["message_type"], 2);
        assert_eq!(value["message_state"], 2);
        assert_eq!(value["context_token"], "ctx-1");
        let client_id = value["client_id"].as_str().unwrap();
        assert!(client_id.starts_with("jcode-weixin:"));
        let suffix = client_id.strip_prefix("jcode-weixin:").unwrap();
        let (millis, hex) = suffix.split_once('-').unwrap();
        assert!(millis.parse::<u64>().is_ok());
        assert_eq!(hex.len(), 8);
        assert!(hex.chars().all(|ch| ch.is_ascii_hexdigit()));
        assert_eq!(value["item_list"][0]["type"], 1);
        assert_eq!(value["item_list"][0]["text_item"]["text"], "你好");
    }

    #[test]
    fn build_image_message_wire_format() {
        let key_hex = "00112233445566778899aabbccddeeff";
        let message = build_image_message("user-1", "ctx-2", "enc-param", key_hex, 48);
        let value = serde_json::to_value(&message).unwrap();
        assert_eq!(value["message_type"], 2);
        assert_eq!(value["message_state"], 2);
        assert_eq!(value["context_token"], "ctx-2");
        assert_eq!(value["item_list"][0]["type"], 2);
        let image = &value["item_list"][0]["image_item"];
        assert_eq!(image["mid_size"], 48);
        let media = &image["media"];
        assert_eq!(media["encrypt_query_param"], "enc-param");
        assert_eq!(media["encrypt_type"], 1);
        // aes_key 是 32 位十六进制字符串的 Base64，而不是密钥原文的 Base64。
        let expected = STANDARD.encode(key_hex.as_bytes());
        assert_eq!(media["aes_key"], expected);
        let decoded = STANDARD.decode(expected).unwrap();
        assert_eq!(String::from_utf8(decoded).unwrap(), key_hex);
        assert_ne!(media["aes_key"], STANDARD.encode([0x00u8, 0x11, 0x22, 0x33]));
    }

    #[test]
    fn build_file_message_wire_format() {
        let key_hex = "ffeeddccbbaa99887766554433221100";
        let message = build_file_message("user-1", "ctx-3", "enc-file", key_hex, "报告.pdf", 1024);
        let value = serde_json::to_value(&message).unwrap();
        assert_eq!(value["message_type"], 2);
        assert_eq!(value["message_state"], 2);
        assert_eq!(value["context_token"], "ctx-3");
        assert_eq!(value["item_list"][0]["type"], 4);
        let file = &value["item_list"][0]["file_item"];
        assert_eq!(file["file_name"], "报告.pdf");
        assert_eq!(file["len"], "1024");
        let media = &file["media"];
        assert_eq!(media["encrypt_query_param"], "enc-file");
        assert_eq!(media["encrypt_type"], 1);
        assert_eq!(media["aes_key"], STANDARD.encode(key_hex.as_bytes()));
    }

    #[test]
    fn file_item_len_accepts_number_and_string() {
        let from_string: FileItem =
            serde_json::from_value(json!({ "len": "42", "file_name": "a.txt" })).unwrap();
        assert_eq!(from_string.len, "42");
        let from_number: FileItem =
            serde_json::from_value(json!({ "len": 42, "file_name": "a.txt" })).unwrap();
        assert_eq!(from_number.len, "42");
        let missing: FileItem = serde_json::from_value(json!({ "file_name": "a.txt" })).unwrap();
        assert_eq!(missing.len, "");
    }

    #[test]
    fn message_identity_prefers_message_id_then_client_id() {
        let mut message = WeixinMessage {
            client_id: "cid-1".into(),
            ..Default::default()
        };
        assert_eq!(message_identity(&message).as_deref(), Some("cid:cid-1"));
        message.message_id = Some(Value::from(1234567890123u64));
        assert_eq!(
            message_identity(&message).as_deref(),
            Some("id:1234567890123")
        );
        let empty = WeixinMessage::default();
        assert!(message_identity(&empty).is_none());
    }

    #[test]
    fn session_timeout_detects_both_fields() {
        let ret_timeout = GetUpdatesResponse {
            ret: Some(-14),
            ..Default::default()
        };
        let errcode_timeout = GetUpdatesResponse {
            errcode: Some(-14),
            ..Default::default()
        };
        let normal = GetUpdatesResponse {
            ret: Some(0),
            errcode: Some(0),
            ..Default::default()
        };
        assert!(is_session_timeout(&ret_timeout));
        assert!(is_session_timeout(&errcode_timeout));
        assert!(!is_session_timeout(&normal));
        assert!(api_error(&normal).is_none());
        assert!(api_error(&GetUpdatesResponse { ret: Some(-1), errmsg: Some("bad".into()), ..Default::default() }).is_some());
    }

    #[test]
    fn compute_poll_timeout_secs_adds_margin_and_clamps() {
        assert_eq!(compute_poll_timeout_secs(None), 50);
        assert_eq!(compute_poll_timeout_secs(Some(0)), 50);
        assert_eq!(compute_poll_timeout_secs(Some(5_000)), 50);
        assert_eq!(compute_poll_timeout_secs(Some(35_000)), 50);
        assert_eq!(compute_poll_timeout_secs(Some(40_000)), 55);
        assert_eq!(compute_poll_timeout_secs(Some(60_000)), 75);
        assert_eq!(compute_poll_timeout_secs(Some(100_000)), 115);
        assert_eq!(compute_poll_timeout_secs(Some(105_000)), 120);
        assert_eq!(compute_poll_timeout_secs(Some(200_000)), 120);
        assert_eq!(compute_poll_timeout_secs(Some(u64::MAX)), 120);
    }

    #[test]
    fn rate_limited_and_session_expired_match_either_field() {
        assert_eq!(ERR_RATE_LIMITED, -2);
        assert_eq!(ERR_SESSION_EXPIRED, -14);
        assert_eq!(SESSION_TIMEOUT_CODE, ERR_SESSION_EXPIRED);
        assert!(is_rate_limited(Some(-2), None));
        assert!(is_rate_limited(None, Some(-2)));
        assert!(is_rate_limited(Some(-2), Some(0)));
        assert!(!is_rate_limited(Some(0), Some(0)));
        assert!(!is_rate_limited(None, None));
        assert!(!is_rate_limited(Some(-14), None));
        assert!(is_session_expired(Some(-14), None));
        assert!(is_session_expired(None, Some(-14)));
        assert!(!is_session_expired(Some(-2), None));
        assert!(!is_session_expired(Some(0), Some(0)));
        assert!(!is_session_expired(None, None));
    }

    #[test]
    fn poll_backoff_secs_sequences_and_caps() {
        assert_eq!(poll_backoff_secs(0, false), 0);
        assert_eq!(poll_backoff_secs(0, true), 0);
        assert_eq!(poll_backoff_secs(1, false), 2);
        assert_eq!(poll_backoff_secs(2, false), 5);
        assert_eq!(poll_backoff_secs(3, false), 10);
        assert_eq!(poll_backoff_secs(4, false), 20);
        assert_eq!(poll_backoff_secs(5, false), 30);
        assert_eq!(poll_backoff_secs(99, false), 30);
        assert_eq!(poll_backoff_secs(1, true), 10);
        assert_eq!(poll_backoff_secs(2, true), 20);
        assert_eq!(poll_backoff_secs(3, true), 30);
        assert_eq!(poll_backoff_secs(99, true), 30);
    }

    #[test]
    fn session_expired_error_detects_code_and_phrases() {
        assert!(is_session_expired_error("sendmessage 返回错误 ret=-14 errcode=0"));
        assert!(is_session_expired_error("errcode=-14 errmsg=session expired"));
        assert!(is_session_expired_error("Session Expired"));
        assert!(is_session_expired_error("SESSION TIMEOUT"));
        assert!(is_session_expired_error("session_timeout"));
        assert!(!is_session_expired_error("ret=-2 errmsg=rate limited"));
        assert!(!is_session_expired_error("请求失败: connection refused"));
        assert!(!is_session_expired_error(""));
    }

    #[test]
    fn context_token_error_detects_token_anomalies() {
        assert!(is_context_token_error("context_token is empty"));
        assert!(is_context_token_error("invalid context token"));
        assert!(is_context_token_error("session not ready"));
        assert!(is_context_token_error("sendmessage 返回错误 ret=-2 errmsg=ContextToken"));
        // 单纯频控码 ret=-2/errcode=-2 不代表令牌异常，严禁据此清除有效令牌。
        assert!(!is_context_token_error("ret = -2"));
        assert!(!is_context_token_error("errcode=-2"));
        assert!(!is_context_token_error("ret=-2 errmsg=rate limited"));
        assert!(!is_context_token_error("ret=-1 errmsg=bad"));
        assert!(!is_context_token_error("ret=-14 errmsg=session expired"));
        assert!(!is_context_token_error(""));
    }

    #[test]
    fn send_ack_rejects_nonzero_ret_or_errcode() {
        assert!(parse_and_check_ack("sendmessage", "").is_ok());
        assert!(parse_and_check_ack("sendmessage", r#"{"ret":0,"errcode":0}"#).is_ok());
        assert!(parse_and_check_ack("sendmessage", r#"{}"#).is_ok());
        let expired = parse_and_check_ack(
            "sendmessage",
            r#"{"ret":-14,"errmsg":"session expired"}"#,
        )
        .unwrap_err()
        .to_string();
        assert!(expired.contains("ret=-14"), "{expired}");
        assert!(expired.contains("session expired"), "{expired}");
        let limited = parse_and_check_ack(
            "sendmessage",
            r#"{"ret":0,"errcode":-2,"errmsg":"too frequent"}"#,
        )
        .unwrap_err()
        .to_string();
        assert!(limited.contains("errcode=-2"), "{limited}");
        assert!(limited.contains("too frequent"), "{limited}");
        assert!(parse_and_check_ack("sendmessage", "not-json").is_err());
    }

    #[test]
    fn url_encode_escapes_reserved_bytes() {
        assert_eq!(url_encode("abc-_.~"), "abc-_.~");
        assert_eq!(url_encode("a b/c?d=e&f"), "a%20b%2Fc%3Fd%3De%26f");
        assert_eq!(url_encode("微信"), "%E5%BE%AE%E4%BF%A1");
    }

    #[test]
    fn uin_header_decodes_to_decimal_u32() {
        let header = uin_header_value();
        let decoded = STANDARD.decode(header).unwrap();
        let text = String::from_utf8(decoded).unwrap();
        assert!(text.chars().all(|ch| ch.is_ascii_digit()));
        assert!(text.parse::<u32>().is_ok());
    }

    #[test]
    fn normalize_base_url_handles_missing_scheme() {
        assert_eq!(normalize_base_url(""), FIXED_BASE_URL);
        assert_eq!(
            normalize_base_url("https://example.com/"),
            "https://example.com"
        );
        assert_eq!(
            normalize_base_url("example.com"),
            "https://example.com"
        );
    }

    #[test]
    fn inbound_message_deserializes() {
        let raw = json!({
            "message_id": 9007199254740993u64,
            "from_user_id": "owner-1",
            "to_user_id": "bot-1",
            "group_id": "",
            "message_type": 1,
            "message_state": 2,
            "context_token": "ctx-9",
            "item_list": [
                { "type": 1, "text_item": { "text": "hello" } },
                { "type": 2, "image_item": { "aeskey": "00112233445566778899aabbccddeeff", "media": { "encrypt_query_param": "p", "aes_key": "k" } } }
            ]
        });
        let message: WeixinMessage = serde_json::from_value(raw).unwrap();
        assert_eq!(message.from_user_id, "owner-1");
        assert_eq!(message.message_type, MSG_TYPE_USER);
        assert_eq!(message.context_token, "ctx-9");
        assert_eq!(extract_text(&message.item_list), "hello");
        let image = message.item_list[1].image_item.as_ref().unwrap();
        assert_eq!(image.aeskey, "00112233445566778899aabbccddeeff");
        assert_eq!(image.media.encrypt_query_param, "p");
    }
}
