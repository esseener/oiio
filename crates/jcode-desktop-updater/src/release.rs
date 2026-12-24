//! Read-only public release metadata and platform release assets.
use anyhow::{Context, Result, bail, ensure};
use semver::Version;
use std::{borrow::Cow, io::Read, time::Duration};

/// Chinese edition release channel.
pub const PUBLIC_RELEASES: &str = "https://github.com/esseener/oiio/releases/download";

/// Optional base URL override for staging or local release tests. Highest
/// priority; falls back to the legacy `JCODE_DESKTOP_RELEASES_URL`.
pub const OIIO_RELEASES_URL_ENV: &str = "OIIO_RELEASES_URL";

/// Legacy name kept for backwards compatibility.
pub const RELEASES_URL_ENV: &str = "JCODE_DESKTOP_RELEASES_URL";

/// Optional comma-separated mirror base URLs, tried in order after the
/// primary channel when a metadata or asset fetch fails. Highest priority;
/// falls back to the legacy `JCODE_DESKTOP_RELEASES_MIRRORS`.
pub const OIIO_RELEASES_MIRRORS_ENV: &str = "OIIO_RELEASES_MIRRORS";

/// Legacy name kept for backwards compatibility.
pub const RELEASES_MIRRORS_ENV: &str = "JCODE_DESKTOP_RELEASES_MIRRORS";

/// Metadata check budget:放宽连接/总超时，给慢速网络与镜像留足余量。
pub const METADATA_CONNECT_TIMEOUT: Duration = Duration::from_secs(12);
pub const METADATA_TIMEOUT: Duration = Duration::from_secs(25);
/// 每个候选 URL 的元数据请求最大尝试次数（指数退避，仅可重试错误重试）。
pub const METADATA_MAX_ATTEMPTS: u32 = 3;
/// 元数据重试基础退避，实际退避为 base * 2^attempt。
pub const METADATA_RETRY_BASE_DELAY: Duration = Duration::from_millis(400);
/// Asset download budget.
pub const DOWNLOAD_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
pub const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(600);

fn allowed_release_base(raw: &str) -> bool {
    let Some((scheme, rest)) = raw.split_once("://") else {
        return false;
    };
    if rest.trim_matches('/').is_empty() || rest.chars().any(char::is_whitespace) {
        return false;
    }
    if scheme.eq_ignore_ascii_case("https") {
        return true;
    }
    if scheme.eq_ignore_ascii_case("http") {
        let authority = rest.split('/').next().unwrap_or_default();
        let host = authority.split(':').next().unwrap_or_default();
        return host.eq_ignore_ascii_case("127.0.0.1") || host.eq_ignore_ascii_case("localhost");
    }
    false
}

#[cfg(test)]
fn resolve_releases_base_url(configured: Option<&str>) -> Cow<'static, str> {
    let Some(raw) = configured.map(str::trim).filter(|raw| !raw.is_empty()) else {
        return Cow::Borrowed(PUBLIC_RELEASES);
    };
    if !allowed_release_base(raw) {
        return Cow::Borrowed(PUBLIC_RELEASES);
    }
    let base = raw.trim_end_matches('/');
    if !allowed_release_base(base) {
        return Cow::Borrowed(PUBLIC_RELEASES);
    }
    Cow::Owned(base.to_owned())
}

/// First non-empty of two environment variables (primary wins).
fn env_first(primary: &str, fallback: &str) -> Option<String> {
    std::env::var(primary)
        .ok()
        .filter(|value| !value.trim().is_empty())
        .or_else(|| {
            std::env::var(fallback)
                .ok()
                .filter(|value| !value.trim().is_empty())
        })
}

