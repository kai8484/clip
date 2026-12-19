//! In-app updates: release discovery over WinHTTP and verified self-replacement.
//!
//! `kai8484/clip` publishes `clip.exe` plus a `clip.exe.sha256` sidecar on every `v*` tag, so an
//! installed copy can fetch the latest release, verify its SHA-256 and swap its own executable.
//! The API call is anonymous and every hop of a download must be HTTPS on GitHub's domains.

use std::path::Path;
use std::sync::OnceLock;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use windows::core::{w, HSTRING, PCWSTR};
use windows::Win32::Foundation::ERROR_INSUFFICIENT_BUFFER;
use windows::Win32::Networking::WinHttp::*;

/// `GET /releases/latest` for the clip repository. Anonymous, read-only.
pub const RELEASES_LATEST_URL: &str = "https://api.github.com/repos/kai8484/clip/releases/latest";
/// Periodic background check: reuse the ETag when the release is unchanged.
pub const CHECK_INTERVAL: Duration = Duration::from_secs(15 * 60);
/// First background check after launch: long enough not to compete with startup work.
pub const STARTUP_CHECK_DELAY: Duration = Duration::from_secs(5);
/// Hard ceiling for a downloaded `clip.exe`; a build that large is a bug or an attack.
pub const MAX_DOWNLOAD_BYTES: usize = 128 * 1024 * 1024;

const MAX_JSON_BYTES: usize = 1024 * 1024;
const MAX_SIDECAR_BYTES: usize = 64 * 1024;
const MAX_REDIRECTS: usize = 5;
const ASSET_NAME: &str = "clip.exe";
const SIDECAR_NAME: &str = "clip.exe.sha256";
const OLD_EXE_NAME: &str = "clip.exe.old";
const NEW_EXE_NAME: &str = "clip.exe.new";

/// The version this build reports, used for the user agent and version comparisons.
pub fn current_version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

/// `clip/<version>`, shared by update checks and uploads.
fn user_agent() -> PCWSTR {
    static AGENT: OnceLock<HSTRING> = OnceLock::new();
    let agent = AGENT.get_or_init(|| HSTRING::from(concat!("clip/", env!("CARGO_PKG_VERSION"))));
    PCWSTR::from_raw(agent.as_ptr())
}

// ---- versions -------------------------------------------------------------------------------

/// Parses `v0.1`, `0.1.0` or `v1.2.3` into a comparable triple.
///
/// Pre-releases (`0.2.0-beta`) are rejected on purpose: clip releases are plain versions, and
/// refusing anything else keeps an unverifiable tag from being treated as newer.
pub fn parse_version(raw: &str) -> Option<(u64, u64, u64)> {
    let raw = raw.trim();
    let mut parts = raw.strip_prefix(['v', 'V']).unwrap_or(raw).split('.');
    let major = number(parts.next()?)?;
    let minor = number(parts.next()?)?;
    let patch = parts.next().map_or(Some(0), number)?;
    parts.next().is_none().then_some((major, minor, patch))
}

fn number(raw: &str) -> Option<u64> {
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    raw.parse().ok()
}

// ---- SHA-256 (pure Rust: no extra dependency, and unit-tested against NIST vectors) ----------

#[rustfmt::skip]
const SHA256_K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

