//! Clip sharing via Cloudflare Worker + R2 (WinHTTP streaming upload + Windows clipboard copy).

use std::borrow::Cow;
use std::collections::HashMap;
use std::ffi::c_void;
use std::fmt::Write as _;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use serde::{de::DeserializeOwned, Deserialize, Serialize};
use windows::core::{w, Error, HSTRING, PCWSTR};
use windows::Win32::Foundation::{GlobalFree, BOOL, HANDLE, POINT};
use windows::Win32::Networking::WinHttp::*;
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, OpenClipboard, RegisterClipboardFormatW, SetClipboardData,
};
use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
use windows::Win32::UI::Shell::DROPFILES;

/// Every fallible share operation reports one message the UI can show verbatim.
type Res<T> = Result<T, String>;

const CHUNK_BYTES: usize = 64 * 1024;
/// File uploads stream through one reusable buffer of this size instead of loading the clip.
const UPLOAD_CHUNK_BYTES: usize = 256 * 1024;
const CF_UNICODETEXT: u32 = 13;
const CF_HDROP: u32 = 15;
/// `DROPEFFECT_COPY` from `oleidl.h`, written to the `Preferred DropEffect` clipboard format.
const DROPEFFECT_COPY: u32 = 1;
const CLIPBOARD_OPEN_ATTEMPTS: u32 = 10;
const CLIPBOARD_RETRY_DELAY: Duration = Duration::from_millis(20);
// 9 random bytes encode to exactly 12 base64url characters (72 bits of entropy).
const SHARE_SLUG_BYTES: usize = 9;
const BCRYPT_USE_SYSTEM_PREFERRED_RNG: u32 = 0x0000_0002;

const ADMIN_STATS_PATH: &str = "/admin/stats";
const ADMIN_SETTINGS_PATH: &str = "/admin/settings";
const ADMIN_CLIPS_PATH: &str = "/admin/clips";
const ADMIN_INVITES_PATH: &str = "/admin/invites";
const INVITE_PREFIX: &str = "clip-cf:";

#[link(name = "bcrypt")]
extern "system" {
    fn BCryptGenRandom(h: *mut c_void, buf: *mut u8, len: u32, flags: u32) -> i32;
}

pub struct ShareMeta<'a> {
    pub title: &'a str,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub thumb_png: Option<&'a [u8]>,
}

#[derive(Clone, Debug)]
pub struct ShareResult {
    pub url: String,
    pub video_url: String,
    pub slug: String,
}

/// Generates an unguessable share slug from 72 bits of CSPRNG entropy, base64url-encoded without
/// padding. Always 12 characters matching `[A-Za-z0-9_-]{12}`, so it satisfies the Worker's
/// `SLUG_RE` and cannot be enumerated like a filename stem.
pub fn random_share_slug() -> Res<String> {
    let mut buf = [0u8; SHARE_SLUG_BYTES];
    // SAFETY: `buf` is a valid, uniquely borrowed buffer of `buf.len()` bytes, and a null
    // algorithm handle is required when using the system-preferred RNG.
    let status = unsafe {
        BCryptGenRandom(std::ptr::null_mut(), buf.as_mut_ptr(), buf.len() as u32, BCRYPT_USE_SYSTEM_PREFERRED_RNG)
    };
    if status < 0 {
        return Err("Windows could not generate a secure share link.".into());
    }
    Ok(base64url_no_pad(&buf))
}

fn base64url_no_pad(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity((bytes.len() * 4).div_ceil(3));
    for chunk in bytes.chunks(3) {
        let n = u32::from_be_bytes([0, chunk[0], chunk.get(1).copied().unwrap_or(0), chunk.get(2).copied().unwrap_or(0)]);
        out.push(ALPHABET[(n >> 18) as usize & 0x3f] as char);
        out.push(ALPHABET[(n >> 12) as usize & 0x3f] as char);
        if chunk.len() > 1 {
            out.push(ALPHABET[(n >> 6) as usize & 0x3f] as char);
        }
        if chunk.len() > 2 {
            out.push(ALPHABET[n as usize & 0x3f] as char);
        }
    }
    out
}

/// Decodes base64url that may or may not carry `=` padding (invite codes are unpadded).
fn base64url_decode_no_pad(raw: &str) -> Res<Vec<u8>> {
    let unpadded = raw.trim_end_matches('=');
    if raw.len() - unpadded.len() > 2 || unpadded.len() % 4 == 1 {
        return Err("Invite code is not valid base64url.".into());
    }
    let mut out = Vec::with_capacity(unpadded.len() * 3 / 4);
    let (mut acc, mut bits) = (0u32, 0u32);
    for byte in unpadded.bytes() {
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'-' => 62,
            b'_' => 63,
            _ => return Err("Invite code is not valid base64url.".into()),
        } as u32;
        acc = (acc << 6) | value;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    Ok(out)
}

/// A parsed Worker base URL: scheme, host, port and optional path prefix.
struct Endpoint {
    https: bool,
    host: String,
    port: u16,
    origin: String,
    /// Empty, or a path that starts with `/` and does not end with one.
    base_path: String,
}

impl Endpoint {
    fn parse(raw: &str) -> Res<Self> {
        let trimmed = raw.trim().trim_end_matches('/');
        if trimmed.is_empty() {
            return Err("Set Share URL in the Cloudflare tab first.".into());
        }
        // A bare host is accepted as https; any other scheme is rejected.
        let (https, rest) = match trimmed.strip_prefix("http://") {
            Some(rest) => (false, rest),
            None => (true, trimmed.strip_prefix("https://").unwrap_or(trimmed)),
        };
        if rest.contains("://") {
            return Err("Share URL must start with https://.".into());
        }
        let (authority, raw_path) = rest.split_once('/').unwrap_or((rest, ""));
        if authority.is_empty() || authority.contains('@') || authority.chars().any(char::is_whitespace) {
            return Err("Share URL is invalid.".into());
        }
        let (host, port) = split_authority(authority, https)?;
        let bare = host.trim_matches(['[', ']']);
        if bare.is_empty() {
            return Err("Share URL host is empty.".into());
        }
        if !https && !matches!(bare, "localhost" | "127.0.0.1" | "::1") {
            return Err("Share URL must use https:// (http:// is only allowed for localhost).".into());
        }
        let scheme = if https { "https" } else { "http" };
        let origin = if port == default_port(https) { format!("{scheme}://{host}") } else { format!("{scheme}://{host}:{port}") };
        let path = raw_path.trim_matches('/');
        let base_path = if path.is_empty() { String::new() } else { format!("/{path}") };
        Ok(Self { https, host: bare.to_string(), port, origin, base_path })
    }

    /// `origin` plus the path prefix: the root every share URL is built from.
    fn base(&self) -> String {
        format!("{}{}", self.origin, self.base_path)
    }
}

/// Splits `host:port`, `[v6]:port` or a bare host into a host and a port.
fn split_authority(authority: &str, https: bool) -> Res<(String, u16)> {
    if let Some(rest) = authority.strip_prefix('[') {
        let (host, tail) = rest.split_once(']').ok_or("Share URL host is invalid.")?;
        let port = match tail {
            "" => default_port(https),
            _ => parse_port(tail.strip_prefix(':').ok_or("Share URL is invalid.")?)?,
        };
        return Ok((format!("[{host}]"), port));
    }
    match authority.rsplit_once(':') {
        Some((host, port)) => Ok((host.to_string(), parse_port(port)?)),
        None => Ok((authority.to_string(), default_port(https))),
    }
}

fn default_port(https: bool) -> u16 {
    if https { 443 } else { 80 }
}

fn parse_port(text: &str) -> Res<u16> {
    text.parse().map_err(|_| "Share URL port is invalid.".to_string())
}

/// Validates and normalizes a Worker base URL (`https://...`, or `http://localhost` for local dev).
pub fn normalize_base_url(raw: &str) -> Res<String> {
    Ok(Endpoint::parse(raw)?.base())
}

