//! Jcode 内核独立更新引擎（第二通道，与 OiiO 桌面端更新互不依赖）。
//!
//! 元数据为发布仓库 `desktop-latest/jcode-latest.json`；绝不调用上游
//! `jcode update`，也不指向 `1jehuang/jcode`。下载内核 zip 后先校验
//! SHA256 并试运行 `jcode --version`，目录可写且 exe 未被锁时原地原子替换
//! （保留 `.old`，失败回滚并写回 `kernel-manifest.json`）；Windows 下 exe
//! 被运行进程锁住时暂存到同目录 `.jcode-kernel-staged/`，由宿主进程在
//! 启动早期、拉起任何子进程前调用 [`apply_staged_kernel_update_if_present`]
//! 原子切入。
use anyhow::{Context, Result, bail, ensure};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::Read,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

/// 内核完整元数据 URL 覆盖环境变量（可为完整 jcode-latest.json URL 或基址）。
pub const OIIO_JCODE_RELEASES_URL_ENV: &str = "OIIO_JCODE_RELEASES_URL";
/// 本地内核清单文件名（与 exe 同目录）。
pub const KERNEL_MANIFEST_FILE: &str = "kernel-manifest.json";
const PROVENANCE_FILE: &str = "build-provenance.json";
/// 被锁定时暂存内核的目录名（与 exe 同目录）。
pub const KERNEL_STAGED_DIR: &str = ".jcode-kernel-staged";
const OLD_SUFFIX: &str = ".old";

const DEFAULT_KERNEL_BASE: &str = "https://github.com/esseener/oiio/releases/download";
const METADATA_LIMIT: u64 = 1024 * 1024;
const MAX_KERNEL_ARCHIVE: u64 = 1024 * 1024 * 1024;

pub fn kernel_executable_name() -> &'static str {
    if cfg!(windows) {
        "jcode.exe"
    } else {
        "jcode"
    }
}

fn bridge_executable_name() -> &'static str {
    if cfg!(windows) {
        "jcode-harness-api-bridge.exe"
    } else {
        "jcode-harness-api-bridge"
    }
}

fn allowed_download_url(raw: &str) -> bool {
    let raw = raw.trim();
    if raw.is_empty() || raw.chars().any(char::is_whitespace) || raw.contains("..") {
        return false;
    }
    let Some((scheme, rest)) = raw.split_once("://") else {
        // 相对路径（相对 releases 基址）允许，下载时再与基址拼接。
        return !raw.starts_with("//");
    };
    if scheme.eq_ignore_ascii_case("https") {
        return !rest.trim_matches('/').is_empty();
    }
    if scheme.eq_ignore_ascii_case("http") {
        let host = rest.split('/').next().unwrap_or_default();
        let host = host.split(':').next().unwrap_or_default();
        return host.eq_ignore_ascii_case("127.0.0.1") || host.eq_ignore_ascii_case("localhost");
    }
    false
}

fn looks_like_commit(token: &str) -> bool {
    (7..=40).contains(&token.len())
        && token.bytes().all(|b| b.is_ascii_hexdigit())
        && token.bytes().any(|b| b.is_ascii_digit())
}

/// 远端内核发布元数据，对应 `jcode-latest.json`。
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct KernelReleaseInfo {
    pub tag_name: String,
    pub oiio_version: String,
    pub version: String,
    pub commit: String,
    pub protocol_version: String,
    pub asset_name: String,
    pub download_url: String,
    pub sha256: String,
    pub size: u64,
}

fn json_string(value: &serde_json::Value, key: &str) -> String {
    match &value[key] {
        serde_json::Value::String(text) => text.trim().to_owned(),
        serde_json::Value::Number(number) => number.to_string(),
        _ => String::new(),
    }
}

impl KernelReleaseInfo {
    pub fn parse(bytes: &[u8]) -> Result<Self> {
        let value: serde_json::Value =
            serde_json::from_slice(bytes).context("Invalid jcode kernel release metadata")?;
        ensure!(value.is_object(), "Kernel release metadata must be an object");
        let size = match &value["size"] {
            serde_json::Value::Number(number) => number.as_u64().unwrap_or(0),
            serde_json::Value::String(text) => text.trim().parse().unwrap_or(0),
            _ => 0,
        };
        let info = Self {
            tag_name: json_string(&value, "tag_name"),
            oiio_version: json_string(&value, "oiio_version"),
            version: json_string(&value, "version"),
            commit: json_string(&value, "commit").to_ascii_lowercase(),
            protocol_version: json_string(&value, "protocol_version"),
            asset_name: json_string(&value, "asset_name"),
            download_url: json_string(&value, "download_url"),
            sha256: json_string(&value, "sha256").to_ascii_lowercase(),
            size,
        };
        info.validate()?;
        Ok(info)
    }

    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.tag_name.starts_with("desktop-v") && self.tag_name.len() > "desktop-v".len(),
            "Kernel release tag_name is empty or invalid"
        );
        if !self.oiio_version.is_empty() {
            ensure!(
                self.tag_name == format!("desktop-v{}", self.oiio_version),
                "Kernel release tag_name does not match oiio_version"
            );
        }
        ensure!(!self.version.trim().is_empty(), "Kernel release version is empty");
        ensure!(
            looks_like_commit(&self.commit),
            "Kernel release commit is empty or invalid"
        );
        ensure!(
            !self.asset_name.is_empty()
                && !self.asset_name.contains('/')
                && !self.asset_name.contains('\\')
                && self.asset_name != "..",
            "Kernel release asset_name is empty or invalid"
        );
        ensure!(
            allowed_download_url(&self.download_url),
            "Kernel release download_url is empty or unsafe"
        );
        ensure!(
            self.sha256.len() == 64 && self.sha256.bytes().all(|b| b.is_ascii_hexdigit()),
            "Kernel release sha256 is missing or invalid"
        );
        Ok(())
    }

    pub fn is_valid(&self) -> bool {
        self.validate().is_ok()
    }

    pub fn to_manifest_json(&self) -> String {
        let value = serde_json::json!({
            "tag_name": self.tag_name,
            "oiio_version": self.oiio_version,
            "version": self.version,
            "commit": self.commit,
            "protocol_version": self.protocol_version,
            "asset_name": self.asset_name,
            "download_url": self.download_url,
            "sha256": self.sha256,
            "size": self.size,
        });
        format!("{value}\n")
    }

    /// 下载 URL 候选：绝对 URL 直接用；相对路径拼到各 releases 基址。
    pub fn resolved_download_urls(&self) -> Vec<String> {
        if self.download_url.contains("://") {
            return vec![self.download_url.clone()];
        }
        candidate_kernel_latest_urls()
            .iter()
            .filter_map(|meta| {
                let base = meta.strip_suffix("/desktop-latest/jcode-latest.json")?;
                Some(format!("{base}/{}", self.download_url.trim_start_matches('/')))
            })
            .collect()
    }
}