/// Release base URL used for both metadata checks and asset downloads.
/// `OIIO_RELEASES_URL` (then legacy `JCODE_DESKTOP_RELEASES_URL`) may
/// override it with an HTTPS URL, or plain HTTP on loopback for local
/// tests; empty or unsafe values fall back to the public channel.
pub fn releases_base_url() -> Cow<'static, str> {
    resolve_releases_base_url_pair(
        std::env::var(OIIO_RELEASES_URL_ENV).ok().as_deref(),
        std::env::var(RELEASES_URL_ENV).ok().as_deref(),
    )
}

/// `OIIO_RELEASES_URL` wins; an empty or unsafe value falls through to the
/// legacy variable, and only then to the public channel.
fn resolve_releases_base_url_pair(oiio: Option<&str>, legacy: Option<&str>) -> Cow<'static, str> {
    for configured in [oiio, legacy] {
        let Some(raw) = configured.map(str::trim).filter(|raw| !raw.is_empty()) else {
            continue;
        };
        let base = raw.trim_end_matches('/');
        if allowed_release_base(base) {
            return Cow::Owned(base.to_owned());
        }
    }
    Cow::Borrowed(PUBLIC_RELEASES)
}

/// Ordered release bases to try: the primary channel first, then each
/// valid, de-duplicated mirror from `OIIO_RELEASES_MIRRORS` (then legacy
/// `JCODE_DESKTOP_RELEASES_MIRRORS`).
/// Mirrors must pass the same `allowed_release_base` check as the primary
/// override (HTTPS, plus loopback HTTP for local tests); anything else is
/// silently skipped so a hostile or malformed environment cannot downgrade
/// the channel.
pub fn candidate_releases_base_urls() -> Vec<String> {
    candidate_releases_base_urls_from(
        env_first(OIIO_RELEASES_MIRRORS_ENV, RELEASES_MIRRORS_ENV).as_deref(),
        releases_base_url().into_owned(),
    )
}

fn candidate_releases_base_urls_from(mirrors: Option<&str>, primary: String) -> Vec<String> {
    let primary = primary.trim_end_matches('/').to_owned();
    let mut candidates = vec![primary];
    let Some(mirrors) = mirrors else {
        return candidates;
    };
    for raw in mirrors.split(',') {
        let candidate = raw.trim().trim_end_matches('/');
        if candidate.is_empty() || !allowed_release_base(candidate) {
            continue;
        }
        if !candidates.iter().any(|seen| seen == candidate) {
            candidates.push(candidate.to_owned());
        }
    }
    candidates
}

pub fn parse_version(text: &str) -> Result<Version> {
    let text = text
        .strip_prefix("desktop-v")
        .or_else(|| text.strip_prefix('v'))
        .unwrap_or(text);
    let version = Version::parse(text).context("Invalid desktop release version")?;
    ensure!(
        version.build.is_empty(),
        "Desktop release versions with build metadata are not supported"
    );
    Ok(version)
}

/// `-cn.<num>` 中文通道编号，如 `0.8.3-cn.28` 返回 `Some(28)`；其它预发布返回 `None`。
pub fn cn_channel_number(version: &Version) -> Option<u64> {
    let head = version.pre.as_str().split('.').collect::<Vec<_>>();
    if head.len() == 2 && head[0].eq_ignore_ascii_case("cn") {
        head[1].parse::<u64>().ok()
    } else {
        None
    }
}

/// Whether `latest` should replace `running`. Build metadata never counts.
///
/// `-cn.<num>` 中文通道门禁：当前为 `-cn.<num>` 时仅接受同通道 `-cn.<num>`
/// 版本（再由 SemVer 数值比较决定先后），同 base 稳定版 `0.8.3` 不得误判为
/// 覆盖 `0.8.3-cn.28`。
pub fn is_newer(latest: &Version, running: &Version) -> bool {
    if cn_channel_number(running).is_some() && cn_channel_number(latest).is_none() {
        return false;
    }
    latest.cmp_precedence(running).is_gt()
}