fn percent_encode_header(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

/// Trims an upload key and rejects empty or multi-line values with the caller's wording.
fn checked_key<'a>(raw: &'a str, empty: &str, invalid: &str) -> Res<&'a str> {
    let key = raw.trim();
    if key.is_empty() {
        return Err(empty.to_string());
    }
    if key.chars().any(|c| matches!(c, '\r' | '\n' | '\0')) {
        return Err(invalid.to_string());
    }
    Ok(key)
}

/// Validates a Worker identifier used inside a request path (`[A-Za-z0-9_-]+`).
fn path_id<'a>(raw: &'a str, what: &str) -> Res<&'a str> {
    let id = raw.trim();
    if id.is_empty() || !id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
        return Err(format!("{what} is invalid."));
    }
    Ok(id)
}

// ---- WinHTTP -------------------------------------------------------------------------------

/// Owned WinHTTP handle: sessions and requests are both closed through it.
struct Handle(*mut c_void);

impl Drop for Handle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: a live WinHTTP handle, closed exactly once here.
            unsafe {
                let _ = WinHttpCloseHandle(self.0);
            }
        }
    }
}

/// Request body, measured up front so WinHTTP can send a `Content-Length`.
#[derive(Clone, Copy)]
enum Body<'a> {
    Empty,
    Bytes(&'a [u8]),
    File(&'a Path),
}

impl Body<'_> {
    fn len(self) -> Res<u32> {
        let bytes = match self {
            Self::Empty => return Ok(0),
            Self::Bytes(bytes) => bytes.len() as u64,
            Self::File(path) => std::fs::metadata(path).map_err(|e| format!("Failed to read clip size: {e}"))?.len(),
        };
        u32::try_from(bytes).map_err(|_| "Clip is too large to upload in one request (over 4 GB).".to_string())
    }
}

/// `clip/<version>` — the crate version, so uploads and update checks never advertise a stale
/// hardcoded release.
fn user_agent() -> PCWSTR {
    static AGENT: std::sync::OnceLock<HSTRING> = std::sync::OnceLock::new();
    let agent = AGENT.get_or_init(|| HSTRING::from(concat!("clip/", env!("CARGO_PKG_VERSION"))));
    PCWSTR::from_raw(agent.as_ptr())
}

/// Opens a WinHTTP session with the app's user agent, proxy defaults and timeouts.
fn http_session() -> Res<Handle> {
    // SAFETY: the user agent outlives the call and all other parameters are null or valid.
    let session = Handle(unsafe { WinHttpOpen(user_agent(), WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, PCWSTR::null(), PCWSTR::null(), 0) });
    if session.0.is_null() {
        return Err(format!("Failed to initialize HTTP client ({})", Error::from_win32()));
    }
    // SAFETY: `session` is a live session handle.
    unsafe {
        let _ = WinHttpSetTimeouts(session.0, 10_000, 15_000, 60_000, 120_000);
    }
    Ok(session)
}

/// A Worker response: status plus the body decoded as text.
struct Reply {
    status: u32,
    body: String,
}

impl Reply {
    fn ok(&self) -> bool {
        (200..300).contains(&self.status)
    }
}

/// A validated Worker base URL and upload key: every upload and `/admin/*` call goes through it.
struct Worker {
    session: Handle,
    endpoint: Endpoint,
    key: String,
}

impl Worker {
    fn connect(base_url: &str, upload_key: &str) -> Res<Self> {
        let key = checked_key(upload_key, "Set Upload key in the Cloudflare tab first.", "Upload key contains invalid characters.")?;
        Ok(Self { session: http_session()?, endpoint: Endpoint::parse(base_url)?, key: key.to_string() })
    }

    /// Sends one request (`headers` follow `Authorization`) and reads the whole reply.
    fn send(&self, method: PCWSTR, path: &str, headers: &[String], body: Body<'_>) -> Res<Reply> {
        let (endpoint, total_len) = (&self.endpoint, body.len()?);
        let mut all = format!("Authorization: Bearer {}\r\n", self.key);
        for header in headers {
            all.push_str(header);
            all.push_str("\r\n");
        }
        let wide: Vec<u16> = all.encode_utf16().collect();
        let request_path = HSTRING::from(format!("{}{path}", endpoint.base_path));
        // SAFETY: every handle is owned by a `Handle` and every buffer outlives its WinHTTP call.
        unsafe {
            let conn = Handle(WinHttpConnect(self.session.0, &HSTRING::from(endpoint.host.as_str()), endpoint.port, 0));
            if conn.0.is_null() {
                return Err(format!("Connection failed ({})", Error::from_win32()));
            }
            let flags = if endpoint.https { WINHTTP_FLAG_SECURE } else { WINHTTP_OPEN_REQUEST_FLAGS(0) };
            let req = Handle(WinHttpOpenRequest(conn.0, method, &request_path, PCWSTR::null(), PCWSTR::null(), std::ptr::null(), flags));
            if req.0.is_null() {
                return Err(format!("Failed to create HTTP request ({})", Error::from_win32()));
            }
            http_err("set request headers", WinHttpAddRequestHeaders(req.0, &wide, WINHTTP_ADDREQ_FLAG_ADD | WINHTTP_ADDREQ_FLAG_REPLACE))?;
            http_err("send request", WinHttpSendRequest(req.0, None, None, 0, total_len, 0))?;
            write_body(req.0, body)?;
            http_err("receive response", WinHttpReceiveResponse(req.0, std::ptr::null_mut()))?;
            Ok(Reply { status: status_of(req.0)?, body: read_body(req.0)? })
        }
    }

    /// Sends a JSON (or body-less) request and decodes the reply, naming `action` on failure.
    fn call<T: DeserializeOwned>(&self, method: PCWSTR, path: &str, action: &str, payload: Option<String>) -> Res<T> {
        let (headers, body) = match &payload {
            Some(json) => (vec!["Content-Type: application/json".to_string()], Body::Bytes(json.as_bytes())),
            None => (Vec::new(), Body::Empty),
        };
        let reply = self.send(method, path, &headers, body)?;
        if !reply.ok() {
            return Err(admin_failure(action, reply.status, &reply.body));
        }
        serde_json::from_str(&reply.body).map_err(|e| format!("Unexpected Worker response to {action}: {e}"))
    }
}

/// Streams the body so a multi-GB clip never sits in memory.
fn write_body(req: *mut c_void, body: Body<'_>) -> Res<()> {
    match body {
        Body::Empty => Ok(()),
        Body::Bytes(bytes) => bytes.chunks(CHUNK_BYTES).try_for_each(|chunk| write_all(req, chunk)),
        Body::File(path) => {
            let mut file = File::open(path).map_err(|e| format!("Failed to open clip file: {e}"))?;
            let mut buf = vec![0u8; UPLOAD_CHUNK_BYTES];
            // Fill the whole buffer each round so a large chunk never waits on a short read.
            loop {
                let mut filled = 0;
                while filled < buf.len() {
                    match file.read(&mut buf[filled..]) {
                        Ok(0) => break,
                        Ok(n) => filled += n,
                        Err(e) => return Err(format!("Failed to read clip file: {e}")),
                    }
                }
                if filled == 0 {
                    return Ok(());
                }
                write_all(req, &buf[..filled])?;
            }
        }
    }
}

fn write_all(req: *mut c_void, mut data: &[u8]) -> Res<()> {
    while !data.is_empty() {
        let mut written = 0;
        // SAFETY: `data` is readable for `data.len()` bytes for the duration of the call.
        http_err("upload data", unsafe { WinHttpWriteData(req, Some(data.as_ptr().cast()), data.len() as u32, &mut written) })?;
        if written == 0 {
            return Err("Upload connection closed unexpectedly.".into());
        }
        data = &data[written as usize..];
    }
    Ok(())
}

/// Maps a WinHTTP failure to the message the UI shows.
fn http_err<T>(what: &str, result: windows::core::Result<T>) -> Res<T> {
    result.map_err(|e| format!("Failed to {what}: {e}"))
}