/// 本地已装内核版本（来自清单或 `jcode --version` 探测）。
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct LocalKernelVersion {
    pub version: String,
    pub commit: String,
    pub protocol_version: String,
    pub executable: Option<PathBuf>,
}

impl LocalKernelVersion {
    pub fn is_empty(&self) -> bool {
        self.version.is_empty() && self.commit.is_empty()
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum KernelApplyOutcome {
    UpToDate,
    Applied { version: String, commit: String },
    StagedForRestart {
        version: String,
        commit: String,
        staged_dir: PathBuf,
    },
}

fn kernel_url_from_base(base: &str) -> String {
    let base = base.trim().trim_end_matches('/');
    if base.ends_with("jcode-latest.json") {
        base.to_owned()
    } else {
        format!("{base}/desktop-latest/jcode-latest.json")
    }
}

/// 纯函数版候选 URL 列表（便于单测）：显式 URL 优先，其次镜像，最后默认频道。
pub fn candidate_kernel_latest_urls_from(
    explicit: Option<&str>,
    mirrors: Option<&str>,
    default_base: &str,
) -> Vec<String> {
    let mut urls = Vec::new();
    let mut push = |url: String| {
        if !urls.contains(&url) {
            urls.push(url);
        }
    };
    if let Some(raw) = explicit.map(str::trim).filter(|raw| !raw.is_empty()) {
        if allowed_download_url(raw) {
            push(kernel_url_from_base(raw));
        }
    }
    if let Some(raw) = mirrors {
        for mirror in raw.split(',') {
            let mirror = mirror.trim();
            if !mirror.is_empty() && allowed_download_url(mirror) {
                push(kernel_url_from_base(mirror));
            }
        }
    }
    push(kernel_url_from_base(default_base));
    urls
}

pub fn candidate_kernel_latest_urls() -> Vec<String> {
    let explicit = std::env::var(OIIO_JCODE_RELEASES_URL_ENV).ok();
    let mirrors = std::env::var(crate::release::OIIO_RELEASES_MIRRORS_ENV)
        .ok()
        .or_else(|| std::env::var(crate::release::RELEASES_MIRRORS_ENV).ok());
    candidate_kernel_latest_urls_from(explicit.as_deref(), mirrors.as_deref(), DEFAULT_KERNEL_BASE)
}

/// 拉取远端最新内核元数据（依次尝试候选 URL，校验完整后才返回）。
pub fn fetch_latest_kernel() -> Result<KernelReleaseInfo> {
    let client = crate::release::client_with_timeouts(
        "OiiO-Kernel-Check",
        crate::release::METADATA_CONNECT_TIMEOUT,
        crate::release::METADATA_TIMEOUT,
    )?;
    let mut last_error: Option<anyhow::Error> = None;
    for url in candidate_kernel_latest_urls() {
        match fetch_kernel_metadata(&client, &url) {
            Ok(info) => return Ok(info),
            Err(error) => last_error = Some(error),
        }
    }
    match last_error {
        Some(error) => Err(error),
        None => bail!("No kernel release candidate URLs configured"),
    }
}

fn fetch_kernel_metadata(
    client: &reqwest::blocking::Client,
    url: &str,
) -> Result<KernelReleaseInfo> {
    let response = client
        .get(url)
        .send()
        .context("Checking latest jcode kernel release")?;
    let status = response.status().as_u16();
    if crate::release::is_rate_limited_http_status(status) {
        bail!("Jcode kernel release request was rate limited (HTTP {status}); please retry later");
    }
    ensure!(
        response.status().is_success(),
        "Jcode kernel release request failed: HTTP {status}"
    );
    ensure!(
        response.content_length().is_none_or(|size| size <= METADATA_LIMIT),
        "Kernel release metadata exceeds safety size limit"
    );
    let mut bytes = Vec::new();
    response
        .take(METADATA_LIMIT + 1)
        .read_to_end(&mut bytes)
        .context("Reading jcode kernel release metadata")?;
    ensure!(
        bytes.len() as u64 <= METADATA_LIMIT,
        "Kernel release metadata exceeds safety size limit"
    );
    KernelReleaseInfo::parse(&bytes)
}

/// 解析 `jcode --version` 输出中的版本与短 commit。
pub fn parse_kernel_version_output(text: &str, executable: Option<PathBuf>) -> LocalKernelVersion {
    let mut version = String::new();
    let mut commit = String::new();
    for token in text.split(|c: char| !(c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '+')) {
        let token = token.trim_matches(['.', '-', '+']);
        if token.is_empty() {
            continue;
        }
        let stripped = token.strip_prefix('v').unwrap_or(token);
        let digits = stripped.matches('.').count();
        if version.is_empty()
            && digits >= 2
            && stripped.chars().next().is_some_and(|c| c.is_ascii_digit())
            && stripped.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '+'))
        {
            version = stripped.to_owned();
            continue;
        }
        let lowered = token.to_ascii_lowercase();
        if commit.is_empty() && looks_like_commit(&lowered) {
            commit = lowered;
        }
    }
    LocalKernelVersion {
        version,
        commit,
        protocol_version: String::new(),
        executable,
    }
}

/// 后台试运行同目录 `jcode --version` 探测本地内核（调用方需在后台线程调用）。
pub fn probe_local_kernel_version(executable: &Path) -> Option<LocalKernelVersion> {
    if !executable.is_file() {
        return None;
    }
    let output = Command::new(executable)
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let parsed = parse_kernel_version_output(&text, Some(executable.to_path_buf()));
    (!parsed.is_empty()).then_some(parsed)
}

fn parse_local_manifest(bytes: &[u8], executable: Option<PathBuf>) -> LocalKernelVersion {
    let mut local = LocalKernelVersion {
        executable,
        ..Default::default()
    };
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(bytes) else {
        return local;
    };
    let commit = json_string(&value, "commit");
    let commit = if commit.is_empty() {
        json_string(&value, "jcode_commit")
    } else {
        commit
    };
    if looks_like_commit(&commit.to_ascii_lowercase()) {
        local.commit = commit.to_ascii_lowercase();
    }
    let version_raw = {
        let direct = json_string(&value, "version");
        if direct.is_empty() {
            let output = json_string(&value, "jcode_version_output");
            let parsed = parse_kernel_version_output(&output, None);
            if !parsed.version.is_empty() {
                parsed.version
            } else {
                json_string(&value, "jcode_version")
            }
        } else {
            direct
        }
    };
    let parsed = parse_kernel_version_output(&version_raw, None);
    local.version = if parsed.version.is_empty() {
        version_raw.trim().trim_start_matches('v').to_owned()
    } else {
        parsed.version
    };
    let protocol = json_string(&value, "protocol_version");
    local.protocol_version = if protocol.is_empty() {
        json_string(&value, "protocol")
    } else {
        protocol
    };
    local
}