/// Lowercase hex SHA-256 of `bytes`.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut state: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
    ];
    let mut message = bytes.to_vec();
    message.push(0x80);
    while message.len() % 64 != 56 {
        message.push(0);
    }
    message.extend_from_slice(&(bytes.len() as u64).wrapping_mul(8).to_be_bytes());

    for chunk in message.chunks(64) {
        let mut w = [0u32; 64];
        for (slot, quad) in w.iter_mut().zip(chunk.chunks(4)) {
            *slot = u32::from_be_bytes([quad[0], quad[1], quad[2], quad[3]]);
        }
        for i in 16..64 {
            let (a, b) = (w[i - 15], w[i - 2]);
            let (s0, s1) = (a.rotate_right(7) ^ a.rotate_right(18) ^ (a >> 3), b.rotate_right(17) ^ b.rotate_right(19) ^ (b >> 10));
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let mut s = state;
        for (i, k) in SHA256_K.iter().enumerate() {
            let t1 = s[7]
                .wrapping_add(s[4].rotate_right(6) ^ s[4].rotate_right(11) ^ s[4].rotate_right(25))
                .wrapping_add((s[4] & s[5]) ^ (!s[4] & s[6]))
                .wrapping_add(*k)
                .wrapping_add(w[i]);
            let t2 = (s[0].rotate_right(2) ^ s[0].rotate_right(13) ^ s[0].rotate_right(22))
                .wrapping_add((s[0] & s[1]) ^ (s[0] & s[2]) ^ (s[1] & s[2]));
            s = [t1.wrapping_add(t2), s[0], s[1], s[2], s[3].wrapping_add(t1), s[4], s[5], s[6]];
        }
        for (slot, value) in state.iter_mut().zip(s) {
            *slot = slot.wrapping_add(value);
        }
    }
    state.iter().map(|word| format!("{word:08x}")).collect()
}

/// Normalizes a checksum string: exactly 64 hex digits, lowercase.
fn normalize_sha256(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let hex = trimmed.get(..64)?;
    // `get(..64)` would happily split a 65+ character hex string; only accept an exact 64-digit
    // value, optionally followed by whitespace (as a `<hex>  clip.exe` sidecar has).
    if trimmed.len() != 64 && !trimmed.as_bytes()[64].is_ascii_whitespace() {
        return None;
    }
    hex.bytes().all(|b| b.is_ascii_hexdigit()).then(|| hex.to_ascii_lowercase())
}

// ---- URL parsing and allow-listing ----------------------------------------------------------

/// A parsed update URL: only the parts the allow-list and WinHTTP need.
struct Url {
    secure: bool,
    host: String,
    port: u16,
    /// The authority as written, port included: what a redirect keeps.
    authority: String,
    /// Path plus query string, always starting with `/`.
    path: String,
}

impl Url {
    fn parse(raw: &str) -> Option<Self> {
        let raw = raw.trim();
        if raw.is_empty() || raw.chars().any(|c| c.is_whitespace() || c.is_control()) {
            return None;
        }
        let (scheme, rest) = raw.split_once("://")?;
        let secure = match scheme.to_ascii_lowercase().as_str() {
            "https" => true,
            "http" => false,
            _ => return None,
        };
        let rest = rest.split('#').next()?;
        let (authority, path) = rest.split_at(rest.find(['/', '?']).unwrap_or(rest.len()));
        let (host, port) = authority_parts(authority, secure)?;
        let path = match path.strip_prefix('?') {
            Some(query) => format!("/{query}"),
            None if path.is_empty() => "/".to_string(),
            None => path.to_string(),
        };
        Some(Self { secure, host, port, authority: authority.to_string(), path })
    }

    fn loopback(&self) -> bool {
        matches!(
            self.host.to_ascii_lowercase().as_str(),
            "localhost" | "127.0.0.1" | "[::1]" | "::1"
        )
    }
}

/// Splits `[::1]:80`, `host:port` or `host` into a host and its port.
fn authority_parts(authority: &str, secure: bool) -> Option<(String, u16)> {
    if authority.is_empty() || authority.contains('@') {
        return None;
    }
    let default_port = if secure { 443 } else { 80 };
    let Some(bracketed) = authority.strip_prefix('[') else {
        // A bare hostname never contains ':', so a split here is always an explicit port.
        return match authority.rsplit_once(':') {
            Some((host, port)) if !host.is_empty() => Some((host.to_string(), port.parse().ok()?)),
            Some(_) => None,
            None => Some((authority.to_string(), default_port)),
        };
    };
    let (host, tail) = bracketed.split_once(']')?;
    if host.is_empty() {
        return None;
    }
    let port = match tail {
        "" => default_port,
        tail => tail.strip_prefix(':')?.parse().ok()?,
    };
    Some((format!("[{host}]"), port))
}