fn status_of(req: *mut c_void) -> Res<u32> {
    let (mut status, mut status_len) = (0u32, std::mem::size_of::<u32>() as u32);
    // SAFETY: `status` is a live `u32` that `status_len` describes, as WinHTTP expects.
    let query = unsafe {
        WinHttpQueryHeaders(req, WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER, PCWSTR::null(), Some(std::ptr::from_mut(&mut status).cast()), &mut status_len, std::ptr::null_mut())
    };
    http_err("read HTTP status", query)?;
    Ok(status)
}

fn read_body(req: *mut c_void) -> Res<String> {
    const MAX_BODY: usize = 16 * 1024 * 1024;
    let mut bytes = Vec::new();
    loop {
        let mut available = 0u32;
        // SAFETY: `available` is a live out-parameter of the documented size.
        if unsafe { WinHttpQueryDataAvailable(req, &mut available) }.is_err() || available == 0 {
            break;
        }
        let start = bytes.len();
        if available as usize > MAX_BODY - start {
            return Err("Share response exceeds 16 MiB.".into());
        }
        bytes.resize(start + available as usize, 0);
        let mut read = 0u32;
        // SAFETY: the tail of `bytes` is reserved for `available` bytes of response data.
        let result = unsafe { WinHttpReadData(req, bytes[start..].as_mut_ptr().cast(), available, &mut read) };
        if result.is_err() || read == 0 {
            bytes.truncate(start);
            break;
        }
        bytes.truncate(start + read as usize);
    }
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

// ---- upload --------------------------------------------------------------------------------

/// Worker reply to an upload: the ids/URLs it may override, or its error text.
#[derive(Default, Deserialize)]
struct UploadReply {
    url: Option<String>,
    #[serde(rename = "videoUrl")]
    video_url: Option<String>,
    id: Option<String>,
    error: Option<String>,
}

impl UploadReply {
    /// Keeps the Worker's id/URL overrides and falls back to the slug we generated.
    fn into_result(self, slug: String, base: &str) -> ShareResult {
        let slug = self.id.unwrap_or(slug);
        let url = self.url.unwrap_or_else(|| format!("{base}/{slug}"));
        let video_url = self.video_url.unwrap_or_else(|| format!("{base}/{slug}.mp4"));
        ShareResult { url, video_url, slug }
    }
}

/// Uploads a clip (and optional thumbnail) to the configured Cloudflare Worker without re-encoding.
pub fn upload_clip(base_url: &str, upload_key: &str, clip_path: &Path, meta: &ShareMeta<'_>) -> Res<ShareResult> {
    let worker = Worker::connect(base_url, upload_key)?;
    // Each share gets a fresh unguessable slug; the clip date/time stays the display title.
    let slug = random_share_slug()?;

    // A thumbnail is a bonus: when it fails the clip still uploads without one.
    let thumb_headers = ["Content-Type: image/png".to_string()];
    let has_thumb = meta.thumb_png.filter(|png| !png.is_empty()).is_some_and(|png| {
        worker.send(w!("PUT"), &format!("/upload/{slug}.png"), &thumb_headers, Body::Bytes(png)).is_ok_and(|reply| reply.ok())
    });

    let mut headers = vec!["Content-Type: video/mp4".to_string(), format!("X-Clip-Title: {}", percent_encode_header(meta.title))];
    if let Some((width, height)) = meta.width.zip(meta.height).filter(|(w, h)| *w > 0 && *h > 0) {
        headers.push(format!("X-Clip-Width: {width}"));
        headers.push(format!("X-Clip-Height: {height}"));
    }
    if has_thumb {
        headers.push("X-Clip-Has-Thumb: 1".to_string());
    }

    let reply = worker.send(w!("PUT"), &format!("/upload/{slug}.mp4"), &headers, Body::File(clip_path));
    if has_thumb && !reply.as_ref().is_ok_and(|r| r.ok()) {
        let _ = worker.send(w!("DELETE"), &format!("/admin/thumbnails/{slug}"), &[], Body::Empty);
    }
    let reply = reply?;
    let parsed: UploadReply = serde_json::from_str(&reply.body).unwrap_or_default();
    if matches!(reply.status, 401 | 403) {
        return Err("Upload rejected: check Upload key in the Cloudflare tab.".into());
    }
    if !reply.ok() {
        return Err(upload_failure(&reply, parsed.error.as_deref()));
    }
    Ok(parsed.into_result(slug, &worker.endpoint.base()))
}

/// Turns a rejected upload into a message the UI can show verbatim.
fn upload_failure(reply: &Reply, error: Option<&str>) -> String {
    let detail = error
        .filter(|text| !text.is_empty())
        .map_or_else(|| reply.body.trim().chars().take(160).collect(), str::to_string);
    if detail.is_empty() {
        format!("Upload failed with HTTP {}.", reply.status)
    } else {
        format!("Upload failed (HTTP {}): {detail}", reply.status)
    }
}

// ---- Worker admin API ----------------------------------------------------------------------

/// Who the configured upload key identifies.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    Owner,
    Friend,
}

/// Bucket state reported by the Worker's `/admin/stats`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all(deserialize = "camelCase"))]
pub struct R2Stats {
    // The Worker speaks camelCase; Tauri IPC (and app.js) keep snake_case.
    pub role: Role,
    pub label: Option<String>,
    pub used_bytes: u64,
    pub clip_count: u64,
    pub object_count: u64,
    pub bucket_used_bytes: u64,
    pub bucket_clip_count: u64,
    pub free_tier_bytes: u64,
    pub quota_bytes: u64,
    pub ttl_seconds: u64,
    pub friends: Vec<R2Friend>,
}

/// One friend invite as listed in the Owner's `/admin/stats`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all(deserialize = "camelCase"))]
pub struct R2Friend {
    pub id: String,
    pub label: String,
    pub ttl_seconds: u64,
    pub quota_bytes: u64,
    pub used_bytes: u64,
    pub clip_count: u64,
}

/// Which clips a purge deletes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PurgeScope {
    Mine,
    All,
}

impl PurgeScope {
    /// The `scope` query value and the verb used in failure messages.
    fn describe(self) -> (&'static str, &'static str) {
        match self {
            Self::Mine => ("mine", "delete your R2 clips"),
            Self::All => ("all", "delete every R2 clip"),
        }
    }
}

/// Whether revoking an invite also deletes the clips its holder uploaded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RevokeClips {
    Keep,
    Delete,
}

impl From<bool> for RevokeClips {
    fn from(delete: bool) -> Self {
        if delete { Self::Delete } else { Self::Keep }
    }
}

/// How many clips a purge or a revoke removed.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all(deserialize = "camelCase"))]
pub struct DeletedClips {
    pub deleted_clips: u64,
}

/// A freshly minted invite. `invite_code` embeds the raw token, so it never crosses IPC: the
/// runtime copies it to the clipboard and hands the UI only [`R2Friend`].
pub struct CreatedR2Invite {
    pub friend: R2Friend,
    pub invite_code: String,
}

#[derive(Deserialize)]
struct DeletedObjects {
    #[serde(rename = "deletedObjects")]
    deleted_objects: u64,
}

#[derive(Deserialize)]
struct TtlSettings {
    #[serde(rename = "ttlSeconds")]
    ttl_seconds: u64,
}

/// Worker's `POST /admin/invites` payload back to us; `token` is the secret half of the invite.
#[derive(Deserialize)]
#[serde(rename_all(deserialize = "camelCase"))]
struct WorkerInviteResponse {
    id: String,
    label: String,
    token: String,
    ttl_seconds: u64,
    quota_bytes: u64,
}

impl WorkerInviteResponse {
    fn into_created_invite(self, invite_code: String) -> CreatedR2Invite {
        let friend = R2Friend {
            id: self.id,
            label: self.label,
            ttl_seconds: self.ttl_seconds,
            quota_bytes: self.quota_bytes,
            used_bytes: 0,
            clip_count: 0,
        };
        CreatedR2Invite { friend, invite_code }
    }
}

