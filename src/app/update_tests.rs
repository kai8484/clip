//! Unit tests for [`super`]: the module keeps them out of the shipped code.

use super::*;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

/// The installed version the tests pretend to run.
const VERSION: &str = "0.1.0";

/// The whole update path: download, verify, then replace `current_exe`. Returns the new version.
fn download_and_apply_update(current_exe: &Path, info: &UpdateInfo, allow_localhost: bool) -> Result<String, String> {
    let bytes = download_verified(info, allow_localhost)?;
    install_verified(current_exe, &bytes)?;
    Ok(info.version.clone())
}

/// A directory that deletes itself, so a test needs no cleanup lines.
struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "clip-update-test-{}-{}-{tag}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn write(&self, name: &str, bytes: &[u8]) -> PathBuf {
        let path = self.path(name);
        std::fs::write(&path, bytes).unwrap();
        path
    }

    fn path(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn fake_exe(tag: &str) -> Vec<u8> {
    let mut bytes = b"MZ".to_vec();
    bytes.extend_from_slice(tag.as_bytes());
    bytes
}

fn update_info(url: &str, bytes: &[u8]) -> UpdateInfo {
    UpdateInfo {
        version: "0.1.1".into(),
        url: url.to_string(),
        size: bytes.len() as u64,
        checksum: Checksum::Inline(sha256_hex(bytes)),
    }
}

fn release_json(tag: &str, asset_url: &str, size: u64, sha: Option<&str>) -> String {
    let digest = sha.map_or_else(String::new, |sha| format!(r#""digest":"sha256:{sha}","#));
    format!(
        r#"{{"tag_name":"{tag}","draft":false,"prerelease":false,"assets":[{{"name":"clip.exe","browser_download_url":"{asset_url}","size":{size},{digest}"content_type":"application/octet-stream"}}]}}"#
    )
}

/// The status a `200` body produces for a release newer than [`VERSION`].
fn release_status_of(json: &str) -> CheckStatus {
    release_status(json.as_bytes(), (0, 1, 0), true).unwrap()
}

// ---- mock loopback server ----

struct MockResponse {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl MockResponse {
    fn new(status: u16, body: impl Into<Vec<u8>>) -> Self {
        Self { status, headers: Vec::new(), body: body.into() }
    }

    fn json(status: u16, body: &str) -> Self {
        Self::new(status, body.as_bytes()).header("Content-Type", "application/json")
    }

    fn header(mut self, name: &str, value: &str) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }
}

/// A loopback HTTP server; each connection is answered by `handler(path, headers)`.
struct MockServer {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    paths: Arc<Mutex<Vec<String>>>,
    thread: Option<JoinHandle<()>>,
}

impl MockServer {
    fn start<F>(handler: F) -> Self
    where
        F: Fn(&str, &str) -> MockResponse + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let paths = Arc::new(Mutex::new(Vec::new()));
        let handler = Arc::new(handler);
        let (thread_stop, thread_paths) = (stop.clone(), paths.clone());
        let thread = std::thread::spawn(move || {
            while !thread_stop.load(Ordering::Relaxed) {
                let Ok((mut stream, _)) = listener.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                // Windows inherits the listener's non-blocking mode on accept.
                let _ = stream.set_nonblocking(false);
                let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                let Some((path, headers)) = read_request(&mut stream) else {
                    continue;
                };
                thread_paths.lock().unwrap().push(path.clone());
                let _ = write_response(&mut stream, handler(&path, &headers));
            }
        });
        Self { addr, stop, paths, thread: Some(thread) }
    }

    fn url(&self, path: &str) -> String {
        format!("http://{}{path}", self.addr)
    }

    fn paths(&self) -> Vec<String> {
        self.paths.lock().unwrap().clone()
    }
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn read_request(stream: &mut TcpStream) -> Option<(String, String)> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 2048];
    while let Ok(n) = stream.read(&mut chunk) {
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
        if buf.windows(4).any(|w| w == b"\r\n\r\n") {
            break;
        }
    }
    let text = String::from_utf8_lossy(&buf).into_owned();
    let mut lines = text.split("\r\n");
    let path = lines.next()?.split(' ').nth(1)?.to_string();
    Some((path, lines.collect::<Vec<_>>().join("\r\n")))
}

fn write_response(stream: &mut TcpStream, response: MockResponse) -> std::io::Result<()> {
    let reason = match response.status {
        200 => "OK",
        302 => "Found",
        304 => "Not Modified",
        403 => "Forbidden",
        404 => "Not Found",
        _ => "Error",
    };
    let mut head = format!(
        "HTTP/1.1 {} {reason}\r\nConnection: close\r\nContent-Length: {}\r\n",
        response.status,
        response.body.len()
    );
    for (name, value) in &response.headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    let mut out = head.into_bytes();
    out.extend_from_slice(b"\r\n");
    out.extend_from_slice(&response.body);
    stream.write_all(&out)?;
    stream.flush()
}

/// The mock server's own base URL, taken from the request's `Host` header.
fn host_base(headers: &str) -> String {
    for line in headers.lines() {
        let lower = line.to_ascii_lowercase();
        if let Some(host) = lower.strip_prefix("host: ") {
            return format!("http://{host}");
        }
    }
    String::new()
}

// ---- versions ----

#[test]
fn parse_version_accepts_short_and_full_forms() {
    for (raw, expected) in [
        ("v0.1", (0, 1, 0)),
        ("v0.1.0", (0, 1, 0)),
        ("0.1.1", (0, 1, 1)),
        ("v1.2.3", (1, 2, 3)),
        ("  v10.20.30 ", (10, 20, 30)),
        ("V0.1", (0, 1, 0)),
    ] {
        assert_eq!(parse_version(raw), Some(expected), "{raw:?}");
    }
}

#[test]
fn parse_version_rejects_invalid_and_prerelease_tags() {
    for raw in [
        "", "v", "clip", "0.1.0-beta", "v0.1.0-rc.1", "0.1.0+build5", "0.1.0.1",
        "0..1", "0.1.", ".1.0", "v-1.0.0", "one.two.three",
    ] {
        assert_eq!(parse_version(raw), None, "expected {raw:?} to be rejected");
    }
}

// ---- SHA-256 ----

#[test]
fn sha256_hex_matches_nist_vectors() {
    let vectors: [(&[u8], &str); 3] = [
        (b"", "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"),
        (b"abc", "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"),
        (
            b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq",
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1",
        ),
    ];
    for (input, expected) in vectors {
        assert_eq!(sha256_hex(input), expected);
    }
}

#[test]
fn sha256_hex_hashes_every_padding_length() {
    // 55/56/64 bytes straddle the padding boundary where a naive implementation breaks.
    for len in 0..=70 {
        let hash = sha256_hex(&vec![b'a'; len]);
        assert_eq!(hash.len(), 64, "length {len}");
        assert!(hash.bytes().all(|b| b.is_ascii_hexdigit()), "length {len}");
    }
    assert_eq!(
        sha256_hex(&vec![b'a'; 1_000_000]),
        "cdc76e5c9914fb9281a1c7e284d73e67f1809a48a497200e046d39ccc7112cd0"
    );
}

// ---- URLs ----

#[test]
fn allowed_download_urls_are_github_over_https() {
    for raw in [
        "https://github.com/kai8484/clip/releases/download/v0.1.0/clip.exe",
        "https://objects.githubusercontent.com/github-production-release-asset/1/clip.exe",
        "https://release-assets.githubusercontent.com/github-production-release-asset/1464774055/clip.exe?sig=abc",
        "https://github.com",
    ] {
        assert!(is_allowed_download_url(raw, false), "{raw}");
    }
}

#[test]
fn disallowed_download_urls_are_rejected() {
    for raw in [
        "http://github.com/kai8484/clip/clip.exe",
        "https://example.com/clip.exe",
        "https://evil-githubusercontent.com/clip.exe",
        "https://github.com.evil.com/clip.exe",
        "https://user@github.com/clip.exe",
        "ftp://github.com/clip.exe",
        "https://raw.githubusercontent .com/clip.exe",
        "",
        "not a url",
    ] {
        assert!(!is_allowed_download_url(raw, false), "expected {raw:?} to be rejected");
    }
}

#[test]
fn localhost_downloads_need_an_explicit_opt_in() {
    assert!(is_allowed_download_url("http://127.0.0.1:8080/clip.exe", true));
    assert!(is_allowed_download_url("http://localhost:9000/clip.exe", true));
    assert!(!is_allowed_download_url("http://127.0.0.1:8080/clip.exe", false));
    assert!(!is_allowed_download_url("http://localhost/clip.exe", false));
}

#[test]
fn redirects_resolve_relative_locations() {
    for (base, location, expected) in [
        ("https://api.github.com/repos/x/y", "/a/b", Some("https://api.github.com/a/b")),
        ("https://api.github.com/repos/x/y", "z", Some("https://api.github.com/repos/x/z")),
        (
            "https://api.github.com/repos/x/y",
            "https://objects.githubusercontent.com/a",
            Some("https://objects.githubusercontent.com/a"),
        ),
        (
            "https://github.com/a",
            "HTTPS://release-assets.githubusercontent.com/b",
            Some("HTTPS://release-assets.githubusercontent.com/b"),
        ),
        ("https://github.com/a", "", None),
    ] {
        assert_eq!(resolve_redirect(base, location).as_deref(), expected, "{location:?}");
    }
}

// ---- release metadata ----

#[test]
fn release_status_offers_a_newer_release_with_its_digest() {
    let bytes = fake_exe("release");
    let sha = sha256_hex(&bytes);
    let json =
        release_json("v0.1.1", "https://github.com/x/clip.exe", bytes.len() as u64, Some(&sha));
    assert_eq!(
        release_status_of(&json),
        CheckStatus::Available(UpdateInfo {
            version: "0.1.1".into(),
            url: "https://github.com/x/clip.exe".into(),
            size: bytes.len() as u64,
            checksum: Checksum::Inline(sha),
        })
    );
}

#[test]
fn release_status_falls_back_to_the_sidecar_asset() {
    let json = r#"{"tag_name":"v0.2","assets":[
        {"name":"clip.exe","browser_download_url":"https://github.com/x/clip.exe","size":12},
        {"name":"clip.exe.sha256","browser_download_url":"https://github.com/x/clip.exe.sha256"}]}"#;
    assert_eq!(
        release_status_of(json),
        CheckStatus::Available(UpdateInfo {
            version: "0.2.0".into(),
            url: "https://github.com/x/clip.exe".into(),
            size: 12,
            checksum: Checksum::Sidecar("https://github.com/x/clip.exe.sha256".into()),
        })
    );
}