/// Whether `raw` is an acceptable place to download a clip update from: HTTPS on `github.com` or
/// `*.githubusercontent.com`. Plain HTTP is only allowed for loopback hosts, and only when the
/// caller opts in (unit tests), so a redirect can never downgrade the binary to cleartext.
pub fn is_allowed_download_url(raw: &str, allow_localhost: bool) -> bool {
    let Some(url) = Url::parse(raw) else {
        return false;
    };
    if allow_localhost && url.loopback() {
        return true;
    }
    let host = url.host.to_ascii_lowercase();
    url.secure
        && (host == "github.com"
            || host == "githubusercontent.com"
            || host.ends_with(".githubusercontent.com"))
}

/// Resolves a `Location` header against the URL that produced it.
fn resolve_redirect(base: &str, location: &str) -> Option<String> {
    let loc = location.trim();
    let absolute = ["https://", "http://"].iter().any(|scheme| {
        loc.get(..scheme.len()).is_some_and(|head| head.eq_ignore_ascii_case(scheme))
    });
    if absolute {
        return Some(loc.to_string());
    }
    let url = Url::parse(base).filter(|_| !loc.is_empty())?;
    let scheme = if url.secure { "https" } else { "http" };
    if let Some(rest) = loc.strip_prefix("//") {
        return Some(format!("{scheme}://{rest}"));
    }
    if loc.starts_with('/') {
        return Some(format!("{scheme}://{}{loc}", url.authority));
    }
    let base_path = url.path.split('?').next()?;
    let dir = &base_path[..base_path.rfind('/').map_or(1, |i| i + 1)];
    Some(format!("{scheme}://{}{dir}{loc}", url.authority))
}

// ---- HTTP -----------------------------------------------------------------------------------

struct HttpHandle(*mut std::ffi::c_void);

impl Drop for HttpHandle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                let _ = WinHttpCloseHandle(self.0);
            }
        }
    }
}

/// Wraps a WinHTTP handle, turning a null one into the OS error that produced it.
fn handle(raw: *mut std::ffi::c_void, what: &str) -> Result<HttpHandle, String> {
    if raw.is_null() {
        return Err(format!("{what} ({})", windows::core::Error::from_win32()));
    }
    Ok(HttpHandle(raw))
}

struct HttpResponse {
    status: u32,
    etag: Option<String>,
    location: Option<String>,
    body: Vec<u8>,
}

/// One request: everything except the URL, which the redirect loop replaces.
struct Get<'a> {
    headers: &'a [(&'a str, &'a str)],
    max_body: usize,
    allow_localhost: bool,
}

/// Follows up to [`MAX_REDIRECTS`] hops, validating each target before it is requested.
fn http_get(url: &str, get: &Get<'_>) -> Result<HttpResponse, String> {
    let mut current = url.to_string();
    for _ in 0..=MAX_REDIRECTS {
        let response = get_once(&current, get)?;
        if !matches!(response.status, 301 | 302 | 303 | 307 | 308) {
            return Ok(response);
        }
        let next = response
            .location
            .as_deref()
            .and_then(|location| resolve_redirect(&current, location))
            .ok_or_else(|| "The update server sent an invalid redirect.".to_string())?;
        if !is_allowed_download_url(&next, get.allow_localhost) {
            return Err(format!("Refused to download an update from an untrusted address: {next}"));
        }
        current = next;
    }
    Err("The update server redirected too many times.".into())
}