/// 读取 `dir` 下的本地内核版本：优先 `kernel-manifest.json`，其次
/// `build-provenance.json`，清单不完整时试运行同目录内核 exe。
pub fn detect_local_kernel_version_in(dir: &Path) -> LocalKernelVersion {
    let executable = dir.join(kernel_executable_name());
    let executable = executable.is_file().then_some(executable);
    for name in [KERNEL_MANIFEST_FILE, PROVENANCE_FILE] {
        if let Ok(bytes) = fs::read(dir.join(name)) {
            let local = parse_local_manifest(&bytes, executable.clone());
            if !local.commit.is_empty() && !local.version.is_empty() {
                return local;
            }
            if executable.is_some() {
                if let Some(probed) = probe_local_kernel_version(executable.as_ref().unwrap()) {
                    return LocalKernelVersion {
                        version: if local.version.is_empty() {
                            probed.version
                        } else {
                            local.version
                        },
                        commit: if local.commit.is_empty() {
                            probed.commit
                        } else {
                            local.commit
                        },
                        protocol_version: local.protocol_version,
                        executable: probed.executable,
                    };
                }
            }
            if !local.is_empty() {
                return local;
            }
        }
    }
    if let Some(executable) = &executable {
        if let Some(probed) = probe_local_kernel_version(executable) {
            return probed;
        }
    }
    LocalKernelVersion {
        executable,
        ..Default::default()
    }
}

pub fn current_kernel_dir() -> Option<PathBuf> {
    std::env::current_exe()
        .ok()
        .and_then(|path| path.parent().map(Path::to_path_buf))
}

/// 探测当前进程同目录的本地内核版本（可能试运行 `jcode --version`，
/// 调用方应放在后台线程，不要阻塞 UI）。
pub fn detect_local_kernel_version() -> Option<LocalKernelVersion> {
    let dir = current_kernel_dir()?;
    let local = detect_local_kernel_version_in(&dir);
    (!local.is_empty()).then_some(local)
}

/// 内核是否应更新：commit 与 tag/version 任一领先即更新；空/非法远端元数据拒绝。
pub fn is_kernel_update_available(local: &LocalKernelVersion, remote: &KernelReleaseInfo) -> bool {
    if !remote.is_valid() {
        return false;
    }
    let remote_commit = remote.commit.to_ascii_lowercase();
    let local_commit = local.commit.to_ascii_lowercase();
    if !remote_commit.is_empty() && !local_commit.is_empty() {
        return remote_commit != local_commit;
    }
    let remote_version = parse_kernel_version_output(&remote.version, None).version;
    let remote_version = if remote_version.is_empty() {
        remote.version.trim().trim_start_matches('v').to_owned()
    } else {
        remote_version
    };
    let local_version = parse_kernel_version_output(&local.version, None).version;
    let local_version = if local_version.is_empty() {
        local.version.trim().trim_start_matches('v').to_owned()
    } else {
        local_version
    };
    if local_version.is_empty() {
        return !remote_version.is_empty();
    }
    match (
        semver::Version::parse(&remote_version),
        semver::Version::parse(&local_version),
    ) {
        (Ok(remote_v), Ok(local_v)) => crate::release::is_newer(&remote_v, &local_v),
        _ => remote_version != local_version,
    }
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

pub fn verify_sha256(bytes: &[u8], expected: &str) -> Result<()> {
    let expected = expected.trim().to_ascii_lowercase();
    ensure!(
        expected.len() == 64 && expected.bytes().all(|b| b.is_ascii_hexdigit()),
        "Expected SHA-256 is missing or invalid"
    );
    ensure!(
        sha256_hex(bytes) == expected,
        "Jcode kernel archive SHA-256 mismatch. Nothing was installed"
    );
    Ok(())
}

pub fn verify_sha256_file(path: &Path, expected: &str) -> Result<()> {
    let expected = expected.trim().to_ascii_lowercase();
    ensure!(
        expected.len() == 64 && expected.bytes().all(|b| b.is_ascii_hexdigit()),
        "Expected SHA-256 is missing or invalid"
    );
    let mut file = File::open(path).context("Opening downloaded jcode kernel archive")?;
    let mut hash = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let count = file.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        hash.update(&buffer[..count]);
    }
    ensure!(
        format!("{:x}", hash.finalize()) == expected,
        "Jcode kernel archive SHA-256 mismatch. Nothing was installed"
    );
    Ok(())
}

/// 校验文件头是当前平台的可执行格式（Windows: MZ/PE；Unix: ELF 或 Mach-O）。
fn ensure_executable_header(path: &Path) -> Result<()> {
    use std::io::Read as _;
    let mut magic = [0u8; 4];
    let read = fs::File::open(path)
        .and_then(|mut file| file.read(&mut magic))
        .unwrap_or(0);
    #[cfg(windows)]
    {
        ensure!(
            read >= 2 && &magic[..2] == b"MZ",
            "The downloaded jcode kernel is not a valid Windows executable"
        );
    }
    #[cfg(unix)]
    {
        let is_elf = read >= 4 && magic == [0x7f, b'E', b'L', b'F'];
        let is_mach_o = read >= 4
            && (magic == [0xfe, 0xed, 0xfa, 0xce]
                || magic == [0xfe, 0xed, 0xfa, 0xcf]
                || magic == [0xce, 0xfa, 0xed, 0xfe]
                || magic == [0xcf, 0xfa, 0xed, 0xfe]);
        ensure!(
            is_elf || is_mach_o,
            "The downloaded jcode kernel is not a valid executable"
        );
    }
    #[cfg(not(any(windows, unix)))]
    {
        let _ = read;
    }
    Ok(())
}