#[test]
fn release_status_ignores_short_or_bogus_digests() {
    let sha = sha256_hex(b"x");
    let cases = [
        ("sha256:abc".to_string(), None),
        ("md5:deadbeef".to_string(), None),
        (format!("sha256:{}0", sha), None),
        (format!("sha256:{}", sha.to_uppercase()), Some(sha.clone())),
    ];
    for (digest, expected) in cases {
        let json = format!(
            r#"{{"tag_name":"v0.1.1","assets":[{{"name":"clip.exe","browser_download_url":"https://github.com/x/clip.exe","digest":"{digest}"}}]}}"#
        );
        let status = release_status(json.as_bytes(), (0, 1, 0), true);
        match expected {
            Some(hex) => assert_eq!(
                status.unwrap(),
                CheckStatus::Available(UpdateInfo {
                    version: "0.1.1".into(),
                    url: "https://github.com/x/clip.exe".into(),
                    size: 0,
                    checksum: Checksum::Inline(hex),
                }),
                "{digest}"
            ),
            None => assert!(status.unwrap_err().contains("no usable SHA-256"), "{digest}"),
        }
    }
}

#[test]
fn release_status_rejects_unreadable_releases() {
    for json in ["not json", "{}", r#"{"tag_name":"nightly"}"#] {
        let err = release_status(json.as_bytes(), (0, 1, 0), true).unwrap_err();
        assert!(err.contains("could not read"), "{json}: {err}");
    }
    // Newer, but nothing to install.
    let err = release_status(br#"{"tag_name":"v0.3.0"}"#, (0, 1, 0), true).unwrap_err();
    assert!(err.contains("no clip.exe asset"), "unexpected error: {err}");
}

#[test]
fn release_status_skips_older_drafts_and_prereleases() {
    let same =
        release_json("v0.1.0", "https://github.com/x/clip.exe", 12, Some(&sha256_hex(b"MZ x")));
    for json in [
        same.clone(),
        same.replace(r#""draft":false"#, r#""draft":true"#),
        same.replace(r#""prerelease":false"#, r#""prerelease":true"#),
    ] {
        assert_eq!(release_status_of(&json), CheckStatus::UpToDate, "{json}");
    }
}

// ---- swap / cleanup ----

#[test]
fn swap_exe_files_replaces_current_and_keeps_a_backup() {
    let dir = TempDir::new("swap");
    let current = dir.write("clip.exe", b"MZ old");
    let new = dir.write(NEW_EXE_NAME, b"MZ new");

    swap_exe_files(&current, &new).unwrap();

    assert_eq!(std::fs::read(&current).unwrap(), b"MZ new");
    assert_eq!(std::fs::read(dir.path(OLD_EXE_NAME)).unwrap(), b"MZ old");
    assert!(!new.exists());
}

#[test]
fn swap_exe_files_rolls_back_when_the_new_binary_is_gone() {
    let dir = TempDir::new("swap-rollback");
    let current = dir.write("clip.exe", b"MZ old");

    let err = swap_exe_files(&current, &dir.path(NEW_EXE_NAME)).unwrap_err();
    assert!(err.contains("missing"), "unexpected error: {err}");
    assert_eq!(std::fs::read(&current).unwrap(), b"MZ old");
}

#[test]
fn swap_exe_files_restores_clip_exe_when_the_final_rename_fails() {
    use windows::Win32::Foundation::{CloseHandle, GENERIC_READ};
    use windows::Win32::Storage::FileSystem::{
        CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_READ, OPEN_EXISTING,
    };

    let dir = TempDir::new("swap-rollback-rename");
    let current = dir.write("clip.exe", b"MZ old");
    let new = dir.write(NEW_EXE_NAME, b"MZ new");

    // An open handle without FILE_SHARE_DELETE makes the final rename fail, which is exactly
    // the moment the old binary has to be put back.
    let held = unsafe {
        CreateFileW(
            &HSTRING::from(new.as_os_str()),
            GENERIC_READ.0,
            FILE_SHARE_READ,
            None,
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL,
            None,
        )
    }
    .expect("clip.exe.new should open");

    let err = swap_exe_files(&current, &new).unwrap_err();
    unsafe {
        let _ = CloseHandle(held);
    }

    assert!(err.contains("previous version was restored"), "unexpected error: {err}");
    assert_eq!(std::fs::read(&current).unwrap(), b"MZ old");
    assert_eq!(std::fs::read(&new).unwrap(), b"MZ new");
}

#[test]
fn cleanup_old_exe_removes_leftovers() {
    let dir = TempDir::new("cleanup");
    let current = dir.write("clip.exe", b"MZ new");
    dir.write(OLD_EXE_NAME, b"MZ old");
    dir.write(NEW_EXE_NAME, b"MZ partial");

    cleanup_old_exe(&current);

    assert!(!dir.path(OLD_EXE_NAME).exists());
    assert!(!dir.path(NEW_EXE_NAME).exists());
    assert_eq!(std::fs::read(&current).unwrap(), b"MZ new");
    assert!(cleanup_backup_exe(&current), "an absent backup counts as removed");
}

// ---- end to end over a loopback server ----

#[test]
fn check_for_update_reports_a_newer_release_and_caches_the_etag() {
    let bytes = fake_exe("check");
    let sha = sha256_hex(&bytes);
    let json = release_json(
        "v0.1.1",
        "https://github.com/kai8484/clip/releases/download/v0.1.1/clip.exe",
        bytes.len() as u64,
        Some(&sha),
    );
    let server = MockServer::start(move |path, headers| match path {
        "/latest" if headers.to_ascii_lowercase().contains("if-none-match: \"etag-1\"") => {
            MockResponse::new(304, "").header("ETag", "\"etag-1\"")
        }
        "/latest" => MockResponse::json(200, &json).header("ETag", "\"etag-1\""),
        _ => MockResponse::new(404, ""),
    });

    let first = check_for_update(&server.url("/latest"), VERSION, None, true).unwrap();
    let info = match first.status {
        CheckStatus::Available(info) => info,
        other => panic!("expected an available update, got {other:?}"),
    };
    assert_eq!(info.version, "0.1.1");
    assert_eq!(info.checksum, Checksum::Inline(sha));
    assert_eq!(first.etag.as_deref(), Some("\"etag-1\""));

    // The cached ETag turns the next check into a cheap 304.
    let second =
        check_for_update(&server.url("/latest"), VERSION, first.etag.as_deref(), true).unwrap();
    assert_eq!(second.status, CheckStatus::NotModified);
    assert_eq!(second.etag.as_deref(), Some("\"etag-1\""));
}

#[test]
fn check_for_update_maps_missing_and_restricted_releases() {
    let missing = MockServer::start(|_, _| MockResponse::json(404, r#"{"message":"Not Found"}"#));
    let status = check_for_update(&missing.url("/latest"), VERSION, None, true).unwrap();
    assert_eq!(status.status, CheckStatus::NotPublished);

    let restricted =
        MockServer::start(|_, _| MockResponse::json(403, r#"{"message":"Forbidden"}"#));
    let status = check_for_update(&restricted.url("/latest"), VERSION, None, true).unwrap();
    assert_eq!(status.status, CheckStatus::Restricted);
}

#[test]
fn download_follows_redirects_and_verifies_the_binary() {
    let bytes = fake_exe("download");
    // A signed asset URL redirect routinely exceeds 512 characters.
    let target = format!("/bin?sig={}", "a".repeat(1_200));
    let served = (bytes.clone(), target.clone());
    let server = MockServer::start(move |path, _| match path {
        "/rel" => MockResponse::new(302, "").header("Location", &served.1),
        path if path == served.1 => MockResponse::new(200, served.0.clone()),
        _ => MockResponse::new(404, ""),
    });
    assert!(server.url(&target).len() > 1_200);

    let dir = TempDir::new("download");
    let current = dir.write("clip.exe", b"MZ old build");
    let info = update_info(&server.url("/rel"), &bytes);

    assert_eq!(download_and_apply_update(&current, &info, true).unwrap(), "0.1.1");
    assert_eq!(std::fs::read(&current).unwrap(), bytes);
    assert_eq!(std::fs::read(dir.path(OLD_EXE_NAME)).unwrap(), b"MZ old build");
    assert_eq!(server.paths(), vec!["/rel".to_string(), target]);
    assert!(!dir.path(NEW_EXE_NAME).exists());
}

#[test]
fn download_refuses_redirects_off_github() {
    let server = MockServer::start(|_, _| {
        MockResponse::new(302, "").header("Location", "http://example.com/clip.exe")
    });
    let dir = TempDir::new("evil-redirect");
    let current = dir.write("clip.exe", b"MZ old build");
    let info = update_info(&server.url("/rel"), &fake_exe("evil"));

    let err = download_and_apply_update(&current, &info, true).unwrap_err();
    assert!(err.contains("untrusted"), "unexpected error: {err}");
    assert_eq!(std::fs::read(&current).unwrap(), b"MZ old build");
    assert!(!dir.path(NEW_EXE_NAME).exists());
}

#[test]
fn download_rejects_a_bad_hash_without_touching_the_installed_binary() {
    let served = fake_exe("tampered");
    let server = MockServer::start(move |_, _| MockResponse::new(200, served.clone()));
    let dir = TempDir::new("bad-hash");
    let current = dir.write("clip.exe", b"MZ old build");

    // Same size and PE header as the served file, so the hash is the only failing check.
    let mut info = update_info(&server.url("/clip.exe"), &fake_exe("tampered"));
    info.checksum = Checksum::Inline(sha256_hex(b"something else entirely"));

    let err = download_and_apply_update(&current, &info, true).unwrap_err();
    assert!(err.contains("security check"), "unexpected error: {err}");
    assert_eq!(std::fs::read(&current).unwrap(), b"MZ old build");
    assert!(!dir.path(NEW_EXE_NAME).exists());
    assert!(!dir.path(OLD_EXE_NAME).exists());
}

#[test]
fn download_requires_a_pe_header_and_the_announced_size() {
    let server = MockServer::start(|path, _| match path {
        "/zip" => MockResponse::new(200, b"PK\x03\x04 not an executable".to_vec()),
        _ => MockResponse::new(200, b"MZ payload".to_vec()),
    });
    let dir = TempDir::new("guardrails");
    let current = dir.write("clip.exe", b"MZ old build");

    let mut wrong_size = update_info(&server.url("/clip.exe"), b"MZ payload");
    wrong_size.size = 999;
    let err = download_and_apply_update(&current, &wrong_size, true).unwrap_err();
    assert!(err.contains("incomplete"), "unexpected error: {err}");

    // A ZIP (or any non-PE) is rejected even when its hash matches the release metadata.
    let zip = update_info(&server.url("/zip"), b"PK\x03\x04 not an executable");
    let err = download_and_apply_update(&current, &zip, true).unwrap_err();
    assert!(err.contains("not a Windows executable"), "unexpected error: {err}");
    assert_eq!(std::fs::read(&current).unwrap(), b"MZ old build");
}

#[test]
fn check_and_download_resolve_a_sidecar_checksum() {
    let bytes = fake_exe("sidecar");
    let sidecar = format!("{}  clip.exe\n", sha256_hex(&bytes));
    let served = bytes.clone();
    let server = MockServer::start(move |path, headers| match path {
        "/latest" => {
            let base = host_base(headers);
            MockResponse::json(
                200,
                &format!(
                    r#"{{"tag_name":"v0.1.1","assets":[{{"name":"clip.exe","browser_download_url":"{base}/clip.exe","size":{}}},{{"name":"clip.exe.sha256","browser_download_url":"{base}/clip.exe.sha256"}}]}}"#,
                    served.len()
                ),
            )
        }
        "/clip.exe" => MockResponse::new(200, served.clone()),
        "/clip.exe.sha256" => MockResponse::new(200, sidecar.clone().into_bytes()),
        _ => MockResponse::new(404, ""),
    });

    let outcome = check_for_update(&server.url("/latest"), VERSION, None, true).unwrap();
    let info = match outcome.status {
        CheckStatus::Available(info) => info,
        other => panic!("expected an available update, got {other:?}"),
    };
    assert_eq!(info.checksum, Checksum::Sidecar(server.url("/clip.exe.sha256")));

    let dir = TempDir::new("sidecar");
    let current = dir.write("clip.exe", b"MZ old build");
    assert_eq!(download_and_apply_update(&current, &info, true).unwrap(), "0.1.1");
    assert_eq!(std::fs::read(&current).unwrap(), bytes);
}

// ---- status folding ----

#[test]
fn update_status_folds_check_outcomes() {
    let idle = UpdateStatus::default();
    let available =
        UpdateStatus { state: UpdateState::Available { version: "0.1.1".into() }, ..idle.clone() };
    let ok = |status| Ok(CheckOutcome { status, etag: None });
    let info = update_info("https://github.com/x/clip.exe", b"MZ x");

    // A 304 keeps offering the release already found, but only when there is one.
    let kept = available.after_check(&ok(CheckStatus::NotModified), false);
    assert_eq!(kept.state, available.state);
    assert_eq!(idle.after_check(&ok(CheckStatus::NotModified), true).state, UpdateState::UpToDate);
    // A manual and a background check both report a new release.
    for manual in [true, false] {
        let status = idle.after_check(&ok(CheckStatus::Available(info.clone())), manual);
        assert_eq!(status.state, UpdateState::Available { version: "0.1.1".into() });
    }
    // Background failures keep the last state; manual ones show the reason.
    let offline: Result<CheckOutcome, String> = Err("offline".into());
    assert_eq!(available.after_check(&offline, false).state, available.state);
    assert_eq!(
        idle.after_check(&offline, true).state,
        UpdateState::Failed { message: "offline".into() }
    );
    assert_eq!(
        idle.after_check(&ok(CheckStatus::Restricted), true).state,
        UpdateState::Failed {
            message: "GitHub did not allow the update check (the repository may be private)."
                .into()
        }
    );
}

#[test]
fn restart_waits_for_all_saves_trims_and_uploads() {
    let mut activity = UpdateActivity::default();
    let trim = activity.start_job().unwrap();
    let upload = activity.start_job().unwrap();
    activity.saves = 2;
    assert!(!activity.claim_restart());
    activity.saves -= 1;
    drop(trim);
    assert!(!activity.claim_restart());
    activity.saves -= 1;
    assert!(!activity.claim_restart());
    drop(upload);
    assert!(activity.claim_restart());
    assert!(!activity.can_save());
    assert!(activity.start_job().is_none());
    activity.cancel_restart();
    assert!(activity.can_save());
    assert!(activity.start_job().is_some());
}

#[test]
fn automatic_handoff_preserves_visibility_and_cleans_backup() {
    for hidden in [true, false] {
        let dir = TempDir::new("handoff");
        let exe = dir.write("clip.exe", b"MZ old");
        install_and_restart(&exe, b"MZ new", hidden, |cmd| {
            assert_eq!(cmd.get_program(), exe.as_os_str());
            let mut args = vec!["--updated"];
            if hidden {
                args.push("--background");
            }
            assert!(cmd.get_args().eq(args));
            assert_eq!(std::fs::read(&exe).unwrap(), b"MZ new");
            assert_eq!(std::fs::read(dir.path(OLD_EXE_NAME)).unwrap(), b"MZ old");
            Ok(())
        }).unwrap();
        assert!(cleanup_backup_exe(&exe));
        assert!(cleanup_backup_exe(&exe));
        assert!(!dir.path(OLD_EXE_NAME).exists());
        assert!(!dir.path(NEW_EXE_NAME).exists());
    }
}

#[test]
fn failed_launch_restores_installed_exe() {
    let dir = TempDir::new("launch-error");
    let exe = dir.write("clip.exe", b"MZ old");
    let result = install_and_restart(&exe, b"MZ new", false, |_| {
        Err(std::io::Error::other("launch failed"))
    });
    assert!(result.is_err());
    assert_eq!(std::fs::read(exe).unwrap(), b"MZ old");
}

#[test]
fn github_digest_does_not_bypass_sidecar_verification() {
    let server = MockServer::start(|_, _| MockResponse::new(200, sha256_hex(b"wrong")));
    let url = server.url("/clip.exe");
    let json = release_json("v0.2.0", &url, 3, Some(&sha256_hex(b"MZx")))
        .replace("]}", &format!(r#",{{"name":"clip.exe.sha256","browser_download_url":"{url}.sha256"}}]}}"#));
    let CheckStatus::Available(info) = release_status_of(&json) else { panic!() };
    assert!(download_verified(&info, true).unwrap_err().contains("disagree"));
    assert_eq!(server.paths(), ["/clip.exe.sha256"]);
}

#[test]
fn pending_save_alone_delays_restart() {
    let mut activity = UpdateActivity { saves: 1, ..Default::default() };
    assert!(!activity.claim_restart());
    activity.saves = 0;
    assert!(activity.claim_restart());
}