/// Connect, send, read status/ETag/Location/body. Redirects are [`http_get`]'s job.
fn get_once(url: &str, get: &Get<'_>) -> Result<HttpResponse, String> {
    let url = Url::parse(url).ok_or_else(|| format!("Invalid update URL: {url}"))?;
    // A sandboxed test server lives on loopback; never route that through the system proxy.
    let proxy = if get.allow_localhost && url.loopback() {
        WINHTTP_ACCESS_TYPE_NO_PROXY
    } else {
        WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY
    };
    unsafe {
        let session = handle(
            WinHttpOpen(user_agent(), proxy, PCWSTR::null(), PCWSTR::null(), 0),
            "Failed to initialize the HTTP client",
        )?;
        // Short timeouts: an update check must never stall shutdown or the UI.
        let _ = WinHttpSetTimeouts(session.0, 5_000, 5_000, 5_000, 15_000);
        let conn = handle(
            WinHttpConnect(session.0, &HSTRING::from(url.host.as_str()), url.port, 0),
            &format!("Could not connect to {}", url.host),
        )?;
        let flags = if url.secure { WINHTTP_FLAG_SECURE } else { WINHTTP_OPEN_REQUEST_FLAGS(0) };
        let req = handle(
            WinHttpOpenRequest(
                conn.0,
                w!("GET"),
                &HSTRING::from(url.path.as_str()),
                PCWSTR::null(),
                PCWSTR::null(),
                std::ptr::null(),
                flags,
            ),
            "Could not create the update request",
        )?;
        send(&req, get.headers)?;
        WinHttpReceiveResponse(req.0, std::ptr::null_mut())
            .map_err(|e| format!("No response from GitHub: {e}"))?;

        let mut status = 0u32;
        let mut len = std::mem::size_of::<u32>() as u32;
        WinHttpQueryHeaders(
            req.0,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            PCWSTR::null(),
            Some((&mut status as *mut u32).cast()),
            &mut len,
            std::ptr::null_mut(),
        )
        .map_err(|e| format!("Could not read the update response status: {e}"))?;
        Ok(HttpResponse {
            status,
            etag: query_header(req.0, WINHTTP_QUERY_ETAG),
            location: query_header(req.0, WINHTTP_QUERY_LOCATION),
            body: read_body(&req, get.max_body)?,
        })
    }
}

/// Applies the request policy and sends it.
fn send(req: &HttpHandle, headers: &[(&str, &str)]) -> Result<(), String> {
    // Manual redirects (every hop is validated against the download allow-list) and no connection
    // reuse: each request is a one-shot, so a pooled socket can only go stale.
    for feature in [WINHTTP_DISABLE_REDIRECTS, WINHTTP_DISABLE_KEEP_ALIVE] {
        unsafe {
            WinHttpSetOption(
                Some(req.0 as *const std::ffi::c_void),
                WINHTTP_OPTION_DISABLE_FEATURE,
                Some(&feature.to_ne_bytes()),
            )
        }
        .map_err(|e| format!("Could not configure the update request: {e}"))?;
    }
    let raw: String = headers.iter().map(|(name, value)| format!("{name}: {value}\r\n")).collect();
    if !raw.is_empty() {
        let wide: Vec<u16> = raw.encode_utf16().collect();
        unsafe {
            WinHttpAddRequestHeaders(req.0, &wide, WINHTTP_ADDREQ_FLAG_ADD | WINHTTP_ADDREQ_FLAG_REPLACE)
        }
        .map_err(|e| format!("Could not set update request headers: {e}"))?;
    }
    unsafe { WinHttpSendRequest(req.0, None, None, 0, 0, 0) }
        .map_err(|e| format!("Could not send the update request: {e}"))
}

/// Reads the response body, refusing anything past `max_body`.
fn read_body(req: &HttpHandle, max_body: usize) -> Result<Vec<u8>, String> {
    let mut body = Vec::new();
    loop {
        let mut avail = 0u32;
        if unsafe { WinHttpQueryDataAvailable(req.0, &mut avail) }.is_err() || avail == 0 {
            return Ok(body);
        }
        if body.len() + avail as usize > max_body {
            return Err("The update response was larger than clip expects.".into());
        }
        let mut chunk = vec![0u8; avail as usize];
        let mut read = 0u32;
        let failed = unsafe { WinHttpReadData(req.0, chunk.as_mut_ptr().cast(), avail, &mut read) };
        if failed.is_err() || read == 0 {
            return Ok(body);
        }
        body.extend_from_slice(&chunk[..read as usize]);
    }
}