/// Turns a failed `/admin/*` response into a message the UI can show verbatim.
fn admin_failure(action: &str, status: u32, body: &str) -> String {
    #[derive(Deserialize)]
    struct WorkerError {
        error: Option<String>,
    }
    // Read the Worker's JSON error first: `/admin/invites/*` answers 404 for an unknown invite,
    // which must not be mistaken for a stale Worker deployment.
    let worker_error: Option<WorkerError> = serde_json::from_str(body).ok();
    let detail = worker_error.as_ref().and_then(|e| e.error.as_deref()).filter(|text| !text.is_empty());
    // A Worker deployed before the admin API existed answers 404/405 without JSON.
    if matches!(status, 404 | 405) && detail.is_none() {
        return "Worker needs redeploy: run npx wrangler deploy in worker/.".to_string();
    }
    if status == 403 {
        return "Action not allowed for a friend invite.".to_string();
    }
    if status == 401 {
        return "Admin request rejected: check Upload key.".to_string();
    }
    let text = detail.map_or_else(|| body.trim().chars().take(160).collect::<String>(), str::to_string);
    if text.is_empty() {
        format!("Failed to {action} (HTTP {status}).")
    } else {
        format!("Failed to {action} (HTTP {status}): {text}")
    }
}

/// Reads storage usage, clip counts and the current auto-delete TTL from the Worker.
pub fn fetch_r2_stats(base_url: &str, upload_key: &str) -> Res<R2Stats> {
    Worker::connect(base_url, upload_key)?.call(w!("GET"), ADMIN_STATS_PATH, "read R2 storage", None)
}

/// Sets how long clips live in R2 (`0` keeps them forever) and returns the stored value.
pub fn set_r2_ttl(base_url: &str, upload_key: &str, ttl_seconds: u64) -> Res<u64> {
    let payload = serde_json::json!({ "ttlSeconds": ttl_seconds }).to_string();
    let saved: TtlSettings = Worker::connect(base_url, upload_key)?.call(w!("PUT"), ADMIN_SETTINGS_PATH, "save the auto-delete setting", Some(payload))?;
    Ok(saved.ttl_seconds)
}

/// Deletes the caller's clips (`Mine`) or every clip in the bucket (`All`).
pub fn delete_all_r2_clips(base_url: &str, upload_key: &str, scope: PurgeScope) -> Res<DeletedClips> {
    let (query, action) = scope.describe();
    let path = format!("{ADMIN_CLIPS_PATH}?scope={query}");
    Worker::connect(base_url, upload_key)?.call(w!("DELETE"), &path, action, None)
}

/// Deletes one shared clip's video and thumbnail from R2, returning how many objects went away.
pub fn delete_r2_clip(base_url: &str, upload_key: &str, slug: &str) -> Res<u64> {
    let path = format!("{ADMIN_CLIPS_PATH}/{}", path_id(slug, "Clip slug")?);
    let deleted: DeletedObjects = Worker::connect(base_url, upload_key)?.call(w!("DELETE"), &path, "delete the shared clip", None)?;
    Ok(deleted.deleted_objects)
}

/// Mints a friend invite and packs its base URL + token into a shareable `clip-cf:` code.
pub fn create_r2_invite(base_url: &str, upload_key: &str, label: &str, quota_bytes: u64) -> Res<CreatedR2Invite> {
    let label = label.trim();
    if label.is_empty() {
        return Err("Enter a name for the friend invite.".into());
    }
    if label.chars().any(|c| matches!(c, '\r' | '\n' | '\0')) {
        return Err("Friend name must be a single line.".into());
    }
    let payload = serde_json::json!({ "label": label, "quotaBytes": quota_bytes }).to_string();
    let reply: WorkerInviteResponse = Worker::connect(base_url, upload_key)?.call(w!("POST"), ADMIN_INVITES_PATH, "create the friend invite", Some(payload))?;
    let invite_code = encode_invite_code(base_url, &reply.token)?;
    Ok(reply.into_created_invite(invite_code))
}

/// Revokes one friend invite, optionally deleting the clips its holder uploaded.
pub fn revoke_r2_invite(base_url: &str, upload_key: &str, id: &str, clips: RevokeClips) -> Res<DeletedClips> {
    let deleted = u8::from(clips == RevokeClips::Delete);
    let path = format!("{ADMIN_INVITES_PATH}/{}?deleteClips={deleted}", path_id(id, "Invite id")?);
    Worker::connect(base_url, upload_key)?.call(w!("DELETE"), &path, "revoke the friend invite", None)
}

// ---- invite codes --------------------------------------------------------------------------

/// Packs a Worker base URL and upload key into a `clip-cf:` invite code for a friend.
pub fn encode_invite_code(base_url: &str, upload_key: &str) -> Res<String> {
    let base = normalize_base_url(base_url)?;
    let key = checked_key(upload_key, "Invite has no upload key.", "Upload key contains invalid characters.")?;
    let payload = serde_json::json!({ "v": 1, "url": base, "key": key });
    let bytes = serde_json::to_vec(&payload).map_err(|e| format!("Failed to pack invite code: {e}"))?;
    Ok(format!("{INVITE_PREFIX}{}", base64url_no_pad(&bytes)))
}

/// Unpacks a `clip-cf:` invite code into a normalized base URL and its upload key.
pub fn decode_invite_code(raw: &str) -> Res<(String, String)> {
    #[derive(Deserialize)]
    struct InvitePayload {
        v: u32,
        url: String,
        key: String,
    }

    let encoded = raw.trim().strip_prefix(INVITE_PREFIX).ok_or("Invite code must start with clip-cf:.")?;
    if encoded.is_empty() {
        return Err("Invite code is empty.".into());
    }
    let payload: InvitePayload = serde_json::from_slice(&base64url_decode_no_pad(encoded)?)
        .map_err(|_| "Invite code is damaged or incomplete.".to_string())?;
    if payload.v != 1 {
        return Err(format!("Invite code version {} is not supported.", payload.v));
    }
    let key = checked_key(&payload.key, "Invite code has no upload key.", "Invite code has an invalid upload key.")?;
    Ok((normalize_base_url(&payload.url)?, key.to_string()))
}

// ---- Windows clipboard ---------------------------------------------------------------------

/// Opens the clipboard (retrying while another process holds it), clears it, runs `fill`, closes.
fn with_clipboard(fill: impl FnOnce() -> Res<()>) -> Res<()> {
    let opened = (0..CLIPBOARD_OPEN_ATTEMPTS).any(|_| {
        // SAFETY: `None` associates the clipboard with the calling task.
        let ok = unsafe { OpenClipboard(None) }.is_ok();
        if !ok {
            std::thread::sleep(CLIPBOARD_RETRY_DELAY);
        }
        ok
    });
    if !opened {
        return Err("Clipboard is busy.".into());
    }
    // SAFETY: the clipboard is open, as `EmptyClipboard` requires.
    let res = unsafe { EmptyClipboard() }.map_err(|e| format!("Failed to clear clipboard: {e}")).and_then(|()| fill());
    // SAFETY: the clipboard was opened above and is closed exactly once here.
    let _ = unsafe { CloseClipboard() };
    res
}

/// Hands `bytes` to the open clipboard as `format`, freeing the block if Windows rejects it.
fn put_clipboard(format: u32, bytes: &[u8]) -> Res<()> {
    if bytes.is_empty() {
        return Err("Clipboard payload is empty.".into());
    }
    // SAFETY: `bytes` is a valid slice and the clipboard owns the block once accepted.
    unsafe {
        let hmem = GlobalAlloc(GMEM_MOVEABLE, bytes.len()).map_err(|e| format!("Failed to allocate clipboard memory: {e}"))?;
        let ptr = GlobalLock(hmem);
        if ptr.is_null() {
            let _ = GlobalFree(hmem);
            return Err("Failed to lock clipboard memory.".into());
        }
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr.cast::<u8>(), bytes.len());
        let _ = GlobalUnlock(hmem);
        if let Err(e) = SetClipboardData(format, HANDLE(hmem.0)) {
            // The clipboard rejected the block, so it is still ours to free.
            let _ = GlobalFree(hmem);
            return Err(format!("Failed to write clipboard: {e}"));
        }
    }
    Ok(())
}