/// 指数退避：attempt 0 -> base，1 -> 2*base，2 -> 4*base（封顶 8s）。
pub fn metadata_retry_delay(attempt: u32) -> Duration {
    let factor = 1u64.checked_shl(attempt.min(5)).unwrap_or(32);
    (METADATA_RETRY_BASE_DELAY * factor as u32).min(Duration::from_secs(8))
}

/// 仅 5xx（及网络/超时/连接类错误）可重试；403/429 限流与其它 4xx 不盲刷。
pub fn is_retryable_http_status(status: u16) -> bool {
    (500..=599).contains(&status)
}

pub fn is_rate_limited_http_status(status: u16) -> bool {
    matches!(status, 403 | 429)
}

fn parse_metadata(bytes: &[u8]) -> Result<Version> {
    let metadata: serde_json::Value =
        serde_json::from_slice(bytes).context("Invalid public latest desktop release metadata")?;
    let tag = metadata["tag_name"]
        .as_str()
        .context("Latest release metadata has no tag_name")?;
    let version = parse_version(
        tag.strip_prefix("desktop-v")
            .context("Unexpected desktop release tag")?,
    )?;
    ensure!(
        tag == format!("desktop-v{version}"),
        "Noncanonical desktop release tag"
    );
    Ok(version)
}

pub(crate) fn client(user_agent: &str, timeout: Duration) -> Result<reqwest::blocking::Client> {
    client_with_timeouts(user_agent, DOWNLOAD_CONNECT_TIMEOUT, timeout)
}

pub(crate) fn client_with_timeouts(
    user_agent: &str,
    connect_timeout: Duration,
    timeout: Duration,
) -> Result<reqwest::blocking::Client> {
    Ok(reqwest::blocking::Client::builder()
        .user_agent(user_agent)
        .connect_timeout(connect_timeout)
        .timeout(timeout)
        // Keep HTTPS mandatory unless a loopback HTTP base (primary test
        // override or loopback mirror) is among the candidates.
        .https_only(
            !candidate_releases_base_urls()
                .iter()
                .any(|base| base.starts_with("http://")),
        )
        .redirect(reqwest::redirect::Policy::limited(5))
        .build()?)
}

/// Fetch metadata only. No assets, file writes, installer, or platform callbacks.
/// Tries each candidate base in order; the metadata is still fully parsed
/// and validated by `fetch` before a result is accepted.
pub fn latest() -> Result<Version> {
    let client = client_with_timeouts(
        "OiiO-Release-Check",
        METADATA_CONNECT_TIMEOUT,
        METADATA_TIMEOUT,
    )?;
    let mut last_error: Option<anyhow::Error> = None;
    for base in candidate_releases_base_urls() {
        match fetch(&client, &format!("{base}/desktop-latest/latest.json")) {
            Ok(version) => return Ok(version),
            Err(error) => last_error = Some(error),
        }
    }
    match last_error {
        Some(error) => Err(error),
        None => bail!("No release candidate URLs configured"),
    }
}

struct FetchAttemptError {
    error: anyhow::Error,
    retryable: bool,
}

fn fetch(client: &reqwest::blocking::Client, url: &str) -> Result<Version> {
    fetch_with_retry(client, url, &mut |delay| std::thread::sleep(delay))
}

fn fetch_with_retry(
    client: &reqwest::blocking::Client,
    url: &str,
    sleep: &mut dyn FnMut(Duration),
) -> Result<Version> {
    let mut last: Option<anyhow::Error> = None;
    for attempt in 0..METADATA_MAX_ATTEMPTS {
        match fetch_attempt(client, url) {
            Ok(version) => return Ok(version),
            Err(FetchAttemptError {
                error,
                retryable,
            }) => {
                let exhausted = attempt + 1 >= METADATA_MAX_ATTEMPTS;
                last = Some(error);
                if !retryable || exhausted {
                    break;
                }
                sleep(metadata_retry_delay(attempt));
            }
        }
    }
    match last {
        Some(error) => Err(error),
        None => bail!("No release candidate URLs configured"),
    }
}