/// Reads one response header as text (`WINHTTP_QUERY_*` info level).
fn query_header(req: *mut std::ffi::c_void, level: u32) -> Option<String> {
    // GitHub's signed release asset `Location` redirects routinely exceed 512 chars (~900 bytes);
    // probe the header size first instead of silently dropping long headers on
    // `ERROR_INSUFFICIENT_BUFFER`.
    const MAX_HEADER_BYTES: u32 = 64 * 1024;
    let mut len = 0u32;
    let mut index = 0u32;
    let sized = unsafe { WinHttpQueryHeaders(req, level, PCWSTR::null(), None, &mut len, &mut index) };
    if let Err(err) = sized {
        if err.code() != ERROR_INSUFFICIENT_BUFFER.to_hresult() {
            return None;
        }
    }
    if len == 0 || len > MAX_HEADER_BYTES {
        return None;
    }
    let mut buf = vec![0u16; (len as usize).div_ceil(2)];
    index = 0;
    unsafe {
        WinHttpQueryHeaders(req, level, PCWSTR::null(), Some(buf.as_mut_ptr().cast()), &mut len, &mut index)
    }
    .ok()?;
    // WinHTTP's returned length sometimes includes the terminating NUL and sometimes does not,
    // so trim both the NUL and surrounding whitespace instead of trusting an off-by-one.
    let text = String::from_utf16_lossy(&buf[..(len as usize / 2).min(buf.len())]);
    let trimmed = text.trim_matches(|c: char| c == '\0' || c.is_whitespace());
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

// ---- release metadata -----------------------------------------------------------------------

/// `/releases/latest` JSON, read leniently: a field a future GitHub drops must not fail a check.
#[derive(Deserialize, Default)]
#[serde(default)]
struct GhAsset {
    name: String,
    browser_download_url: String,
    size: u64,
    digest: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct GhRelease {
    tag_name: String,
    draft: bool,
    prerelease: bool,
    assets: Vec<GhAsset>,
}

/// Where the SHA-256 of a download comes from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Checksum {
    /// GitHub computed it: `digest: "sha256:<hex>"`.
    Inline(String),
    Both { digest: String, url: String },
    /// Published as a `clip.exe.sha256` asset.
    Sidecar(String),
}

impl Checksum {
    /// The expected hash, checking both sources when available.
    fn resolve(&self, allow_localhost: bool) -> Result<String, String> {
        match self {
            Self::Both { digest, url } => {
                let hash = fetch_sha256_sidecar(url, allow_localhost)?;
                if hash != *digest {
                    return Err("Release digest and checksum file disagree.".into());
                }
                Ok(hash)
            }
            Self::Inline(hex) => Ok(hex.clone()),
            Self::Sidecar(url) => fetch_sha256_sidecar(url, allow_localhost),
        }
    }
}

/// Downloads a `clip.exe.sha256` sidecar (`<hex>  clip.exe`) and returns its hash.
fn fetch_sha256_sidecar(url: &str, allow_localhost: bool) -> Result<String, String> {
    if !is_allowed_download_url(url, allow_localhost) {
        return Err("The checksum URL is not on GitHub.".into());
    }
    let response = http_get(url, &Get { headers: &[], max_body: MAX_SIDECAR_BYTES, allow_localhost })?;
    match response.status {
        200 => normalize_sha256(&String::from_utf8_lossy(&response.body))
            .ok_or_else(|| "The update checksum is not a SHA-256 hash.".to_string()),
        status => Err(format!("Could not download the update checksum (HTTP {status}).")),
    }
}

// ---- update check ---------------------------------------------------------------------------

/// A verified update, ready to download.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UpdateInfo {
    pub version: String,
    pub url: String,
    pub size: u64,
    /// Every update clip installs is verifiable: there is no "no checksum" state.
    pub checksum: Checksum,
}

/// Outcome of one check against `/releases/latest`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CheckStatus {
    /// `304 Not Modified`: the cached release is still the latest.
    NotModified,
    UpToDate,
    Available(UpdateInfo),
    /// `404`: no release published, or the repository is not visible to anonymous requests.
    NotPublished,
    /// `401`/`403`: private repository or rate limiting.
    Restricted,
}

/// A check result plus the ETag to cache for the next conditional request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CheckOutcome {
    pub status: CheckStatus,
    pub etag: Option<String>,
}