/// Copies UTF-8 text to the Windows clipboard (`CF_UNICODETEXT`).
pub fn copy_to_clipboard(text: &str) -> Res<()> {
    let mut wide: Vec<u16> = text.encode_utf16().collect();
    wide.push(0);
    // SAFETY: `u16` has no padding, so the vector holds exactly `wide.len() * 2` readable bytes.
    let bytes = unsafe { std::slice::from_raw_parts(wide.as_ptr().cast::<u8>(), wide.len() * 2) };
    with_clipboard(|| put_clipboard(CF_UNICODETEXT, bytes))
}

/// Removes a Win32 verbatim (`\\?\`) prefix so paths round-trip through shell APIs.
fn strip_verbatim_prefix(path: &str) -> Cow<'_, str> {
    if path.get(..8).is_some_and(|p| p.eq_ignore_ascii_case(r"\\?\UNC\")) {
        return Cow::Owned(format!(r"\\{}", &path[8..]));
    }
    match path.strip_prefix(r"\\?\") {
        Some(rest) => Cow::Borrowed(rest),
        None => Cow::Borrowed(path),
    }
}

/// Serializes a `CF_HDROP` payload: a `DROPFILES` header, the UTF-16LE path, then a double NUL.
pub fn build_hdrop_bytes(path: &Path) -> Res<Vec<u8>> {
    let raw = path.to_string_lossy();
    if raw.trim().is_empty() {
        return Err("Clip path is empty.".into());
    }
    let normalized = strip_verbatim_prefix(&raw);
    let header = DROPFILES {
        pFiles: std::mem::size_of::<DROPFILES>() as u32,
        pt: POINT { x: 0, y: 0 },
        fNC: BOOL(0),
        fWide: BOOL(1),
    };
    // SAFETY: `DROPFILES` is `#[repr(C)]` plain data, so all of its bytes are initialized.
    let head = unsafe { std::slice::from_raw_parts(std::ptr::from_ref(&header).cast::<u8>(), std::mem::size_of::<DROPFILES>()) };
    let units = normalized.encode_utf16().flat_map(u16::to_le_bytes);
    Ok(head.iter().copied().chain(units).chain([0u8; 4]).collect())
}

/// Copies a clip file to the Windows clipboard as `CF_HDROP` so Explorer can paste it.
pub fn copy_file_to_clipboard(path: &Path) -> Res<()> {
    if !path.is_file() {
        return Err("Clip file not found.".into());
    }
    let payload = build_hdrop_bytes(path)?;
    let effect = DROPEFFECT_COPY.to_le_bytes();
    with_clipboard(|| {
        put_clipboard(CF_HDROP, &payload)?;
        // Best effort: ask Explorer to copy rather than move or link the pasted file.
        // SAFETY: the format name is a NUL-terminated wide string literal.
        let format = unsafe { RegisterClipboardFormatW(w!("Preferred DropEffect")) };
        if format != 0 {
            let _ = put_clipboard(format, &effect);
        }
        Ok(())
    })
}

// ---- upload store --------------------------------------------------------------------------

/// A successfully uploaded clip, remembered so an unchanged file is never uploaded twice.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ShareRecord {
    pub url: String,
    pub video_url: String,
    pub slug: String,
    pub base_url: String,
    pub size_bytes: u64,
    pub modified_ms: u64,
}

/// Persistent, reloadable index of uploaded clips keyed by normalized file path.
#[derive(Clone)]
pub struct ShareStore(Arc<StoreInner>);

struct StoreInner {
    path: PathBuf,
    records: Mutex<HashMap<String, ShareRecord>>,
    /// Serializes disk writes so a stale snapshot can never overwrite a newer one.
    io: Mutex<()>,
}

impl ShareStore {
    /// Loads the record map from `path`, starting empty when the file is missing or invalid.
    pub fn load(path: PathBuf) -> Self {
        let records = std::fs::read(&path)
            .ok()
            .and_then(|bytes| {
                let text = String::from_utf8_lossy(&bytes);
                serde_json::from_str(text.strip_prefix('\u{feff}').unwrap_or(&text)).ok()
            })
            .unwrap_or_default();
        Self(Arc::new(StoreInner { path, records: Mutex::new(records), io: Mutex::new(()) }))
    }

    /// Returns the record for `path` when the file and share target are both unchanged.
    pub fn get_matching(&self, path: &Path, size_bytes: u64, modified_ms: u64, base_url: &str) -> Option<ShareRecord> {
        let records = self.records();
        records
            .get(&share_record_key(path))
            .filter(|rec| rec.size_bytes == size_bytes && rec.modified_ms == modified_ms && same_base(&rec.base_url, base_url))
            .cloned()
    }

    /// Runs `f` with a single lock over the stored records (used by gallery scans to avoid
    /// locking the mutex once per clip).
    pub fn with_records<R>(&self, f: impl FnOnce(&HashMap<String, ShareRecord>) -> R) -> R {
        f(&self.records())
    }

    pub fn record(&self, path: &Path, record: ShareRecord) {
        self.records().insert(share_record_key(path), record);
        self.persist();
    }

    /// Drops the record for `path` and returns it, so callers can clean up its R2 object too.
    pub fn remove(&self, path: &Path) -> Option<ShareRecord> {
        let removed = self.records().remove(&share_record_key(path));
        if removed.is_some() {
            self.persist();
        }
        removed
    }

    /// The record of `path` on this share target, even if the file changed since it was uploaded.
    pub fn get_for_base(&self, path: &Path, base_url: &str) -> Option<ShareRecord> {
        self.records().get(&share_record_key(path)).filter(|rec| same_base(&rec.base_url, base_url)).cloned()
    }

    /// Drops records whose shared clip is gone. One listing clears nearly all of them; only slugs it
    /// does not mention (uploaded with another key, or a Worker that cannot list yet) are checked one
    /// by one. The video HEAD reads R2 directly, including its expiry policy.
    pub(crate) fn reconcile(&self, base: &str, key: &str) -> Res<usize> {
        #[derive(Deserialize)]
        struct Listing {
            slugs: std::collections::HashSet<String>,
        }
        if !self.with_records(|records| records.values().any(|r| same_base(&r.base_url, base))) {
            return Ok(0);
        }
        let worker = Worker::connect(base, key)?;
        let reply = worker.send(w!("GET"), ADMIN_CLIPS_PATH, &[], Body::Empty)?;
        let listed = Some(reply)
            .filter(Reply::ok)
            .and_then(|reply| serde_json::from_str::<Listing>(&reply.body).ok())
            .map_or_else(Default::default, |listing| listing.slugs);
        self.prune_missing(base, |slug| {
            if listed.contains(slug) {
                return Ok(false);
            }
            let slug = path_id(slug, "Clip slug")?;
            let reply = worker.send(w!("HEAD"), &format!("/{slug}.mp4"), &[], Body::Empty)?;
            match reply.status {
                200 => Ok(false),
                404 => Ok(true),
                status => Err(format!("Could not verify shared clip (HTTP {status})")),
            }
        })
    }

    fn prune_missing(&self, base: &str, mut missing: impl FnMut(&str) -> Res<bool>) -> Res<usize> {
        // Never hold the cache lock over HTTP. Commit only a successful scan and
        // preserve uploads that replaced a record while the requests were running.
        let slugs = self.with_records(|records| {
            records.values()
                .filter(|r| same_base(&r.base_url, base))
                .map(|r| r.slug.clone())
                .collect::<Vec<_>>()
        });
        let mut absent = std::collections::HashSet::new();
        for slug in slugs {
            if missing(&slug)? {
                absent.insert(slug);
            }
        }
        let removed = {
            let mut records = self.records();
            let before = records.len();
            records.retain(|_, r| !absent.contains(&r.slug) || !same_base(&r.base_url, base));
            before - records.len()
        };
        if removed > 0 {
            self.persist();
        }
        Ok(removed)
    }