fn fetch_attempt(
    client: &reqwest::blocking::Client,
    url: &str,
) -> std::result::Result<Version, FetchAttemptError> {
    let fail = |error: anyhow::Error, retryable: bool| FetchAttemptError { error, retryable };
    let response = match client.get(url).send() {
        Ok(response) => response,
        Err(error) => {
            // 连接/超时/网络类错误可重试；请求本身非法（如 URL 错误）不重试。
            let retryable = error.is_timeout() || error.is_connect() || error.is_request();
            return Err(fail(
                anyhow::Error::from(error).context("Checking latest desktop release"),
                retryable,
            ));
        }
    };
    let status = response.status().as_u16();
    if is_rate_limited_http_status(status) {
        return Err(fail(
            anyhow::anyhow!(
                "Latest desktop release request was rate limited (HTTP {status}); server限流，请稍后重试，不会盲目重试"
            ),
            false,
        ));
    }
    if is_retryable_http_status(status) {
        return Err(fail(
            anyhow::anyhow!("Latest desktop release request failed: HTTP {status}"),
            true,
        ));
    }
    if !response.status().is_success() {
        return Err(fail(
            anyhow::anyhow!("Latest desktop release request failed: HTTP {status}"),
            false,
        ));
    }
    const LIMIT: u64 = 1024 * 1024;
    if response.content_length().is_some_and(|size| size > LIMIT) {
        return Err(fail(
            anyhow::anyhow!("Release metadata exceeds safety size limit"),
            false,
        ));
    }
    let mut bytes = Vec::new();
    if let Err(error) = response.take(LIMIT + 1).read_to_end(&mut bytes) {
        return Err(fail(
            anyhow::Error::from(error).context("Reading latest desktop release"),
            true,
        ));
    }
    if bytes.len() as u64 > LIMIT {
        return Err(fail(
            anyhow::anyhow!("Release metadata exceeds safety size limit"),
            false,
        ));
    }
    parse_metadata(&bytes).map_err(|error| fail(error, false))
}

/// The published package for one operating system and architecture.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Target {
    pub platform: &'static str,
    pub architecture: &'static str,
    pub checksum_manifest: &'static str,
    pub zip: bool,
}

impl Target {
    pub fn current() -> Result<Self> {
        Self::for_platform(std::env::consts::OS, std::env::consts::ARCH)
    }

    pub fn for_platform(os: &str, architecture: &str) -> Result<Self> {
        let (platform, architecture, checksum_manifest, zip) = match (os, architecture) {
            ("linux", "x86_64") => ("linux", "x86_64", "SHA256SUMS-linux", false),
            ("linux", "aarch64") => ("linux", "aarch64", "SHA256SUMS-linux-aarch64", false),
            ("freebsd", "x86_64") => ("freebsd", "x86_64", "SHA256SUMS-freebsd-x86_64", false),
            ("windows", "x86_64") => ("windows", "x86_64", "SHA256SUMS-windows", true),
            ("windows", "aarch64") => ("windows", "aarch64", "SHA256SUMS-windows-aarch64", true),
            _ => bail!(
                "Automatic desktop updates do not support {os} (unsupported architecture: {architecture})"
            ),
        };
        Ok(Self {
            platform,
            architecture,
            checksum_manifest,
            zip,
        })
    }

    /// The archive's single top-level directory and the asset file name.
    /// Windows packages use the OiiO prefix (`oiio-<ver>-windows-<arch>`),
    /// matching `scripts/package-windows-cn.ps1`; other platforms keep the
    /// historical `Jcode-` prefix.
    pub fn archive_names(&self, version: &Version) -> (String, String) {
        let prefix = if self.platform == "windows" {
            "oiio"
        } else {
            "Jcode"
        };
        let root = format!("{prefix}-{version}-{}-{}", self.platform, self.architecture);
        let asset = format!("{root}.{}", if self.zip { "zip" } else { "tar.gz" });
        (root, asset)
    }