/// Queries the latest release and returns it only when it is newer than `current_ver`.
///
/// Drafts and pre-releases are skipped, and the asset URL must pass the download allow-list.
pub fn check_for_update(
    api_url: &str,
    current_ver: &str,
    etag: Option<&str>,
    allow_localhost: bool,
) -> Result<CheckOutcome, String> {
    let current = parse_version(current_ver)
        .ok_or_else(|| format!("Unrecognized current version: {current_ver}"))?;
    // The API host is not a download host, so it only has to be HTTPS (or loopback in tests).
    let api = Url::parse(api_url).ok_or_else(|| format!("Invalid update URL: {api_url}"))?;
    if !api.secure && !(allow_localhost && api.loopback()) {
        return Err("Update checks require an HTTPS API URL.".into());
    }

    let agent = format!("clip/{current_ver}");
    let mut headers = vec![
        ("Accept", "application/vnd.github+json"),
        ("User-Agent", agent.as_str()),
        ("Connection", "close"),
    ];
    if let Some(tag) = etag {
        headers.push(("If-None-Match", tag));
    }

    let get = Get { headers: &headers, max_body: MAX_JSON_BYTES, allow_localhost };
    let response = http_get(api_url, &get)?;
    let etag = response.etag.clone().or_else(|| etag.map(str::to_string));
    let status = match response.status {
        304 => CheckStatus::NotModified,
        404 => CheckStatus::NotPublished,
        401 | 403 => CheckStatus::Restricted,
        200 => release_status(&response.body, current, allow_localhost)?,
        other => return Err(format!("GitHub returned HTTP {other} while checking for updates.")),
    };
    Ok(CheckOutcome { status, etag })
}

/// The release described by a `200` body, offered only when it is newer and verifiable.
fn release_status(
    body: &[u8],
    current: (u64, u64, u64),
    allow_localhost: bool,
) -> Result<CheckStatus, String> {
    let unreadable = || "GitHub returned a release clip could not read.".to_string();
    let json = String::from_utf8_lossy(body);
    let release: GhRelease = serde_json::from_str(&json).map_err(|_| unreadable())?;
    let version = parse_version(&release.tag_name).ok_or_else(unreadable)?;
    if release.draft || release.prerelease || version <= current {
        return Ok(CheckStatus::UpToDate);
    }
    Ok(CheckStatus::Available(downloadable(&release, version, allow_localhost)?))
}

/// The installable form of `release`: an allowed asset URL plus a usable checksum.
fn downloadable(
    release: &GhRelease,
    version: (u64, u64, u64),
    allow_localhost: bool,
) -> Result<UpdateInfo, String> {
    let named = |wanted: &str| {
        release.assets.iter().find(|asset| {
            asset.name.eq_ignore_ascii_case(wanted) && !asset.browser_download_url.is_empty()
        })
    };
    let asset = named(ASSET_NAME)
        .ok_or_else(|| format!("Release {} has no clip.exe asset.", release.tag_name))?;
    if !is_allowed_download_url(&asset.browser_download_url, allow_localhost) {
        return Err("The release download URL is not on GitHub.".into());
    }
    // GitHub can compute digests itself (`digest: "sha256:<hex>"`); a release that omits one
    // publishes the hash as a `clip.exe.sha256` sidecar asset instead.
    let inline = asset
        .digest
        .as_deref()
        .and_then(|digest| digest.split_once(':'))
        .filter(|(kind, _)| kind.eq_ignore_ascii_case("sha256"))
        .and_then(|(_, hex)| normalize_sha256(hex));
    let checksum = match (inline, named(SIDECAR_NAME)) {
        (Some(digest), Some(sidecar)) => Checksum::Both {
            digest,
            url: sidecar.browser_download_url.clone(),
        },
        (Some(hex), None) => Checksum::Inline(hex),
        (None, Some(sidecar))
            if is_allowed_download_url(&sidecar.browser_download_url, allow_localhost) =>
        {
            Checksum::Sidecar(sidecar.browser_download_url.clone())
        }
        _ => {
            return Err(format!(
                "Release {} has no usable SHA-256 checksum.",
                release.tag_name
            ))
        }
    };
    Ok(UpdateInfo {
        version: format!("{}.{}.{}", version.0, version.1, version.2),
        url: asset.browser_download_url.clone(),
        size: asset.size,
        checksum,
    })
}

// ---- download and self-replacement ----------------------------------------------------------