fn smoke_test_kernel(executable: &Path) -> Result<()> {
    // 先校验文件头再试运行：无效可执行文件（如损坏/伪造的下载内容）
    // 直接拒绝，避免在某些平台上 spawn 这类文件时阻塞或行为不定。
    ensure_executable_header(executable)?;
    let mut child = Command::new(executable)
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .context("The downloaded jcode kernel could not start")?;
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if child.try_wait()?.is_some() {
            break;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            bail!("The downloaded jcode kernel did not report its version within 15s");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let output = child.wait_with_output()?;
    ensure!(
        output.status.success(),
        "The downloaded jcode kernel reported an unexpected result"
    );
    Ok(())
}

const KERNEL_ZIP_FILES: [&str; 5] = [
    "jcode.exe",
    "jcode",
    "jcode-harness-api-bridge.exe",
    "jcode-harness-api-bridge",
    "kernel-manifest.json",
];

/// 解压内核 zip 到 `destination`：只接受根下（或单层顶层目录下）的白名单文件。
fn extract_kernel_zip(bytes: &[u8], destination: &Path) -> Result<String> {
    let cursor = std::io::Cursor::new(bytes);
    let mut archive = zip::ZipArchive::new(cursor).context("Reading jcode kernel archive")?;
    let mut seen = std::collections::HashSet::new();
    let mut total = 0u64;
    let mut exe_name: Option<String> = None;
    for index in 0..archive.len() {
        let mut entry = archive.by_index(index)?;
        let raw = entry.name().replace('\\', "/");
        if entry.is_dir() {
            ensure!(
                raw.trim_matches('/').matches('/').count() == 0 || raw.ends_with('/'),
                "Jcode kernel archive contains an unexpected directory"
            );
            continue;
        }
        ensure!(
            !entry.is_symlink() && entry.is_file(),
            "Jcode kernel archive links and special files are forbidden"
        );
        let parts: Vec<&str> = raw.split('/').filter(|part| !part.is_empty()).collect();
        ensure!(
            parts.len() == 1 || parts.len() == 2,
            "Jcode kernel archive contains an unexpected path: {raw}"
        );
        ensure!(
            !parts.iter().any(|part| *part == ".." || *part == "."),
            "Jcode kernel archive contains a traversal path"
        );
        let name = parts[parts.len() - 1];
        ensure!(
            KERNEL_ZIP_FILES.contains(&name),
            "Jcode kernel archive contains an unexpected file: {name}"
        );
        ensure!(seen.insert(name.to_owned()), "Jcode kernel archive contains duplicate files");
        let size = entry.size();
        total = total.checked_add(size).context("Jcode kernel archive size overflow")?;
        ensure!(
            size > 0 && total <= MAX_KERNEL_ARCHIVE,
            "Jcode kernel archive file size exceeds safety limits or is empty"
        );
        let mut output = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(destination.join(name))
            .context("Creating staged jcode kernel file")?;
        let copied = std::io::copy(&mut (&mut entry).take(size + 1), &mut output)?;
        ensure!(copied == size, "Truncated jcode kernel archive file");
        output.sync_all()?;
        if name == "jcode.exe" || name == "jcode" {
            exe_name = Some(name.to_owned());
        }
    }
    let _ = seen;
    exe_name.context("Jcode kernel archive is missing jcode executable")
}

fn write_manifest_atomic(dir: &Path, remote: &KernelReleaseInfo) -> Result<()> {
    let temp = dir.join(".kernel-manifest.tmp");
    fs::write(&temp, remote.to_manifest_json()).context("Writing kernel manifest")?;
    fs::rename(&temp, dir.join(KERNEL_MANIFEST_FILE)).context("Installing kernel manifest")?;
    Ok(())
}

/// 备份现行 `kernel-manifest.json` 的原始字节（不存在时为 None），供切换失败回滚。
fn backup_kernel_manifest(dir: &Path) -> Option<Vec<u8>> {
    fs::read(dir.join(KERNEL_MANIFEST_FILE)).ok()
}

/// 回滚清单：有备份则原子写回旧字节，无备份（原先无清单）则删除新清单。
/// 路径为目录等不可写情形下尽力而为，不让回滚本身掩盖原始错误。
fn restore_kernel_manifest(dir: &Path, backup: &Option<Vec<u8>>) {
    let target = dir.join(KERNEL_MANIFEST_FILE);
    match backup {
        Some(bytes) => {
            let temp = dir.join(".kernel-manifest.tmp");
            if fs::write(&temp, bytes).is_ok() {
                let _ = fs::rename(&temp, &target);
            }
        }
        None => {
            let _ = fs::remove_file(&target);
        }
    }
}

fn stage_extracted(dir: &Path, extracted: &Path, remote: &KernelReleaseInfo) -> Result<PathBuf> {
    let staged = dir.join(KERNEL_STAGED_DIR);
    if staged.exists() {
        fs::remove_dir_all(&staged).context("Clearing previously staged jcode kernel")?;
    }
    fs::create_dir_all(&staged).context("Creating staged jcode kernel directory")?;
    let exe_name = kernel_executable_name();
    let source_exe = if extracted.join(exe_name).is_file() {
        exe_name.to_owned()
    } else if extracted.join("jcode.exe").is_file() {
        "jcode.exe".to_owned()
    } else {
        "jcode".to_owned()
    };
    fs::copy(extracted.join(&source_exe), staged.join(exe_name))
        .context("Staging downloaded jcode kernel executable")?;
    let bridge = bridge_executable_name();
    if extracted.join(bridge).is_file() {
        fs::copy(extracted.join(bridge), staged.join(bridge))
            .context("Staging downloaded jcode kernel bridge")?;
    }
    fs::write(staged.join(KERNEL_MANIFEST_FILE), remote.to_manifest_json())
        .context("Staging jcode kernel manifest")?;
    Ok(staged)
}

fn rollback_swapped(dir: &Path) {
    for name in [kernel_executable_name(), bridge_executable_name()] {
        let live = dir.join(name);
        let backup = dir.join(format!("{name}{OLD_SUFFIX}"));
        if backup.exists() {
            let _ = fs::remove_file(&live);
            let _ = fs::rename(&backup, &live);
        }
    }
}

/// 校验 SHA 后解压、试运行，并按可写/锁定情况原地替换或暂存。
pub fn apply_kernel_archive_in(
    dir: &Path,
    archive_bytes: &[u8],
    remote: &KernelReleaseInfo,
) -> Result<KernelApplyOutcome> {
    apply_kernel_archive_in_with_options(dir, archive_bytes, remote, true, false)
}

pub(crate) fn apply_kernel_archive_in_with_options(
    dir: &Path,
    archive_bytes: &[u8],
    remote: &KernelReleaseInfo,
    smoke: bool,
    force_stage: bool,
) -> Result<KernelApplyOutcome> {
    remote.validate()?;
    ensure!(
        remote.size == 0 || remote.size == archive_bytes.len() as u64,
        "Jcode kernel archive size mismatch. Nothing was installed"
    );
    verify_sha256(archive_bytes, &remote.sha256)?;
    if let Some(diagnosis) = crate::portable::writable_diagnosis(dir) {
        bail!("{diagnosis}");
    }
    let staging = tempfile::tempdir_in(dir).context("Creating jcode kernel staging directory")?;
    let exe_entry = extract_kernel_zip(archive_bytes, staging.path())?;
    let staged_exe = staging.path().join(&exe_entry);
    if smoke {
        smoke_test_kernel(&staged_exe)?;
    }
    if force_stage {
        let staged_dir = stage_extracted(dir, staging.path(), remote)?;
        return Ok(KernelApplyOutcome::StagedForRestart {
            version: remote.version.clone(),
            commit: remote.commit.clone(),
            staged_dir,
        });
    }
    let exe_name = kernel_executable_name();
    let live_exe = dir.join(exe_name);
    // Windows 下运行中的 exe 被锁时 rename 失败 -> 暂存待下次启动切换。
    if live_exe.exists() {
        let backup = dir.join(format!("{exe_name}{OLD_SUFFIX}"));
        let _ = fs::remove_file(&backup);
        if fs::rename(&live_exe, &backup).is_err() {
            let staged_dir = stage_extracted(dir, staging.path(), remote)?;
            return Ok(KernelApplyOutcome::StagedForRestart {
                version: remote.version.clone(),
                commit: remote.commit.clone(),
                staged_dir,
            });
        }
    }
    let manifest_backup = backup_kernel_manifest(dir);
    let swapped = (|| -> Result<()> {
        fs::copy(&staged_exe, &live_exe).context("Installing updated jcode kernel executable")?;
        let bridge = bridge_executable_name();
        if staging.path().join(bridge).is_file() {
            let live_bridge = dir.join(bridge);
            if live_bridge.exists() {
                let backup = dir.join(format!("{bridge}{OLD_SUFFIX}"));
                let _ = fs::remove_file(&backup);
                fs::rename(&live_bridge, &backup)
                    .context("Setting aside previous jcode kernel bridge")?;
            }
            fs::copy(staging.path().join(bridge), &live_bridge)
                .context("Installing updated jcode kernel bridge")?;
        }
        if smoke {
            smoke_test_kernel(&live_exe)?;
        }
        write_manifest_atomic(dir, remote)?;
        Ok(())
    })();
    if let Err(error) = swapped {
        rollback_swapped(dir);
        restore_kernel_manifest(dir, &manifest_backup);
        return Err(error.context("The previous jcode kernel was kept"));
    }
    Ok(KernelApplyOutcome::Applied {
        version: remote.version.clone(),
        commit: remote.commit.clone(),
    })
}

/// 把 `.jcode-kernel-staged/` 中的内核原子切入 `dir`（启动早期、任何子进程
/// 拉起前调用）。失败自动回滚到 `.old` 备份并保留暂存目录待下次重试。
pub fn apply_staged_kernel_update_in(dir: &Path) -> Result<Option<KernelApplyOutcome>> {
    apply_staged_kernel_update_in_with_smoke(dir, true)
}

pub(crate) fn apply_staged_kernel_update_in_with_smoke(
    dir: &Path,
    smoke: bool,
) -> Result<Option<KernelApplyOutcome>> {
    let staged = dir.join(KERNEL_STAGED_DIR);
    let exe_name = kernel_executable_name();
    let staged_exe = staged.join(exe_name);
    if !staged_exe.is_file() {
        if staged.exists() {
            let _ = fs::remove_dir_all(&staged);
        }
        return Ok(None);
    }
    if smoke {
        smoke_test_kernel(&staged_exe)?;
    }
    let remote = fs::read(staged.join(KERNEL_MANIFEST_FILE))
        .ok()
        .and_then(|bytes| KernelReleaseInfo::parse(&bytes).ok());
    let version = remote.as_ref().map_or_else(String::new, |r| r.version.clone());
    let commit = remote.as_ref().map_or_else(String::new, |r| r.commit.clone());
    let live_exe = dir.join(exe_name);
    let backup = dir.join(format!("{exe_name}{OLD_SUFFIX}"));
    let mut had_live = false;
    if live_exe.exists() {
        let _ = fs::remove_file(&backup);
        fs::rename(&live_exe, &backup)
            .context("Setting aside current jcode kernel before staged switch")?;
        had_live = true;
    }
    let manifest_backup = backup_kernel_manifest(dir);
    let swapped = (|| -> Result<()> {
        fs::copy(&staged_exe, &live_exe).context("Installing staged jcode kernel executable")?;
        let bridge = bridge_executable_name();
        let staged_bridge = staged.join(bridge);
        if staged_bridge.is_file() {
            let live_bridge = dir.join(bridge);
            if live_bridge.exists() {
                let bridge_backup = dir.join(format!("{bridge}{OLD_SUFFIX}"));
                let _ = fs::remove_file(&bridge_backup);
                fs::rename(&live_bridge, &bridge_backup)
                    .context("Setting aside current jcode kernel bridge")?;
            }
            fs::copy(&staged_bridge, &live_bridge)
                .context("Installing staged jcode kernel bridge")?;
        }
        // 先对切入后的 live exe 做 smoke，仅通过后才写入新清单，避免回滚后
        // 旧内核配新清单导致 detect 误报已更新。
        if smoke {
            smoke_test_kernel(&live_exe)?;
        }
        let staged_manifest = staged.join(KERNEL_MANIFEST_FILE);
        if staged_manifest.is_file() {
            let temp = dir.join(".kernel-manifest.tmp");
            fs::copy(&staged_manifest, &temp).context("Writing staged kernel manifest")?;
            fs::rename(&temp, dir.join(KERNEL_MANIFEST_FILE))
                .context("Installing staged kernel manifest")?;
        }
        Ok(())
    })();
    if let Err(error) = swapped {
        let _ = fs::remove_file(&live_exe);
        if had_live && backup.exists() {
            let _ = fs::rename(&backup, &live_exe);
        }
        // bridge 与清单同步回滚（原先无清单则删除新清单）。
        rollback_swapped(dir);
        restore_kernel_manifest(dir, &manifest_backup);
        return Err(error.context("The previous jcode kernel was kept"));
    }
    let _ = fs::remove_dir_all(&staged);
    Ok(Some(KernelApplyOutcome::Applied { version, commit }))
}

/// 启动早期切入暂存内核（由 `src/main.rs` 在拉起任何子进程前调用）。
pub fn apply_staged_kernel_update_if_present() -> Result<Option<KernelApplyOutcome>> {
    match current_kernel_dir() {
        Some(dir) => apply_staged_kernel_update_in(&dir),
        None => Ok(None),
    }
}

/// 完整流程：探测本地 -> 拉远端元数据 -> 有新版才下载 -> 校验 -> 应用/暂存。
/// 绝不调用上游 `jcode update`。
pub fn download_and_apply_kernel_update() -> Result<KernelApplyOutcome> {
    let dir = current_kernel_dir().context("Locating the jcode kernel directory")?;
    download_and_apply_kernel_update_in(&dir)
}

pub fn download_and_apply_kernel_update_in(dir: &Path) -> Result<KernelApplyOutcome> {
    let local = detect_local_kernel_version_in(dir);
    let remote = fetch_latest_kernel()?;
    if !is_kernel_update_available(&local, &remote) {
        return Ok(KernelApplyOutcome::UpToDate);
    }
    let urls = remote.resolved_download_urls();
    ensure!(!urls.is_empty(), "Jcode kernel download_url is empty");
    let client = crate::release::client("OiiO-Kernel-Download", crate::release::DOWNLOAD_TIMEOUT)?;
    let mut last_error: Option<anyhow::Error> = None;
    for url in &urls {
        let mut bytes: Vec<u8> = Vec::new();
        match crate::archive::download(&client, url, &mut bytes, MAX_KERNEL_ARCHIVE) {
            Ok(()) => {
                return apply_kernel_archive_in(dir, &bytes, &remote);
            }
            Err(error) => last_error = Some(error),
        }
    }
    match last_error {
        Some(error) => Err(error),
        None => bail!("Jcode kernel download failed"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn remote_info(archive: &[u8]) -> KernelReleaseInfo {
        KernelReleaseInfo {
            tag_name: "desktop-v0.8.3-cn.28".into(),
            oiio_version: "0.8.3-cn.28".into(),
            version: "jcode 1.11.0 (eb5ba33)".into(),
            commit: "eb5ba33c1d5cb9712aa3c30d79e34a47f04126e7".into(),
            protocol_version: "1".into(),
            asset_name: "jcode-kernel-windows-x86_64-0.8.3-cn.28.zip".into(),
            download_url: "https://github.com/esseener/oiio/releases/download/desktop-v0.8.3-cn.28/jcode-kernel-windows-x86_64-0.8.3-cn.28.zip".into(),
            sha256: sha256_hex(archive),
            size: archive.len() as u64,
        }
    }

    fn kernel_zip(exe_bytes: &[u8], bridge: Option<&[u8]>) -> Vec<u8> {
        use std::io::{Seek, Write as _};
        let mut file = tempfile::tempfile().unwrap();
        {
            let mut writer = zip::ZipWriter::new(&mut file);
            let options = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Deflated);
            writer
                .start_file(kernel_executable_name(), options)
                .unwrap();
            writer.write_all(exe_bytes).unwrap();
            if let Some(bridge) = bridge {
                writer
                    .start_file(bridge_executable_name(), options)
                    .unwrap();
                writer.write_all(bridge).unwrap();
            }
            writer.start_file(KERNEL_MANIFEST_FILE, options).unwrap();
            writer.write_all(b"{}").unwrap();
            writer.finish().unwrap();
        }
        file.seek(std::io::SeekFrom::Start(0)).unwrap();
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes).unwrap();
        bytes
    }

    fn local(version: &str, commit: &str) -> LocalKernelVersion {
        LocalKernelVersion {
            version: version.into(),
            commit: commit.into(),
            protocol_version: String::new(),
            executable: None,
        }
    }

    #[test]
    fn parses_full_kernel_metadata_and_rejects_invalid() {
        let archive = b"kernel-bytes";
        let remote = remote_info(archive);
        let parsed = KernelReleaseInfo::parse(remote.to_manifest_json().as_bytes()).unwrap();
        assert_eq!(parsed.tag_name, "desktop-v0.8.3-cn.28");
        assert_eq!(parsed.oiio_version, "0.8.3-cn.28");
        assert_eq!(parsed.commit, remote.commit);
        assert_eq!(parsed.sha256, remote.sha256);
        assert_eq!(parsed.size, remote.size as u64);
        assert_eq!(parsed.asset_name, remote.asset_name);
        // defaults never point at upstream 1jehuang/jcode
        for url in candidate_kernel_latest_urls_from(None, None, DEFAULT_KERNEL_BASE) {
            assert!(url.contains("esseener/oiio"), "{url}");
            assert!(!url.contains("1jehuang"), "{url}");
        }
        assert_eq!(OIIO_JCODE_RELEASES_URL_ENV, "OIIO_JCODE_RELEASES_URL");
        for bad in [
            r#"{"tag_name":""}"#,
            r#"{"tag_name":"desktop-v1","version":"1","commit":"","asset_name":"a.zip","download_url":"https://example.com/a.zip","sha256":"zzzz"}"#,
            r#"{"tag_name":"desktop-v1","oiio_version":"2","version":"1","commit":"eb5ba33c1d5cb9712aa3c30d79e34a47f04126e7","asset_name":"a.zip","download_url":"https://example.com/a.zip","sha256":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}"#,
            r#"{"tag_name":"desktop-v1","version":"1","commit":"eb5ba33c1d5cb9712aa3c30d79e34a47f04126e7","asset_name":"../a.zip","download_url":"https://example.com/a.zip","sha256":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}"#,
            r#"{"tag_name":"desktop-v1","version":"1","commit":"eb5ba33c1d5cb9712aa3c30d79e34a47f04126e7","asset_name":"a.zip","download_url":"http://example.com/a.zip","sha256":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}"#,
        ] {
            assert!(KernelReleaseInfo::parse(bad.as_bytes()).is_err(), "{bad}");
        }
    }

    #[test]
    fn compares_by_commit_then_version_and_rejects_empty_remote() {
        let remote = remote_info(b"x");
        let same = local("jcode 1.11.0", &remote.commit);
        assert!(!is_kernel_update_available(&same, &remote));
        // 同 commit 时版本号文案差异也不算更新（commit 权威）。
        assert!(!is_kernel_update_available(
            &local("whatever", &remote.commit.to_uppercase()),
            &remote
        ));
        let older_commit = local("jcode 1.11.0", "0000000000000000000000000000000000000001");
        assert!(is_kernel_update_available(&older_commit, &remote));
        // 无 commit 时按版本比较。
        assert!(is_kernel_update_available(&local("1.10.0", ""), &remote));
        assert!(!is_kernel_update_available(&local("1.11.0", ""), &remote));
        assert!(!is_kernel_update_available(&local("9.9.9", ""), &remote));
        // 空/非法远端元数据永不触发更新。
        assert!(!is_kernel_update_available(&older_commit, &KernelReleaseInfo::default()));
        let mut broken = remote.clone();
        broken.sha256 = "nope".into();
        assert!(!is_kernel_update_available(&older_commit, &broken));
    }

    #[test]
    fn sha256_verification_accepts_match_and_rejects_mismatch() {
        let bytes = b"kernel payload";
        verify_sha256(bytes, &sha256_hex(bytes)).unwrap();
        verify_sha256(bytes, &sha256_hex(bytes).to_uppercase()).unwrap();
        assert!(verify_sha256(bytes, &sha256_hex(b"other")).is_err());
        assert!(verify_sha256(bytes, "not-hex").is_err());
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("k.zip");
        fs::write(&path, bytes).unwrap();
        verify_sha256_file(&path, &sha256_hex(bytes)).unwrap();
        assert!(verify_sha256_file(&path, &sha256_hex(b"other")).is_err());
    }

    #[test]
    fn version_output_parsing_extracts_version_and_commit() {
        let parsed = parse_kernel_version_output("jcode 1.11.292-dev (514df3c0)", None);
        assert_eq!(parsed.version, "1.11.292-dev");
        assert_eq!(parsed.commit, "514df3c0");
        let plain = parse_kernel_version_output("v2.0.0", None);
        assert_eq!(plain.version, "2.0.0");
        assert!(plain.commit.is_empty());
    }

    #[test]
    fn local_detection_prefers_kernel_manifest_then_provenance() {
        let dir = tempfile::tempdir().unwrap();
        let remote = remote_info(b"x");
        fs::write(
            dir.path().join(KERNEL_MANIFEST_FILE),
            remote.to_manifest_json(),
        )
        .unwrap();
        let detected = detect_local_kernel_version_in(dir.path());
        assert_eq!(detected.commit, remote.commit);
        assert_eq!(detected.version, "1.11.0");
        // provenance 回退：jcode_commit + jcode_version_output
        fs::remove_file(dir.path().join(KERNEL_MANIFEST_FILE)).unwrap();
        fs::write(
            dir.path().join(PROVENANCE_FILE),
            r#"{"jcode_commit":"EB5BA33C1D5CB9712AA3C30D79E34A47F04126E7","jcode_version_output":"jcode 1.2.3 (abc1234)"}"#,
        )
        .unwrap();
        let detected = detect_local_kernel_version_in(dir.path());
        assert_eq!(detected.commit, remote.commit);
        assert_eq!(detected.version, "1.2.3");
        // unknown 占位 commit 不当作真实版本
        fs::write(
            dir.path().join(PROVENANCE_FILE),
            r#"{"jcode_commit":"unknown","jcode_version_output":"jcode 1.2.3"}"#,
        )
        .unwrap();
        let detected = detect_local_kernel_version_in(dir.path());
        assert!(detected.commit.is_empty());
        assert_eq!(detected.version, "1.2.3");
    }

    #[test]
    fn candidate_urls_honor_env_overrides_without_upstream() {
        let urls = candidate_kernel_latest_urls_from(
            Some("https://mirror.example/r"),
            Some("https://a.example/r, http://example.com/bad, https://b.example/r"),
            DEFAULT_KERNEL_BASE,
        );
        assert_eq!(urls[0], "https://mirror.example/r/desktop-latest/jcode-latest.json");
        assert_eq!(urls[1], "https://a.example/r/desktop-latest/jcode-latest.json");
        assert!(urls.iter().all(|u| !u.contains("1jehuang")));
        assert!(urls.iter().all(|u| !u.contains("example.com/bad")));
        let full = candidate_kernel_latest_urls_from(
            Some("https://mirror.example/x/jcode-latest.json"),
            None,
            DEFAULT_KERNEL_BASE,
        );
        assert_eq!(full[0], "https://mirror.example/x/jcode-latest.json");
    }

    #[test]
    fn in_place_apply_replaces_and_keeps_old_backup_and_rejects_bad_sha() {
        let dir = tempfile::tempdir().unwrap();
        let exe = kernel_executable_name();
        fs::write(dir.path().join(exe), b"old-kernel").unwrap();
        fs::write(dir.path().join(bridge_executable_name()), b"old-bridge").unwrap();
        let archive = kernel_zip(b"new-kernel", Some(b"new-bridge"));
        let remote = remote_info(&archive);
        // SHA 不符：拒绝且原样不变
        let mut bad = remote.clone();
        bad.sha256 = sha256_hex(b"different");
        assert!(apply_kernel_archive_in_with_options(dir.path(), &archive, &bad, false, false)
            .is_err());
        assert_eq!(fs::read(dir.path().join(exe)).unwrap(), b"old-kernel");
        // 正常原地替换
        let outcome =
            apply_kernel_archive_in_with_options(dir.path(), &archive, &remote, false, false).unwrap();
        assert_eq!(
            outcome,
            KernelApplyOutcome::Applied {
                version: remote.version.clone(),
                commit: remote.commit.clone()
            }
        );
        assert_eq!(fs::read(dir.path().join(exe)).unwrap(), b"new-kernel");
        assert_eq!(
            fs::read(dir.path().join(bridge_executable_name())).unwrap(),
            b"new-bridge"
        );
        assert_eq!(fs::read(dir.path().join(format!("{exe}.old"))).unwrap(), b"old-kernel");
        let manifest = fs::read_to_string(dir.path().join(KERNEL_MANIFEST_FILE)).unwrap();
        assert!(manifest.contains(&remote.commit), "{manifest}");
        assert_eq!(detect_local_kernel_version_in(dir.path()).commit, remote.commit);
    }

    #[test]
    fn locked_kernel_stages_then_startup_switch_applies_it() {
        let dir = tempfile::tempdir().unwrap();
        let exe = kernel_executable_name();
        fs::write(dir.path().join(exe), b"old-kernel").unwrap();
        let archive = kernel_zip(b"new-kernel", None);
        let remote = remote_info(&archive);
        let outcome =
            apply_kernel_archive_in_with_options(dir.path(), &archive, &remote, false, true).unwrap();
        match &outcome {
            KernelApplyOutcome::StagedForRestart {
                staged_dir, commit, ..
            } => {
                assert_eq!(commit, &remote.commit);
                assert_eq!(*staged_dir, dir.path().join(KERNEL_STAGED_DIR));
            }
            other => panic!("expected staged, got {other:?}"),
        }
        assert_eq!(fs::read(dir.path().join(exe)).unwrap(), b"old-kernel");
        assert_eq!(
            fs::read(dir.path().join(KERNEL_STAGED_DIR).join(exe)).unwrap(),
            b"new-kernel"
        );
        // 启动期切换（模拟 main 早期调用）
        let applied = apply_staged_kernel_update_in_with_smoke(dir.path(), false).unwrap();
        assert!(matches!(applied, Some(KernelApplyOutcome::Applied { .. })));
        assert_eq!(fs::read(dir.path().join(exe)).unwrap(), b"new-kernel");
        assert_eq!(fs::read(dir.path().join(format!("{exe}.old"))).unwrap(), b"old-kernel");
        assert!(!dir.path().join(KERNEL_STAGED_DIR).exists());
        // 再次调用无暂存 -> None
        assert_eq!(apply_staged_kernel_update_in_with_smoke(dir.path(), false).unwrap(), None);
    }

    #[test]
    fn staged_switch_rolls_back_when_manifest_install_fails() {
        let dir = tempfile::tempdir().unwrap();
        let exe = kernel_executable_name();
        fs::write(dir.path().join(exe), b"old-kernel").unwrap();
        // live 的 kernel-manifest.json 是目录 -> 安装清单必然失败 -> 回滚
        fs::create_dir(dir.path().join(KERNEL_MANIFEST_FILE)).unwrap();
        let archive = kernel_zip(b"new-kernel", None);
        let remote = remote_info(&archive);
        let _ = apply_kernel_archive_in_with_options(dir.path(), &archive, &remote, false, true)
            .unwrap();
        assert!(apply_staged_kernel_update_in_with_smoke(dir.path(), false).is_err());
        assert_eq!(fs::read(dir.path().join(exe)).unwrap(), b"old-kernel");
        // 暂存目录保留，修好后下次启动仍可切换
        assert!(dir.path().join(KERNEL_STAGED_DIR).join(exe).is_file());
        fs::remove_dir(dir.path().join(KERNEL_MANIFEST_FILE)).unwrap();
        assert!(apply_staged_kernel_update_in_with_smoke(dir.path(), false)
            .unwrap()
            .is_some());
        assert_eq!(fs::read(dir.path().join(exe)).unwrap(), b"new-kernel");
    }

    #[test]
    fn smoke_test_failure_rejects_bad_kernel_before_swap() {
        let dir = tempfile::tempdir().unwrap();
        let exe = kernel_executable_name();
        fs::write(dir.path().join(exe), b"old-kernel").unwrap();
        let archive = kernel_zip(b"not a real executable", None);
        let remote = remote_info(&archive);
        assert!(apply_kernel_archive_in_with_options(dir.path(), &archive, &remote, true, false)
            .is_err());
        assert_eq!(fs::read(dir.path().join(exe)).unwrap(), b"old-kernel");
    }

    #[test]
    fn manifest_backup_restore_roundtrips_old_bytes_or_absence() {
        let dir = tempfile::tempdir().unwrap();
        let manifest = dir.path().join(KERNEL_MANIFEST_FILE);
        // 原先无清单：恢复应删除新写入的清单。
        let backup = backup_kernel_manifest(dir.path());
        assert!(backup.is_none());
        fs::write(&manifest, b"new-manifest").unwrap();
        restore_kernel_manifest(dir.path(), &backup);
        assert!(!manifest.exists());
        // 有旧清单：恢复应写回旧字节。
        fs::write(&manifest, b"old-manifest").unwrap();
        let backup = backup_kernel_manifest(dir.path());
        fs::write(&manifest, b"new-manifest").unwrap();
        restore_kernel_manifest(dir.path(), &backup);
        assert_eq!(fs::read(&manifest).unwrap(), b"old-manifest");
    }

    #[test]
    fn staged_switch_failure_restores_previous_manifest_and_exe() {
        let dir = tempfile::tempdir().unwrap();
        let exe = kernel_executable_name();
        fs::write(dir.path().join(exe), b"old-kernel").unwrap();
        // 现行旧清单（旧 commit）。
        let mut old_remote = remote_info(b"old-archive");
        old_remote.commit = "0000000000000000000000000000000000000001".into();
        old_remote.version = "jcode 1.10.0 (0000000)".into();
        let old_manifest = old_remote.to_manifest_json();
        fs::write(dir.path().join(KERNEL_MANIFEST_FILE), &old_manifest).unwrap();
        let archive = kernel_zip(b"new-kernel", None);
        let remote = remote_info(&archive);
        let _ = apply_kernel_archive_in_with_options(dir.path(), &archive, &remote, false, true)
            .unwrap();
        // 让清单安装步骤失败（tmp 路径是目录）触发切换回滚。
        fs::create_dir(dir.path().join(".kernel-manifest.tmp")).unwrap();
        assert!(apply_staged_kernel_update_in_with_smoke(dir.path(), false).is_err());
        // 回滚后旧 exe 与旧清单同时恢复，detect 仍识别为旧版本（不会误报已更新）。
        assert_eq!(fs::read(dir.path().join(exe)).unwrap(), b"old-kernel");
        assert_eq!(
            fs::read_to_string(dir.path().join(KERNEL_MANIFEST_FILE)).unwrap(),
            old_manifest
        );
        assert_eq!(
            detect_local_kernel_version_in(dir.path()).commit,
            old_remote.commit
        );
        assert!(is_kernel_update_available(
            &detect_local_kernel_version_in(dir.path()),
            &remote
        ));
    }

    #[test]
    fn staged_switch_smoke_failure_leaves_previous_manifest_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let exe = kernel_executable_name();
        fs::write(dir.path().join(exe), b"old-kernel").unwrap();
        let mut old_remote = remote_info(b"old-archive");
        old_remote.commit = "0000000000000000000000000000000000000002".into();
        let old_manifest = old_remote.to_manifest_json();
        fs::write(dir.path().join(KERNEL_MANIFEST_FILE), &old_manifest).unwrap();
        // 暂存一个通不过 smoke（文件头校验）的伪内核。
        let archive = kernel_zip(b"not a real executable", None);
        let remote = remote_info(&archive);
        let _ = apply_kernel_archive_in_with_options(dir.path(), &archive, &remote, false, true)
            .unwrap();
        assert!(apply_staged_kernel_update_in_with_smoke(dir.path(), true).is_err());
        assert_eq!(fs::read(dir.path().join(exe)).unwrap(), b"old-kernel");
        assert_eq!(
            fs::read_to_string(dir.path().join(KERNEL_MANIFEST_FILE)).unwrap(),
            old_manifest
        );
        assert_eq!(
            detect_local_kernel_version_in(dir.path()).commit,
            old_remote.commit
        );
    }

    #[test]
    fn executable_header_check_rejects_non_executable_content() {
        let dir = tempfile::tempdir().unwrap();
        let text_exe = dir.path().join(kernel_executable_name());
        fs::write(&text_exe, b"not a real executable").unwrap();
        assert!(ensure_executable_header(&text_exe).is_err());
        #[cfg(windows)]
        {
            let mz_exe = dir.path().join("fake.exe");
            fs::write(&mz_exe, b"MZ rest of a PE image").unwrap();
            assert!(ensure_executable_header(&mz_exe).is_ok());
        }
        #[cfg(unix)]
        {
            let elf_exe = dir.path().join("fake-jcode");
            fs::write(&elf_exe, b"\x7fELF rest of an ELF image").unwrap();
            assert!(ensure_executable_header(&elf_exe).is_ok());
        }
    }
}