    pub fn executable(&self) -> &'static str {
        if self.platform == "windows" {
            "OiiO.exe"
        } else if self.zip {
            "jcode-desktop.exe"
        } else {
            "jcode-desktop"
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn metadata_fetch_is_read_only_and_reports_network_errors() {
        for (status, body, expected) in [
            ("200 OK", r#"{"tag_name":"desktop-v0.1.0-beta.10"}"#, true),
            ("503 Unavailable", "offline", false),
            ("200 OK", "malformed", false),
        ] {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let url = format!("http://{}/latest.json", listener.local_addr().unwrap());
            let server = std::thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .unwrap();
                let mut request = [0; 4096];
                let count = stream.read(&mut request).unwrap();
                assert!(
                    std::str::from_utf8(&request[..count])
                        .unwrap()
                        .starts_with("GET /latest.json HTTP/1.1")
                );
                write!(
                    stream,
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            });
            let client = reqwest::blocking::Client::builder()
                .no_proxy()
                .timeout(Duration::from_secs(2))
                .build()
                .unwrap();
            assert_eq!(fetch(&client, &url).is_ok(), expected);
            server.join().unwrap();
        }
    }

    #[test]
    fn public_metadata_requires_canonical_desktop_tag() {
        assert_eq!(
            parse_metadata(br#"{"tag_name":"desktop-v0.1.0-beta.10"}"#).unwrap(),
            Version::parse("0.1.0-beta.10").unwrap()
        );
        for bytes in [
            br#"{}"#.as_slice(),
            br#"{"tag_name":"v0.1.0"}"#,
            br#"{"tag_name":"desktop-vv0.1.0"}"#,
            br#"{"tag_name":"desktop-v0.1.0+foo"}"#,
            br#"{"tag_name":"desktop-v../evil"}"#,
            b"not json",
        ] {
            assert!(parse_metadata(bytes).is_err());
        }
    }

    #[test]
    fn semantic_versions_order_prereleases_numerically() {
        assert!(
            parse_version("0.1.0-beta.10").unwrap()
                > parse_version("desktop-v0.1.0-beta.9").unwrap()
        );
        assert!(parse_version("v0.1.0").unwrap() > parse_version("0.1.0-beta.99").unwrap());
        for version in ["../0.1.0", "0.1.0/evil", "0.1.0+ambiguous", "latest"] {
            assert!(parse_version(version).is_err());
        }
    }

    #[test]
    fn published_asset_names_match_every_supported_package() {
        let version = Version::parse("0.5.1").unwrap();
        for (os, arch, asset, sums) in [
            (
                "linux",
                "x86_64",
                "Jcode-0.5.1-linux-x86_64.tar.gz",
                "SHA256SUMS-linux",
            ),
            (
                "linux",
                "aarch64",
                "Jcode-0.5.1-linux-aarch64.tar.gz",
                "SHA256SUMS-linux-aarch64",
            ),
            (
                "freebsd",
                "x86_64",
                "Jcode-0.5.1-freebsd-x86_64.tar.gz",
                "SHA256SUMS-freebsd-x86_64",
            ),
            (
                "windows",
                "x86_64",
                "oiio-0.5.1-windows-x86_64.zip",
                "SHA256SUMS-windows",
            ),
            (
                "windows",
                "aarch64",
                "oiio-0.5.1-windows-aarch64.zip",
                "SHA256SUMS-windows-aarch64",
            ),
        ] {
            let target = Target::for_platform(os, arch).unwrap();
            let (root, name) = target.archive_names(&version);
            assert_eq!(name, asset);
            assert!(asset.starts_with(&root));
            assert_eq!(target.checksum_manifest, sums);
        }
        // Windows executable naming follows the OiiO package.
        assert_eq!(
            Target::for_platform("windows", "x86_64")
                .unwrap()
                .executable(),
            "OiiO.exe"
        );
        assert_eq!(
            Target::for_platform("windows", "aarch64")
                .unwrap()
                .executable(),
            "OiiO.exe"
        );
    }

    #[test]
    fn cn_prerelease_versions_order_numerically() {
        let v = |s: &str| parse_version(s).unwrap();
        assert!(is_newer(&v("0.8.3-cn.25"), &v("0.8.3-cn.24")));
        assert!(is_newer(&v("0.8.3-cn.100"), &v("0.8.3-cn.25")));
        assert!(is_newer(&v("0.8.4-cn.1"), &v("0.8.3-cn.100")));
        assert!(!is_newer(&v("0.8.3-cn.24"), &v("0.8.3-cn.25")));
        assert!(!is_newer(&v("0.8.3-cn.25"), &v("0.8.3-cn.25")));
        // Prefixed spellings parse to the same version.
        assert_eq!(v("desktop-v0.8.3-cn.25"), v("0.8.3-cn.25"));
        assert_eq!(v("v0.8.3-cn.25"), v("0.8.3-cn.25"));
        assert!(is_newer(&v("0.8.3-cn.28"), &v("0.8.3-cn.27")));
        assert!(is_newer(&v("0.8.3-cn.10"), &v("0.8.3-cn.9")));
        // -cn 通道门禁：同 base 稳定版不得覆盖 cn 当前版本。
        assert!(!is_newer(&v("0.8.3"), &v("0.8.3-cn.28")));
        assert!(!is_newer(&v("0.8.3"), &v("0.8.3-cn.9")));
        assert_eq!(cn_channel_number(&v("0.8.3-cn.28")), Some(28));
        assert_eq!(cn_channel_number(&v("0.8.3")), None);
        assert_eq!(cn_channel_number(&v("0.8.3-beta.1")), None);
        // Canonical CN tags round-trip through metadata parsing.
        assert_eq!(
            parse_metadata(br#"{"tag_name":"desktop-v0.8.3-cn.25"}"#).unwrap(),
            v("0.8.3-cn.25")
        );
    }

    #[test]
    fn oiio_windows_cn_asset_names_match_packaging_script() {
        let target = Target::for_platform("windows", "x86_64").unwrap();
        let version = parse_version("0.8.3-cn.25").unwrap();
        let (root, asset) = target.archive_names(&version);
        assert_eq!(root, "oiio-0.8.3-cn.25-windows-x86_64");
        assert_eq!(asset, "oiio-0.8.3-cn.25-windows-x86_64.zip");
        assert_eq!(target.checksum_manifest, "SHA256SUMS-windows");
    }

    #[test]
    fn release_source_defaults_to_esseener_and_honors_safe_overrides() {
        assert_eq!(
            PUBLIC_RELEASES,
            "https://github.com/esseener/oiio/releases/download"
        );
        assert!(PUBLIC_RELEASES.contains("/esseener/oiio/"));
        for configured in [None, Some(""), Some("   ")] {
            assert_eq!(resolve_releases_base_url(configured), PUBLIC_RELEASES);
        }
        assert_eq!(
            resolve_releases_base_url(Some("https://releases.example.com/jcode///")),
            "https://releases.example.com/jcode"
        );
        assert_eq!(
            resolve_releases_base_url(Some(" http://127.0.0.1:8787/releases/ ")),
            "http://127.0.0.1:8787/releases"
        );
        assert_eq!(
            resolve_releases_base_url(Some("http://localhost:9000")),
            "http://localhost:9000"
        );
        for unsafe_value in [
            "http://example.com/releases",
            "http://127.0.0.1.evil.example/releases",
            "ftp://releases.example.com",
            "https://",
            "https:///",
            "https://releases.example.com/with space",
            "/relative/path",
        ] {
            assert_eq!(
                resolve_releases_base_url(Some(unsafe_value)),
                PUBLIC_RELEASES,
                "{unsafe_value:?} must fall back to the public channel"
            );
        }
    }

    #[test]
    fn oiio_releases_url_env_wins_then_legacy_then_public() {
        assert_eq!(OIIO_RELEASES_URL_ENV, "OIIO_RELEASES_URL");
        assert_eq!(RELEASES_URL_ENV, "JCODE_DESKTOP_RELEASES_URL");
        assert_eq!(
            resolve_releases_base_url_pair(
                Some("https://oiio.example/r/"),
                Some("https://legacy.example/r"),
            ),
            "https://oiio.example/r"
        );
        // Empty or unsafe OIIO value falls through to the legacy variable.
        for oiio in [None, Some(""), Some("http://example.com/r")] {
            assert_eq!(
                resolve_releases_base_url_pair(oiio, Some("https://legacy.example/r")),
                "https://legacy.example/r"
            );
        }
        assert_eq!(
            resolve_releases_base_url_pair(Some(""), None),
            PUBLIC_RELEASES
        );
        // Tuned timeouts: 放宽后的连接/总超时。
        assert_eq!(METADATA_CONNECT_TIMEOUT, Duration::from_secs(12));
        assert_eq!(METADATA_TIMEOUT, Duration::from_secs(25));
        assert_eq!(METADATA_MAX_ATTEMPTS, 3);
        assert_eq!(DOWNLOAD_CONNECT_TIMEOUT, Duration::from_secs(10));
        assert_eq!(DOWNLOAD_TIMEOUT, Duration::from_secs(600));
    }

    #[test]
    fn mirror_candidates_keep_primary_first_and_filter_unsafe_values() {
        assert_eq!(OIIO_RELEASES_MIRRORS_ENV, "OIIO_RELEASES_MIRRORS");
        assert_eq!(RELEASES_MIRRORS_ENV, "JCODE_DESKTOP_RELEASES_MIRRORS");
        let primary = PUBLIC_RELEASES.to_string();
        // No mirrors: just the primary.
        assert_eq!(
            candidate_releases_base_urls_from(None, primary.clone()),
            [primary.clone()]
        );
        assert_eq!(
            candidate_releases_base_urls_from(Some(""), primary.clone()),
            [primary.clone()]
        );
        // Valid HTTPS mirrors append in order, trailing slashes trimmed.
        assert_eq!(
            candidate_releases_base_urls_from(
                Some("https://mirror-a.example/releases/, https://mirror-b.example/r"),
                primary.clone(),
            ),
            vec![
                primary.clone(),
                "https://mirror-a.example/releases".to_string(),
                "https://mirror-b.example/r".to_string()
            ]
        );
        // Duplicates of the primary or of each other are dropped.
        assert_eq!(
            candidate_releases_base_urls_from(
                Some(&format!(
                    "{primary}/,https://mirror-a.example/r/, https://mirror-a.example/r"
                )),
                primary.clone(),
            ),
            vec![primary.clone(), "https://mirror-a.example/r".to_string()]
        );
        // Non-HTTPS, non-loopback, malformed and unsafe values never appear.
        for bad in [
            "http://example.com/releases",
            "http://127.0.0.1.evil.example/releases",
            "ftp://mirror.example/r",
            "https://",
            "https://mirror.example/with space",
            "/relative/path",
            "mirror.example/r",
        ] {
            assert_eq!(
                candidate_releases_base_urls_from(Some(bad), primary.clone()),
                [primary.clone()],
                "{bad:?} must be filtered out"
            );
        }
        // The loopback exception from allowed_release_base still applies.
        assert_eq!(
            candidate_releases_base_urls_from(Some("http://127.0.0.1:8787/r"), primary.clone()),
            vec![primary.clone(), "http://127.0.0.1:8787/r".to_string()]
        );
    }

    #[test]
    fn retry_classification_and_backoff_are_bounded() {
        for status in [500u16, 502, 503, 599] {
            assert!(is_retryable_http_status(status), "{status}");
        }
        for status in [200u16, 400, 403, 404, 429] {
            assert!(!is_retryable_http_status(status), "{status}");
        }
        assert!(is_rate_limited_http_status(403));
        assert!(is_rate_limited_http_status(429));
        assert!(!is_rate_limited_http_status(503));
        assert_eq!(metadata_retry_delay(0), Duration::from_millis(400));
        assert_eq!(metadata_retry_delay(1), Duration::from_millis(800));
        assert_eq!(metadata_retry_delay(2), Duration::from_millis(1600));
        assert!(metadata_retry_delay(9) <= Duration::from_secs(8));
    }

    fn serve_sequence(
        responses: Vec<(&'static str, &'static str)>,
    ) -> (String, std::sync::Arc<std::sync::atomic::AtomicUsize>, std::thread::JoinHandle<()>) {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("http://{}/latest.json", listener.local_addr().unwrap());
        let count = std::sync::Arc::new(AtomicUsize::new(0));
        let seen = count.clone();
        let worker = std::thread::spawn(move || {
            let started = std::time::Instant::now();
            let mut last_served: Option<std::time::Instant> = None;
            loop {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        stream.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
                        let mut request = [0u8; 4096];
                        let _ = stream.read(&mut request);
                        let index = seen.fetch_add(1, Ordering::SeqCst);
                        let (status, body) = responses[index.min(responses.len() - 1)];
                        let _ = write!(
                            stream,
                            "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        last_served = Some(std::time::Instant::now());
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        if started.elapsed() > Duration::from_secs(5) {
                            break;
                        }
                        if last_served.is_some_and(|at| at.elapsed() > Duration::from_millis(350)) {
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });
        (url, count, worker)
    }

    #[test]
    fn metadata_retry_recovers_from_5xx_and_never_retries_rate_limits() {
        use std::sync::atomic::Ordering;
        let client = reqwest::blocking::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(2))
            .build()
            .unwrap();
        // 503 后恢复 200：共 2 次请求。
        let (url, count, worker) = serve_sequence(vec![
            ("503 Unavailable", "busy"),
            ("200 OK", r#"{"tag_name":"desktop-v0.8.3-cn.28"}"#),
        ]);
        let version = fetch_with_retry(&client, &url, &mut |_| {}).unwrap();
        assert_eq!(version, Version::parse("0.8.3-cn.28").unwrap());
        worker.join().unwrap();
        assert_eq!(count.load(Ordering::SeqCst), 2);
        // 429：只请求 1 次且错误明确提到限流。
        let (url, count, worker) =
            serve_sequence(vec![("429 Too Many Requests", "slow down")]);
        let error = fetch_with_retry(&client, &url, &mut |_| {}).unwrap_err();
        assert!(format!("{error:#}").contains("429"), "{error:#}");
        assert!(format!("{error:#}").contains("rate limited"), "{error:#}");
        worker.join().unwrap();
        assert_eq!(count.load(Ordering::SeqCst), 1);
        // 403 同样不盲刷。
        let (url, count, worker) = serve_sequence(vec![("403 Forbidden", "no")]);
        let error = fetch_with_retry(&client, &url, &mut |_| {}).unwrap_err();
        assert!(format!("{error:#}").contains("403"), "{error:#}");
        worker.join().unwrap();
        assert_eq!(count.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn unsupported_platforms_are_rejected() {
        for (os, arch) in [
            ("linux", "x86"),
            ("linux", "arm64"),
            ("macos", "aarch64"),
            ("linux", "../x86_64"),
        ] {
            let error = Target::for_platform(os, arch).unwrap_err();
            assert!(error.to_string().contains("unsupported architecture"));
        }
    }
}