/// Downloads, verifies and installs `info` over `current_exe`, returning the new version.
///
/// The running `clip.exe` is only touched after the download exceeds the size, PE header and
/// SHA-256 checks; any failure leaves the installed binary exactly as it was.
pub fn download_and_apply_update(
    current_exe: &Path,
    info: &UpdateInfo,
    allow_localhost: bool,
) -> Result<String, String> {
    let bytes = download_verified(info, allow_localhost)?;
    install_verified(current_exe, &bytes)?;
    Ok(info.version.clone())
}

pub(super) fn download_verified(info: &UpdateInfo, allow_localhost: bool) -> Result<Vec<u8>, String> {
    if !is_allowed_download_url(&info.url, allow_localhost) {
        return Err("The update download URL is not on GitHub.".into());
    }
    let expected = info.checksum.resolve(allow_localhost)?;
    let get = Get { headers: &[], max_body: MAX_DOWNLOAD_BYTES, allow_localhost };
    verified(http_get(&info.url, &get)?, info.size, &expected)
}

/// Keep verified bytes in memory until idle so a stale staged file can never be installed.
pub(super) fn install_verified(current_exe: &Path, bytes: &[u8]) -> Result<(), String> {

    // Written next to clip.exe (never to %TEMP%) so the final rename stays on one volume.
    let new_exe = current_exe.with_file_name(NEW_EXE_NAME);
    std::fs::write(&new_exe, bytes)
        .map_err(|e| format!("Could not save the update to {}: {e}", new_exe.display()))?;
    if let Err(e) = swap_exe_files(current_exe, &new_exe) {
        let _ = std::fs::remove_file(&new_exe);
        return Err(e);
    }
    Ok(())
}

pub(super) fn install_and_restart(
    exe: &Path,
    bytes: &[u8],
    hidden: bool,
    launch: impl FnOnce(&mut std::process::Command) -> std::io::Result<()>,
) -> Result<(), String> {
    install_verified(exe, bytes)?;
    let mut command = std::process::Command::new(exe);
    command.arg("--updated");
    if hidden {
        command.arg("--background");
    }
    if let Err(error) = launch(&mut command) {
        std::fs::rename(exe.with_file_name(OLD_EXE_NAME), exe)
            .map_err(|e| format!("Restart failed ({error}), rollback failed ({e})."))?;
        return Err(format!("Restart failed ({error}). Restored previous version."));
    }
    Ok(())
}

#[derive(Default)]
pub struct UpdateActivity {
    pub saves: usize,
    // Each queued trim or share holds a clone until its worker finishes.
    jobs: std::sync::Arc<()>,
    restarting: bool,
}

impl UpdateActivity {
    pub fn start_job(&self) -> Option<std::sync::Arc<()>> {
        (!self.restarting).then(|| self.jobs.clone())
    }

    pub fn can_save(&self) -> bool {
        !self.restarting
    }

    pub(super) fn claim_restart(&mut self) -> bool {
        if self.restarting || self.saves != 0 || std::sync::Arc::strong_count(&self.jobs) != 1 {
            return false;
        }
        self.restarting = true;
        true
    }

    pub(super) fn cancel_restart(&mut self) {
        self.restarting = false;
    }
}

/// The verified body of a download.
fn verified(response: HttpResponse, size: u64, expected: &str) -> Result<Vec<u8>, String> {
    if response.status != 200 {
        return Err(format!("Downloading the update failed (HTTP {}).", response.status));
    }
    let bytes = response.body;
    if bytes.is_empty() {
        return Err("The update download was empty.".into());
    }
    if size != 0 && bytes.len() as u64 != size {
        return Err(format!("The update download is incomplete ({} of {size} bytes).", bytes.len()));
    }
    if !bytes.starts_with(b"MZ") {
        return Err("The update download is not a Windows executable.".into());
    }
    let actual = sha256_hex(&bytes);
    if actual != expected {
        return Err(format!(
            "The update failed its security check (SHA-256 {actual}, expected {expected})."
        ));
    }
    Ok(bytes)
}