    /// Forgets every cached upload pointing at `base_url`, e.g. after the bucket was wiped.
    /// Returns how many records were dropped so the caller can skip work when nothing matched.
    pub fn remove_for_base(&self, base_url: &str) -> usize {
        let removed = {
            let mut records = self.records();
            let before = records.len();
            records.retain(|_, rec| !same_base(&rec.base_url, base_url));
            before - records.len()
        };
        if removed > 0 {
            self.persist();
        }
        removed
    }

    pub fn migrate(&self, from: &Path, to: &Path) {
        let mut records = self.records();
        let Some(record) = records.remove(&share_record_key(from)) else {
            return;
        };
        records.insert(share_record_key(to), record);
        drop(records);
        self.persist();
    }

    fn records(&self) -> MutexGuard<'_, HashMap<String, ShareRecord>> {
        self.0.records.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Serializes the map, then atomically replaces the backing file.
    ///
    /// `io` is held across serialize-write-rename so concurrent saves keep their order, while the
    /// records are only locked long enough to snapshot them. Readers never wait on disk I/O.
    fn persist(&self) {
        let _io = self.0.io.lock().unwrap_or_else(PoisonError::into_inner);
        let Ok(json) = serde_json::to_vec(&*self.records()) else { return };

        if let Some(parent) = self.0.path.parent().filter(|p| !p.as_os_str().is_empty()) {
            let _ = std::fs::create_dir_all(parent);
        }
        let tmp = temp_sibling_path(&self.0.path);
        if std::fs::write(&tmp, &json).is_err() || std::fs::rename(&tmp, &self.0.path).is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
    }
}

/// Compares two Worker base URLs, ignoring surrounding whitespace and trailing slashes.
fn same_base(left: &str, right: &str) -> bool {
    left.trim().trim_end_matches('/') == right.trim().trim_end_matches('/')
}

/// Normalizes a clip path into a stable, case-insensitive store key.
fn share_record_key(path: &Path) -> String {
    strip_verbatim_prefix(&path.to_string_lossy()).to_lowercase()
}