/// Replaces `current_exe` with an already-verified `new_exe`, keeping a rollback copy.
///
/// Windows lets a running executable be renamed, which is what makes this swap possible: the
/// running file becomes `clip.exe.old` and the verified download takes its place.
pub fn swap_exe_files(current_exe: &Path, new_exe: &Path) -> Result<(), String> {
    if !new_exe.is_file() {
        return Err(format!("The update file {} is missing.", new_exe.display()));
    }
    let old_exe = current_exe.with_file_name(OLD_EXE_NAME);
    let _ = std::fs::remove_file(&old_exe);
    std::fs::rename(current_exe, &old_exe).map_err(|e| {
        format!("Could not move {} aside for the update: {e}", current_exe.display())
    })?;
    if let Err(e) = std::fs::rename(new_exe, current_exe) {
        return Err(match std::fs::rename(&old_exe, current_exe) {
            Ok(()) => format!("Could not replace clip.exe ({e}); the previous version was restored."),
            Err(rollback) => format!(
                "Could not replace clip.exe ({e}) and could not restore the previous version ({rollback}). Start {} to recover.",
                old_exe.display()
            ),
        });
    }
    Ok(())
}

/// Removes `clip.exe.old` / `clip.exe.new` left behind by a successful or interrupted update.
pub fn cleanup_old_exe(current_exe: &Path) {
    let _ = std::fs::remove_file(current_exe.with_file_name(OLD_EXE_NAME));
    let _ = std::fs::remove_file(current_exe.with_file_name(NEW_EXE_NAME));
}

/// Removes `clip.exe.old`, returning `true` when it is absent or deleted.
pub fn cleanup_backup_exe(current_exe: &Path) -> bool {
    match std::fs::remove_file(current_exe.with_file_name(OLD_EXE_NAME)) {
        Ok(()) => true,
        Err(e) => e.kind() == std::io::ErrorKind::NotFound,
    }
}

// ---- UI-facing status -----------------------------------------------------------------------

/// The update lifecycle with its data, so a phase can never disagree with the version or message
/// rendered next to it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "phase", rename_all = "snake_case")]
pub enum UpdateState {
    /// No check has run yet.
    Idle,
    Checking,
    UpToDate,
    Available { version: String },
    Downloading,
    /// Downloaded and verified: clip is restarting into the new version.
    Ready { version: String },
    Failed { message: String },
}

/// Everything the Settings row and the titlebar pill need to render.
#[derive(Clone, Debug, Serialize)]
pub struct UpdateStatus {
    pub state: UpdateState,
    pub current_version: String,
}

impl Default for UpdateStatus {
    fn default() -> Self {
        Self { state: UpdateState::Idle, current_version: current_version().to_string() }
    }
}

impl UpdateStatus {
    /// Folds one check into the shared status. A background check never downgrades what the user
    /// already sees: only a manual one reports "up to date", "not published" or an error.
    pub fn after_check(&self, result: &Result<CheckOutcome, String>, manual: bool) -> Self {
        let available = matches!(self.state, UpdateState::Available { .. });
        let state = match result {
            Ok(CheckOutcome { status: CheckStatus::NotModified, .. }) if available || !manual => {
                self.state.clone()
            }
            Ok(outcome) => match &outcome.status {
                CheckStatus::NotModified | CheckStatus::UpToDate => UpdateState::UpToDate,
                CheckStatus::Available(info) => {
                    UpdateState::Available { version: info.version.clone() }
                }
                CheckStatus::NotPublished => self.manual_or(
                    manual,
                    UpdateState::Failed { message: "No clip release is published yet.".into() },
                ),
                CheckStatus::Restricted => self.manual_or(
                    manual,
                    UpdateState::Failed {
                        message: "GitHub did not allow the update check (the repository may be private)."
                            .into(),
                    },
                ),
            },
            Err(error) => self.manual_or(
                manual,
                UpdateState::Failed { message: error.clone() },
            ),
        };
        Self { state, current_version: self.current_version.clone() }
    }

    /// A background check only changes the state when it succeeds; a manual one always reports.
    fn manual_or(&self, manual: bool, state: UpdateState) -> UpdateState {
        if manual {
            state
        } else {
            self.state.clone()
        }
    }
}

#[cfg(test)]
#[path = "update_tests.rs"]
mod tests;