fn temp_sibling_path(path: &Path) -> PathBuf {
    let mut name = path.file_name().map_or_else(|| "share-records.json".into(), |n| n.to_os_string());
    name.push(".tmp");
    path.with_file_name(name)
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64url_no_pad_matches_rfc4648_vectors() {
        assert_eq!(base64url_no_pad(b""), "");
        assert_eq!(base64url_no_pad(b"f"), "Zg");
        assert_eq!(base64url_no_pad(b"fo"), "Zm8");
        assert_eq!(base64url_no_pad(b"foo"), "Zm9v");
        assert_eq!(base64url_no_pad(b"foob"), "Zm9vYg");
        assert_eq!(base64url_no_pad(b"fooba"), "Zm9vYmE");
        assert_eq!(base64url_no_pad(b"foobar"), "Zm9vYmFy");
        assert_eq!(base64url_no_pad(&[0xfb, 0xff]), "-_8");
    }

    #[test]
    fn random_share_slug_is_url_safe_and_fixed_length() {
        let slug = random_share_slug().unwrap();
        assert_eq!(slug.len(), 12);
        assert!(slug.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'));
    }

    #[test]
    fn random_share_slug_is_unique_across_calls() {
        let mut seen = std::collections::HashSet::new();
        for _ in 0..64 {
            let slug = random_share_slug().unwrap();
            assert_eq!(slug.len(), 12);
            assert!(seen.insert(slug), "duplicate share slug generated");
        }
    }

    fn hdrop_u32(bytes: &[u8], offset: usize) -> u32 {
        u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap())
    }

    fn hdrop_path(bytes: &[u8]) -> String {
        assert_eq!(hdrop_u32(bytes, 0), 20, "pFiles must point past the 20-byte header");
        let body = &bytes[20..bytes.len() - 4];
        let units: Vec<u16> = body
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        String::from_utf16(&units).unwrap()
    }

    #[test]
    fn hdrop_bytes_have_dropfiles_header() {
        let path = Path::new(r"C:\clips\clip.mp4");
        let bytes = build_hdrop_bytes(path).unwrap();
        assert_eq!(hdrop_u32(&bytes, 0), 20); // pFiles
        assert_eq!(hdrop_u32(&bytes, 4), 0); // pt.x
        assert_eq!(hdrop_u32(&bytes, 8), 0); // pt.y
        assert_eq!(hdrop_u32(&bytes, 12), 0); // fNC
        assert_eq!(hdrop_u32(&bytes, 16), 1); // fWide
        let expected_len = 20 + path.to_string_lossy().encode_utf16().count() * 2 + 4;
        assert_eq!(bytes.len(), expected_len);
    }

    #[test]
    fn hdrop_bytes_strip_verbatim_prefixes() {
        let plain = build_hdrop_bytes(Path::new(r"C:\clips\clip.mp4")).unwrap();
        assert_eq!(hdrop_path(&plain), r"C:\clips\clip.mp4");

        let drive = build_hdrop_bytes(Path::new(r"\\?\C:\clips\clip.mp4")).unwrap();
        assert_eq!(hdrop_path(&drive), r"C:\clips\clip.mp4");
        assert_eq!(drive[20..], plain[20..]);

        let unc = build_hdrop_bytes(Path::new(r"\\?\UNC\server\share\clip.mp4")).unwrap();
        assert_eq!(hdrop_path(&unc), r"\\server\share\clip.mp4");
    }

    #[test]
    fn hdrop_bytes_encode_utf16le_with_double_nul() {
        let bytes = build_hdrop_bytes(Path::new(r"C:\clips\ü.mp4")).unwrap();
        assert_eq!(hdrop_path(&bytes), r"C:\clips\ü.mp4");
        assert_eq!(&bytes[bytes.len() - 4..], &[0, 0, 0, 0]);

        let expected: Vec<u8> = r"C:\clips\ü.mp4"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        assert_eq!(&bytes[20..20 + expected.len()], expected.as_slice());
    }

    #[test]
    fn hdrop_bytes_reject_empty_path() {
        assert!(build_hdrop_bytes(Path::new("")).is_err());
        assert!(build_hdrop_bytes(Path::new("   ")).is_err());
    }

    #[test]
    fn normalize_base_url_handles_schemes_and_trailing_slashes() {
        assert_eq!(
            normalize_base_url("clips.example.com/").unwrap(),
            "https://clips.example.com"
        );
        assert_eq!(
            normalize_base_url("https://clips.example.com///").unwrap(),
            "https://clips.example.com"
        );
        assert_eq!(
            normalize_base_url("http://127.0.0.1:8787/").unwrap(),
            "http://127.0.0.1:8787"
        );
        // A path prefix stays a path: it must never be glued onto the host name.
        for raw in ["https://example.com/clips", "example.com/clips/", "https://example.com//clips//"] {
            assert_eq!(normalize_base_url(raw).unwrap(), "https://example.com/clips");
        }
        assert_eq!(normalize_base_url("http://localhost:8787/a/b").unwrap(), "http://localhost:8787/a/b");
        assert!(normalize_base_url("http://clips.example.com").is_err());
        assert!(normalize_base_url("").is_err());
    }

    fn test_store_dir(tag: &str) -> PathBuf {
        use std::sync::atomic::{AtomicU32, Ordering};
        static COUNTER: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "clip-share-store-{}-{}-{}",
            std::process::id(),
            tag,
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn sample_record(base_url: &str) -> ShareRecord {
        ShareRecord {
            url: format!("{base_url}/abc123"),
            video_url: format!("{base_url}/abc123.mp4"),
            slug: "abc123".into(),
            base_url: base_url.into(),
            size_bytes: 1024,
            modified_ms: 1_700_000_000_000,
        }
    }

    fn matches(store: &ShareStore, path: &Path, base_url: &str) -> bool {
        store
            .get_matching(path, 1024, 1_700_000_000_000, base_url)
            .is_some()
    }

    #[test]
    fn share_store_load_missing_file_starts_empty() {
        let dir = test_store_dir("missing");
        let store = ShareStore::load(dir.join("share-records.json"));
        assert!(!matches(&store, &dir.join("clip.mp4"), "https://clips.example.com"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn share_store_load_tolerates_invalid_json() {
        let dir = test_store_dir("invalid");
        let path = dir.join("share-records.json");
        std::fs::write(&path, b"not json").unwrap();
        let store = ShareStore::load(path.clone());
        let clip = Path::new(r"C:\clips\clip.mp4");
        assert!(!matches(&store, clip, "https://clips.example.com"));

        store.record(clip, sample_record("https://clips.example.com"));
        assert!(matches(&ShareStore::load(path), clip, "https://clips.example.com"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn share_store_load_strips_utf8_bom() {
        let dir = test_store_dir("bom");
        let path = dir.join("share-records.json");
        let clip = Path::new(r"C:\clips\clip.mp4");
        let mut map = HashMap::new();
        map.insert(share_record_key(clip), sample_record("https://clips.example.com"));
        let mut json = b"\xEF\xBB\xBF".to_vec();
        json.extend_from_slice(&serde_json::to_vec(&map).unwrap());
        std::fs::write(&path, json).unwrap();

        assert!(matches(&ShareStore::load(path), clip, "https://clips.example.com"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn share_store_record_persists_across_reloads() {
        let dir = test_store_dir("persist");
        let path = dir.join("share-records.json");
        let clip = Path::new(r"C:\clips\clip.mp4");
        let store = ShareStore::load(path.clone());
        store.record(clip, sample_record("https://clips.example.com"));
        assert!(!path.with_file_name("share-records.json.tmp").exists());

        let reloaded = ShareStore::load(path);
        let record = reloaded
            .get_matching(clip, 1024, 1_700_000_000_000, "https://clips.example.com")
            .expect("record must survive a reload");
        assert_eq!(record.slug, "abc123");
        assert_eq!(record.url, "https://clips.example.com/abc123");
        assert_eq!(record.video_url, "https://clips.example.com/abc123.mp4");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn share_store_get_matching_requires_unchanged_file_and_target() {
        let dir = test_store_dir("matching");
        let store = ShareStore::load(dir.join("share-records.json"));
        let clip = Path::new(r"C:\clips\clip.mp4");
        let base = "https://clips.example.com";
        store.record(clip, sample_record("https://clips.example.com/"));

        assert!(matches(&store, clip, base));
        assert!(matches(&store, clip, " https://clips.example.com/ "));
        assert!(store.get_matching(clip, 1025, 1_700_000_000_000, base).is_none());
        assert!(store.get_matching(clip, 1024, 1_700_000_000_001, base).is_none());
        assert!(store.get_matching(clip, 1024, 1_700_000_000_000, "https://other.example.com").is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reconcile_only_removes_confirmed_missing_unchanged_uploads() {
        let dir = test_store_dir("reconcile");
        let path = dir.join("share-records.json");
        let store = ShareStore::load(path.clone());
        let base = "https://clips.example.com";
        let other = "https://other.example.com";
        for slug in ["gone", "live", "changed", "other"] {
            let mut rec = sample_record(if slug == "other" { other } else { base });
            rec.slug = slug.into();
            store.record(Path::new(slug), rec);
        }
        let mut calls = 0;
        assert!(store.prune_missing(base, |_| {
            calls += 1;
            if calls == 2 { Err("offline".into()) } else { Ok(true) }
        }).is_err());
        assert_eq!(store.with_records(HashMap::len), 4);
        assert_eq!(store.prune_missing(base, |slug| {
            if slug == "changed" {
                store.record(Path::new(slug), sample_record(base));
            }
            Ok(slug != "live")
        }), Ok(1));
        let saved = ShareStore::load(path);
        assert!(!matches(&saved, Path::new("gone"), base));
        assert!(matches(&saved, Path::new("live"), base));
        assert!(matches(&saved, Path::new("changed"), base));
        assert!(matches(&saved, Path::new("other"), other));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn share_store_migrate_moves_and_persists_record() {
        let dir = test_store_dir("migrate");
        let path = dir.join("share-records.json");
        let store = ShareStore::load(path.clone());
        let base = "https://clips.example.com";
        let from = Path::new(r"C:\clips\old.mp4");
        let to = Path::new(r"C:\clips\new.mp4");
        store.record(from, sample_record(base));
        store.migrate(from, to);

        assert!(!matches(&store, from, base));
        assert!(matches(&store, to, base));
        let reloaded = ShareStore::load(path);
        assert!(!matches(&reloaded, from, base));
        assert!(matches(&reloaded, to, base));

        store.migrate(Path::new(r"C:\clips\ghost.mp4"), Path::new(r"C:\clips\ghost2.mp4"));
        assert!(!matches(&store, Path::new(r"C:\clips\ghost2.mp4"), base));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn share_store_remove_deletes_and_persists() {
        let dir = test_store_dir("remove");
        let path = dir.join("share-records.json");
        let store = ShareStore::load(path.clone());
        let clip = Path::new(r"C:\clips\clip.mp4");
        let base = "https://clips.example.com";
        store.record(clip, sample_record(base));
        let removed = store.remove(clip).expect("existing record is returned");

        assert_eq!(removed.slug, "abc123");
        assert!(!matches(&store, clip, base));
        assert!(!matches(&ShareStore::load(path), clip, base));
        store.remove(clip);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn r2_stats_deserialize_worker_camel_case_fields() {
        let stats: R2Stats = serde_json::from_str(
            r#"{"ok":true,"role":"owner","label":null,"usedBytes":44302417,"clipCount":4,"objectCount":8,"expiredCount":1,"bucketUsedBytes":90000000,"bucketClipCount":9,"bucketObjectCount":18,"freeTierBytes":10000000000,"quotaBytes":0,"ttlSeconds":259200,"friends":[{"id":"inv_1","label":"Alex","ttlSeconds":604800,"quotaBytes":2000000000,"createdAt":1795785000000,"usedBytes":1234,"clipCount":2,"objectCount":4}]}"#,
        )
        .unwrap();
        assert_eq!(
            stats,
            R2Stats {
                role: Role::Owner,
                label: None,
                used_bytes: 44_302_417,
                clip_count: 4,
                object_count: 8,
                bucket_used_bytes: 90_000_000,
                bucket_clip_count: 9,
                free_tier_bytes: 10_000_000_000,
                quota_bytes: 0,
                ttl_seconds: 259_200,
                friends: vec![R2Friend {
                    id: "inv_1".to_string(),
                    label: "Alex".to_string(),
                    ttl_seconds: 604_800,
                    quota_bytes: 2_000_000_000,
                    used_bytes: 1_234,
                    clip_count: 2,
                }],
            }
        );
        assert_eq!(
            serde_json::to_string(&stats).unwrap(),
            concat!(
                r#"{"role":"owner","label":null,"used_bytes":44302417,"clip_count":4,"object_count":8,"bucket_used_bytes":90000000,"bucket_clip_count":9,"free_tier_bytes":10000000000,"quota_bytes":0,"ttl_seconds":259200,"friends":["#,
                r#"{"id":"inv_1","label":"Alex","ttl_seconds":604800,"quota_bytes":2000000000,"used_bytes":1234,"clip_count":2}]}"#,
            )
        );
    }

    #[test]
    fn invite_response_deserialize_and_convert() {
        let resp: WorkerInviteResponse = serde_json::from_str(
            r#"{"ok":true,"id":"f_1a2b3c4d","label":"Alex","token":"dG9rZW4","ttlSeconds":604800,"quotaBytes":2000000000,"createdAt":1795785000000}"#,
        )
        .unwrap();
        assert_eq!(resp.ttl_seconds, 604_800);
        assert_eq!(resp.quota_bytes, 2_000_000_000);

        let created = resp.into_created_invite("clip-cf:example".to_string());
        assert_eq!(created.invite_code, "clip-cf:example");
        assert_eq!(
            created.friend,
            R2Friend {
                id: "f_1a2b3c4d".to_string(),
                label: "Alex".to_string(),
                ttl_seconds: 604_800,
                quota_bytes: 2_000_000_000,
                used_bytes: 0,
                clip_count: 0,
            }
        );
    }

    #[test]
    fn r2_stats_deserialize_friend_role_with_quota() {
        let stats: R2Stats = serde_json::from_str(
            r#"{"ok":true,"role":"friend","label":"Alex","usedBytes":500,"clipCount":1,"objectCount":2,"expiredCount":0,"bucketUsedBytes":9000,"bucketClipCount":3,"bucketObjectCount":6,"freeTierBytes":10000000000,"quotaBytes":2000000000,"ttlSeconds":0,"friends":[]}"#,
        )
        .unwrap();
        assert_eq!(stats.role, Role::Friend);
        assert_eq!(stats.label.as_deref(), Some("Alex"));
        assert_eq!(stats.quota_bytes, 2_000_000_000);
        assert!(stats.friends.is_empty());
    }

    #[test]
    fn purge_result_deserialize_worker_camel_case_fields() {
        let result: DeletedClips = serde_json::from_str(
            r#"{"ok":true,"scope":"all","deletedObjects":8,"deletedClips":4}"#,
        )
        .unwrap();
        assert_eq!(result, DeletedClips { deleted_clips: 4 });
        assert_eq!(
            serde_json::to_string(&result).unwrap(),
            r#"{"deleted_clips":4}"#
        );
    }

    #[test]
    fn revoke_result_deserialize_worker_camel_case_fields() {
        let result: DeletedClips = serde_json::from_str(
            r#"{"ok":true,"id":"inv_1","deletedObjects":3,"deletedClips":2}"#,
        )
        .unwrap();
        assert_eq!(result, DeletedClips { deleted_clips: 2 });
        assert_eq!(
            serde_json::to_string(&result).unwrap(),
            r#"{"deleted_clips":2}"#
        );
    }

    #[test]
    fn invite_code_round_trips_both_ways() {
        let encoded = encode_invite_code("https://clips.example.com/", " s3cret ").unwrap();
        assert!(encoded.starts_with("clip-cf:"));
        assert_eq!(
            decode_invite_code(&encoded).unwrap(),
            ("https://clips.example.com".to_string(), "s3cret".to_string())
        );
        // Pasted codes often carry surrounding whitespace.
        assert_eq!(
            decode_invite_code(&format!("  {encoded}\n")).unwrap(),
            ("https://clips.example.com".to_string(), "s3cret".to_string())
        );
    }

    #[test]
    fn invite_code_accepts_padded_base64url() {
        let encoded = encode_invite_code("https://clips.example.com", "key").unwrap();
        let raw = encoded.strip_prefix("clip-cf:").unwrap();
        let mut padded = raw.to_string();
        while !padded.len().is_multiple_of(4) {
            padded.push('=');
        }
        assert_eq!(
            decode_invite_code(&format!("clip-cf:{padded}")).unwrap(),
            ("https://clips.example.com".to_string(), "key".to_string())
        );
    }

    #[test]
    fn invite_code_rejects_bad_input() {
        let err = decode_invite_code("https://clips.example.com").unwrap_err();
        assert!(err.contains("clip-cf:"), "{err}");

        let err = decode_invite_code("clip-cf:").unwrap_err();
        assert!(err.contains("empty"), "{err}");

        let err = decode_invite_code("clip-cf:not*base64").unwrap_err();
        assert!(err.contains("base64url"), "{err}");

        let err = decode_invite_code(&format!(
            "clip-cf:{}",
            base64url_no_pad(b"not json")
        ))
        .unwrap_err();
        assert!(err.contains("damaged"), "{err}");

        let http = base64url_no_pad(br#"{"v":1,"url":"http://clips.example.com","key":"k"}"#);
        let err = decode_invite_code(&format!("clip-cf:{http}")).unwrap_err();
        assert!(err.contains("https"), "{err}");

        let newline = base64url_no_pad(br#"{"v":1,"url":"https://clips.example.com","key":"a\nb"}"#);
        let err = decode_invite_code(&format!("clip-cf:{newline}")).unwrap_err();
        assert!(err.contains("upload key"), "{err}");

        let empty_key = base64url_no_pad(br#"{"v":1,"url":"https://clips.example.com","key":"  "}"#);
        let err = decode_invite_code(&format!("clip-cf:{empty_key}")).unwrap_err();
        assert!(err.contains("no upload key"), "{err}");

        let old = base64url_no_pad(br#"{"v":2,"url":"https://clips.example.com","key":"k"}"#);
        let err = decode_invite_code(&format!("clip-cf:{old}")).unwrap_err();
        assert!(err.contains("version 2"), "{err}");
    }

    #[test]
    fn encode_invite_code_rejects_bad_targets() {
        assert!(encode_invite_code("https://clips.example.com", "  ").is_err());
        assert!(encode_invite_code("https://clips.example.com", "a\nb").is_err());
        assert!(encode_invite_code("http://clips.example.com", "key").is_err());
    }

    #[test]
    fn base64url_decode_no_pad_matches_encoder() {
        for bytes in [&b""[..], &b"f"[..], &b"fo"[..], &b"foo"[..], &b"foobar"[..], &[0xfb, 0xff][..]] {
            let encoded = base64url_no_pad(bytes);
            assert_eq!(base64url_decode_no_pad(&encoded).unwrap(), bytes);
        }
        assert!(base64url_decode_no_pad("Zg=").is_ok());
        assert!(base64url_decode_no_pad("a").is_err());
        assert!(base64url_decode_no_pad("=== ").is_err());
    }

    #[test]
    fn admin_failure_explains_common_rejections() {
        assert!(admin_failure("read", 404, "Not Found")
            .contains("Worker needs redeploy"));
        assert!(admin_failure("read", 405, "").contains("Worker needs redeploy"));
        assert!(admin_failure("revoke", 401, "")
            .contains("check Upload key"));
        assert!(admin_failure("create", 403, "")
            .contains("Action not allowed for a friend invite."));
        // An invite that no longer exists must surface the Worker's own message.
        let not_found = admin_failure("revoke", 404, r#"{"error":"Invite not found"}"#);
        assert!(not_found.contains("Invite not found"), "{not_found}");
        assert!(!not_found.contains("redeploy"), "{not_found}");
    }

    #[test]
    fn share_store_remove_for_base_clears_only_that_worker() {
        let dir = test_store_dir("remove-base");
        let path = dir.join("share-records.json");
        let store = ShareStore::load(path.clone());
        let base = "https://clips.example.com";
        let other = "https://other.example.com";
        let first = Path::new(r"C:\clips\a.mp4");
        let second = Path::new(r"C:\clips\b.mp4");
        let kept = Path::new(r"C:\clips\c.mp4");
        store.record(first, sample_record(base));
        store.record(second, sample_record(&format!("{base}/")));
        store.record(kept, sample_record(other));

        // A trailing slash in either the argument or the stored record must not matter.
        assert_eq!(store.remove_for_base(&format!("{base}/")), 2);
        assert!(!matches(&store, first, base));
        assert!(!matches(&store, second, base));
        assert!(matches(&store, kept, other));

        let reloaded = ShareStore::load(path);
        assert!(!matches(&reloaded, first, base));
        assert!(!matches(&reloaded, second, base));
        assert!(matches(&reloaded, kept, other));

        assert_eq!(store.remove_for_base(base), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn share_store_keys_ignore_case_and_verbatim_prefix() {
        let dir = test_store_dir("keys");
        let store = ShareStore::load(dir.join("share-records.json"));
        let base = "https://clips.example.com";
        store.record(Path::new(r"\\?\C:\Clips\Clip.MP4"), sample_record(base));

        assert!(matches(&store, Path::new(r"C:\clips\clip.mp4"), base));
        assert!(matches(&store, Path::new(r"\\?\C:\CLIPS\CLIP.mp4"), base));
        assert_eq!(share_record_key(Path::new(r"\\?\c:\Clips\Clip.MP4")), r"c:\clips\clip.mp4");
        assert_eq!(
            share_record_key(Path::new(r"\\?\UNC\Server\Share\Clip.MP4")),
            r"\\server\share\clip.mp4"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
