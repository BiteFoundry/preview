//! Scoped `127.0.0.1` HTTP server that delivers one file-backed HTML document and its
//! same-folder web assets, so the browser never reads `file://` URLs.

use anyhow::{Context as _, Result, bail};
use bitefoundry_runtime::path_scope::{PathScope, check_unlinked};
use bitefoundry_runtime::safe_text::is_windows_reserved_name;
use bitefoundry_runtime::util::{constant_time_eq, hex_encode};
use preview_core::io::{
    is_unc_path, open_regular_file, read_bounded, read_regular_bounded, reject_unsafe_windows_path,
};
use rand::RngCore as _;
use std::io::{self, Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread::JoinHandle;

/// Largest single non-entry asset (32 MiB).
pub(crate) const MAX_SUBRESOURCE_BYTES: u64 = 32 * 1024 * 1024;
/// Largest total of non-entry assets served in one session (128 MiB).
pub(crate) const MAX_TOTAL_SUBRESOURCE_BYTES: u64 = 128 * 1024 * 1024;
const OFFLINE_CSP: &str = "default-src 'self' 'unsafe-inline' 'unsafe-eval' data: blob:; \
connect-src 'self' data: blob:;";
const MAX_HEAD_BYTES: usize = 16 * 1024;

/// Web-asset extensions served besides the entry document, with their MIME types.
const ASSET_TYPES: [(&str, &str); 22] = [
    ("html", "text/html"),
    ("htm", "text/html"),
    ("css", "text/css"),
    ("js", "text/javascript"),
    ("mjs", "text/javascript"),
    ("json", "application/json"),
    ("svg", "image/svg+xml"),
    ("png", "image/png"),
    ("jpg", "image/jpeg"),
    ("jpeg", "image/jpeg"),
    ("gif", "image/gif"),
    ("webp", "image/webp"),
    ("ico", "image/x-icon"),
    ("woff", "font/woff"),
    ("woff2", "font/woff2"),
    ("ttf", "font/ttf"),
    ("otf", "font/otf"),
    ("wasm", "application/wasm"),
    ("csv", "text/csv"),
    ("map", "application/json"),
    ("mp4", "video/mp4"),
    ("webm", "video/webm"),
];

/// A loopback listener whose accept loop stops when dropped.
pub(crate) struct Listener {
    port: u16,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Listener {
    /// Binds `127.0.0.1:0` and hands every accepted connection to `on_connect`.
    pub(crate) fn start(
        make: impl FnOnce(u16) -> Box<dyn Fn(TcpStream) + Send>,
    ) -> io::Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let port = listener.local_addr()?.port();
        let on_connect = make(port);
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        let thread = std::thread::Builder::new()
            .name("preview-cdp-listener".into())
            .spawn(move || {
                for stream in listener.incoming() {
                    if stopped.load(Ordering::SeqCst) {
                        break;
                    }
                    if let Ok(stream) = stream {
                        on_connect(stream);
                    }
                }
            })?;
        Ok(Self {
            port,
            stop,
            thread: Some(thread),
        })
    }

    pub(crate) fn port(&self) -> u16 {
        self.port
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        // Wake the blocking accept so the loop sees the flag.
        let _ = TcpStream::connect(("127.0.0.1", self.port));
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Byte caps for non-entry assets.
#[derive(Clone, Copy)]
pub(crate) struct Budget {
    pub(crate) asset: u64,
    pub(crate) total: u64,
}

const DEFAULT_BUDGET: Budget = Budget {
    asset: MAX_SUBRESOURCE_BYTES,
    total: MAX_TOTAL_SUBRESOURCE_BYTES,
};

struct Site {
    raw_root: PathBuf,
    scope: PathScope,
    entry: PathBuf,
    entry_max_bytes: u64,
    offline: bool,
    budget: Budget,
    used: AtomicU64,
    host: String,
    origin: String,
    token: String,
}

struct Response {
    status: u16,
    content_type: &'static str,
    body: Vec<u8>,
}

impl Response {
    fn error(status: u16) -> Self {
        Self {
            status,
            content_type: "text/plain; charset=utf-8",
            body: reason(status).as_bytes().to_vec(),
        }
    }
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        413 => "Content Too Large",
        _ => "Bad Request",
    }
}

/// The running document server: `http://127.0.0.1:<port>/<token>/…`.
pub(crate) struct LocalServer {
    listener: Listener,
    token: String,
    entry_path: String,
}

impl LocalServer {
    pub(crate) fn start(
        entry: &Path,
        base_dir: &Path,
        entry_max_bytes: u64,
        offline: bool,
    ) -> Result<Self> {
        Self::start_with(entry, base_dir, entry_max_bytes, offline, DEFAULT_BUDGET)
    }

    fn start_with(
        entry: &Path,
        base_dir: &Path,
        entry_max_bytes: u64,
        offline: bool,
        budget: Budget,
    ) -> Result<Self> {
        let raw_root = std::path::absolute(base_dir)?;
        // Refused before `canonicalize` so a share or device is never touched.
        for path in [entry, base_dir, raw_root.as_path()] {
            if is_unc_path(path) {
                bail!("network path not allowed: {}", path.display());
            }
            reject_unsafe_windows_path(path)?;
        }
        let scope = PathScope::new(&raw_root, true)?;
        let entry = std::fs::canonicalize(entry)
            .with_context(|| format!("cannot open {}", entry.display()))?;
        let Some(rel) = scope.root().and_then(|root| entry.strip_prefix(root).ok()) else {
            bail!("{} is not inside {}", entry.display(), base_dir.display());
        };
        let mut entry_path = String::new();
        for part in rel.components() {
            let Some(name) = part.as_os_str().to_str() else {
                bail!("file name is not valid UTF-8: {}", rel.display());
            };
            entry_path.push('/');
            entry_path.push_str(&percent_encode(name));
        }
        let mut secret = [0u8; 16];
        rand::rngs::OsRng.fill_bytes(&mut secret);
        let token = hex_encode(secret);
        let site_token = token.clone();
        let listener = Listener::start(move |port| {
            let site = Arc::new(Site {
                raw_root,
                scope,
                entry,
                entry_max_bytes,
                offline,
                budget,
                used: AtomicU64::new(0),
                host: format!("127.0.0.1:{port}"),
                origin: format!("http://127.0.0.1:{port}"),
                token: site_token,
            });
            Box::new(move |stream| {
                let site = site.clone();
                let _ = std::thread::Builder::new()
                    .name("preview-cdp-http".into())
                    .spawn(move || site.serve(stream));
            })
        })?;
        Ok(Self {
            listener,
            token,
            entry_path,
        })
    }

    pub(crate) fn port(&self) -> u16 {
        self.listener.port()
    }

    pub(crate) fn token(&self) -> &str {
        &self.token
    }

    /// `http://127.0.0.1:<port>/<token>/`, the only URL prefix this server answers.
    pub(crate) fn prefix(&self) -> String {
        format!("http://127.0.0.1:{}/{}/", self.port(), self.token)
    }

    pub(crate) fn entry_url(&self) -> String {
        format!(
            "http://127.0.0.1:{}/{}{}",
            self.port(),
            self.token,
            self.entry_path
        )
    }
}

impl Site {
    fn serve(&self, mut stream: TcpStream) {
        let mut head = Vec::new();
        let mut chunk = [0u8; 2048];
        while !head.windows(4).any(|w| w == b"\r\n\r\n") {
            match stream.read(&mut chunk) {
                Ok(0) | Err(_) => return,
                Ok(n) => head.extend_from_slice(&chunk[..n]),
            }
            if head.len() > MAX_HEAD_BYTES {
                return;
            }
        }
        let head = String::from_utf8_lossy(&head);
        let is_head = head.starts_with("HEAD ");
        let response = self.respond(&head);
        let mut out = format!(
            "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\n\
             X-Content-Type-Options: nosniff\r\nReferrer-Policy: no-referrer\r\n\
             Connection: close\r\n",
            response.status,
            reason(response.status),
            response.content_type,
            response.body.len()
        )
        .into_bytes();
        if self.offline {
            out.extend_from_slice(format!("Content-Security-Policy: {OFFLINE_CSP}\r\n").as_bytes());
        }
        out.extend_from_slice(b"\r\n");
        if !is_head {
            out.extend_from_slice(&response.body);
        }
        let _ = stream.write_all(&out);
    }

    fn respond(&self, head: &str) -> Response {
        let mut lines = head.split("\r\n");
        let mut request = lines.next().unwrap_or_default().split(' ');
        let (method, target) = (
            request.next().unwrap_or_default(),
            request.next().unwrap_or_default(),
        );
        let (mut host_ok, mut origin_ok) = (None, true);
        for (name, value) in lines.filter_map(|line| line.split_once(':')) {
            let value = value.trim();
            if name.eq_ignore_ascii_case("host") {
                host_ok = Some(host_ok.unwrap_or(true) && value == self.host);
            } else if name.eq_ignore_ascii_case("origin") {
                origin_ok &= value == self.origin;
            }
        }
        if host_ok != Some(true) {
            return Response::error(403);
        }
        if method != "GET" && method != "HEAD" {
            return Response::error(405);
        }
        if !origin_ok {
            return Response::error(403);
        }
        let path = target.split('?').next().unwrap_or_default();
        let Some((token, rest)) = path.strip_prefix('/').and_then(|p| p.split_once('/')) else {
            return Response::error(403);
        };
        if !constant_time_eq(token.as_bytes(), self.token.as_bytes()) {
            return Response::error(403);
        }
        let Some(rel) = decode_segments(rest) else {
            return Response::error(403);
        };
        let joined = self.raw_root.join(rel);
        // Lexical containment first: nothing outside the root is ever inspected on disk.
        if !joined.starts_with(&self.raw_root) {
            return Response::error(403);
        }
        if check_unlinked(&joined, Some(&self.raw_root)).is_err() {
            return Response::error(403);
        }
        let Ok(resolved) = self.scope.resolve(&joined, true) else {
            return Response::error(403);
        };
        if resolved == self.entry {
            return match read_regular_bounded(&resolved, self.entry_max_bytes, true) {
                Ok(body) => ok("text/html", body),
                Err(e) if e.kind() == io::ErrorKind::InvalidInput => Response::error(413),
                Err(_) => Response::error(404),
            };
        }
        // The canonical (long) name decides, so 8.3 aliases and trailing dots cannot slip by.
        let Some(content_type) = asset_type(&resolved) else {
            return Response::error(403);
        };
        let file = match open_regular_file(&resolved, true) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Response::error(404),
            Err(_) => return Response::error(403),
        };
        let Ok(body) = read_bounded(file, self.budget.asset) else {
            return Response::error(413);
        };
        let len = body.len() as u64;
        if self
            .used
            .fetch_add(len, Ordering::SeqCst)
            .saturating_add(len)
            > self.budget.total
        {
            return Response::error(413);
        }
        ok(content_type, body)
    }
}

fn ok(content_type: &'static str, body: Vec<u8>) -> Response {
    Response {
        status: 200,
        content_type,
        body,
    }
}

fn asset_type(path: &Path) -> Option<&'static str> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    ASSET_TYPES
        .iter()
        .find(|(known, _)| *known == ext)
        .map(|(_, mime)| *mime)
}

/// Decodes the `/`-separated request path after the token into a relative path of plain file
/// names, or `None` for empty, dot, separator, control, drive or reserved-device segments.
fn decode_segments(raw: &str) -> Option<PathBuf> {
    let mut rel = PathBuf::new();
    for part in raw.split('/') {
        let seg = percent_decode(part)?;
        let bad_char = seg
            .chars()
            .any(|c| matches!(c, '/' | '\\' | ':') || c.is_control());
        let stem = seg.split('.').next().unwrap_or_default();
        if seg.is_empty() || seg == "." || seg == ".." || bad_char || is_windows_reserved_name(stem)
        {
            return None;
        }
        let mut parts = Path::new(&seg).components();
        if !matches!(
            (parts.next(), parts.next()),
            (Some(Component::Normal(_)), None)
        ) {
            return None;
        }
        rel.push(seg);
    }
    Some(rel)
}

fn percent_decode(raw: &str) -> Option<String> {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = std::str::from_utf8(bytes.get(i + 1..i + 3)?).ok()?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn percent_encode(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for &b in name.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};

    pub(crate) struct TempDir(pub(crate) PathBuf);

    impl TempDir {
        pub(crate) fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "preview-cdp-{tag}-{}-{:x}",
                std::process::id(),
                rand::random::<u64>()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    struct Fixture {
        _tmp: TempDir,
        site: Site,
    }

    fn fixture(entry_name: &str, offline: bool, budget: Budget) -> Fixture {
        let tmp = TempDir::new("server");
        let root = tmp.0.join("doc");
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::write(tmp.0.join("outside.css"), "body{}").unwrap();
        std::fs::write(root.join(entry_name), "<p>entry</p>").unwrap();
        for (name, body) in [
            ("style.css", "body{color:red}"),
            ("app.js", "1"),
            ("pic.png", "png"),
            ("secret.txt", "s"),
            ("secret.env", "s"),
            ("report.pdf", "s"),
            ("LICENSE", "s"),
            ("big.js", "0123456789"),
            ("sub/deep.css", "a{}"),
        ] {
            std::fs::write(root.join(name), body).unwrap();
        }
        let raw_root = std::path::absolute(&root).unwrap();
        let site = Site {
            scope: PathScope::new(&raw_root, true).unwrap(),
            entry: std::fs::canonicalize(root.join(entry_name)).unwrap(),
            raw_root,
            entry_max_bytes: 1024,
            offline,
            budget,
            used: AtomicU64::new(0),
            host: "127.0.0.1:4000".into(),
            origin: "http://127.0.0.1:4000".into(),
            token: "0123456789abcdef0123456789abcdef".into(),
        };
        Fixture { _tmp: tmp, site }
    }

    fn get(site: &Site, path: &str) -> u16 {
        let head = format!(
            "GET /{}/{path} HTTP/1.1\r\nHost: 127.0.0.1:4000\r\n\r\n",
            site.token
        );
        site.respond(&head).status
    }

    #[test]
    fn segments_must_be_single_normal_components() {
        assert_eq!(decode_segments("a.css"), Some(PathBuf::from("a.css")));
        assert_eq!(
            decode_segments("sub/b%20c.css"),
            Some(Path::new("sub").join("b c.css"))
        );
        for bad in [
            "",
            "a//b.css",
            "a/",
            ".",
            "..",
            "./a.css",
            "../a.css",
            "%2e%2e/a.css",
            "%2E%2E",
            "a%2fb.css",
            "a%5cb.css",
            "a\\b.css",
            "C:",
            "C:a.css",
            "%00.css",
            "a%0a.css",
            "CON",
            "con.css",
            "nul.txt",
            "COM1.js",
            "%zz",
            "%e0%80",
        ] {
            assert_eq!(decode_segments(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn allowlist_and_entry() {
        let f = fixture("index.txt", false, DEFAULT_BUDGET);
        for path in [
            "index.txt",
            "style.css",
            "app.js",
            "pic.png",
            "sub/deep.css",
            "STYLE.CSS",
        ] {
            let expect = if path == "STYLE.CSS" && !cfg!(windows) {
                404
            } else {
                200
            };
            assert_eq!(get(&f.site, path), expect, "{path}");
        }
        for path in [
            "secret.txt",
            "secret.env",
            "report.pdf",
            "LICENSE",
            "missing.env",
        ] {
            assert_eq!(get(&f.site, path), 403, "{path}");
        }
        assert_eq!(get(&f.site, "missing.css"), 404);
        for path in [
            "../outside.css",
            "%2e%2e/outside.css",
            "sub/../style.css",
            "",
            "sub/",
        ] {
            assert_eq!(get(&f.site, path), 403, "{path}");
        }
    }

    #[test]
    fn host_origin_token_and_method() {
        let f = fixture("index.html", false, DEFAULT_BUDGET);
        let t = f.site.token.clone();
        let send = |head: String| f.site.respond(&head).status;
        assert_eq!(
            send(format!(
                "GET /{t}/style.css?v=1 HTTP/1.1\r\nHost: 127.0.0.1:4000\r\n\r\n"
            )),
            200
        );
        assert_eq!(
            send(format!(
                "GET /{t}/style.css HTTP/1.1\r\nHost: localhost:4000\r\n\r\n"
            )),
            403
        );
        assert_eq!(send(format!("GET /{t}/style.css HTTP/1.1\r\n\r\n")), 403);
        assert_eq!(
            send(format!(
                "GET /{t}/style.css HTTP/1.1\r\nHost: 127.0.0.1:4000\r\nHost: evil\r\n\r\n"
            )),
            403
        );
        assert_eq!(
            send(format!(
                "POST /{t}/style.css HTTP/1.1\r\nHost: 127.0.0.1:4000\r\n\r\n"
            )),
            405
        );
        assert_eq!(
            send(format!(
                "GET /{t}/app.js HTTP/1.1\r\nHost: 127.0.0.1:4000\r\nOrigin: http://127.0.0.1:4000\r\n\r\n"
            )),
            200
        );
        for origin in ["null", "http://evil.test", "http://127.0.0.1:4001"] {
            let head = format!(
                "GET /{t}/app.js HTTP/1.1\r\nHost: 127.0.0.1:4000\r\nOrigin: {origin}\r\n\r\n"
            );
            assert_eq!(send(head), 403, "{origin}");
        }
        let wrong = "0123456789abcdef0123456789abcdee";
        assert_eq!(
            send(format!(
                "GET /{wrong}/style.css HTTP/1.1\r\nHost: 127.0.0.1:4000\r\n\r\n"
            )),
            403
        );
        assert_eq!(
            send("GET /style.css HTTP/1.1\r\nHost: 127.0.0.1:4000\r\n\r\n".into()),
            403
        );
    }

    #[test]
    fn asset_and_session_budgets() {
        let f = fixture(
            "index.html",
            false,
            Budget {
                asset: 8,
                total: 12,
            },
        );
        assert_eq!(get(&f.site, "big.js"), 413);
        assert_eq!(get(&f.site, "index.html"), 200, "entry has its own cap");
        assert_eq!(get(&f.site, "style.css"), 413, "15 bytes > asset cap");
        assert_eq!(get(&f.site, "sub/deep.css"), 200);
        assert_eq!(get(&f.site, "pic.png"), 200);
        assert_eq!(get(&f.site, "app.js"), 200);
        assert_eq!(get(&f.site, "sub/deep.css"), 200, "3 + 3 + 1 + 3 = 10");
        assert_eq!(get(&f.site, "pic.png"), 413, "13 > 12");
        let entry = f.site.raw_root.join("index.html");
        std::fs::write(&entry, vec![b'x'; 2048]).unwrap();
        assert_eq!(get(&f.site, "index.html"), 413);
    }

    #[test]
    fn linked_directory_inside_root_is_refused() {
        let f = fixture("index.html", false, DEFAULT_BUDGET);
        let outside = f.site.raw_root.parent().unwrap().to_path_buf();
        let link = f.site.raw_root.join("link");
        #[cfg(unix)]
        let made = std::os::unix::fs::symlink(&outside, &link).is_ok();
        #[cfg(windows)]
        let made = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&link)
            .arg(&outside)
            .output()
            .is_ok_and(|o| o.status.success());
        assert!(made, "could not create a link for the test");
        assert_eq!(get(&f.site, "link/outside.css"), 403);
    }

    #[test]
    fn unc_and_device_paths_are_refused_before_any_filesystem_call() {
        let tmp = TempDir::new("unc");
        let cases = [
            (r"\\127.0.0.1\c$\foo.html", tmp.0.clone(), "network path"),
            ("foo.html", PathBuf::from(r"\\127.0.0.1\c$"), "network path"),
            ("NUL", tmp.0.clone(), "reserved device name"),
        ];
        for (entry, base_dir, why) in cases {
            let err = LocalServer::start(Path::new(entry), &base_dir, 1024, false)
                .err()
                .unwrap_or_else(|| panic!("{entry} was served"));
            if cfg!(windows) {
                assert!(err.to_string().contains(why), "{entry}: {err:#}");
            }
        }
    }

    #[test]
    fn served_over_tcp_with_security_headers() {
        let tmp = TempDir::new("tcp");
        std::fs::write(tmp.0.join("index.html"), "<p>hi</p>").unwrap();
        std::fs::write(tmp.0.join("a.css"), "p{}").unwrap();
        for offline in [false, true] {
            let server =
                LocalServer::start(&tmp.0.join("index.html"), &tmp.0, 1024, offline).unwrap();
            assert_eq!(server.token().len(), 32);
            assert_eq!(server.entry_url(), format!("{}index.html", server.prefix()));
            let fetch = |method: &str, path: &str| {
                let mut s = TcpStream::connect(("127.0.0.1", server.port())).unwrap();
                let host = format!("127.0.0.1:{}", server.port());
                write!(
                    s,
                    "{method} /{}/{path} HTTP/1.1\r\nHost: {host}\r\n\r\n",
                    server.token()
                )
                .unwrap();
                let mut text = String::new();
                s.read_to_string(&mut text).unwrap();
                text
            };
            let page = fetch("GET", "index.html");
            assert!(page.starts_with("HTTP/1.1 200 OK\r\n"), "{page}");
            assert!(page.contains("\r\nContent-Type: text/html\r\n"));
            assert!(page.contains("\r\nX-Content-Type-Options: nosniff\r\n"));
            assert!(page.contains("\r\nReferrer-Policy: no-referrer\r\n"));
            assert!(
                !page
                    .to_ascii_lowercase()
                    .contains("access-control-allow-origin")
            );
            assert_eq!(
                page.contains("Content-Security-Policy: default-src 'self'"),
                offline
            );
            assert!(page.ends_with("<p>hi</p>"));
            let head = fetch("HEAD", "a.css");
            assert!(
                head.contains("\r\nContent-Type: text/css\r\nContent-Length: 3\r\n"),
                "{head}"
            );
            assert!(head.ends_with("\r\n\r\n"));
            let denied = fetch("GET", "missing.txt");
            assert!(denied.starts_with("HTTP/1.1 403 Forbidden\r\n"));
            assert!(denied.contains("\r\nReferrer-Policy: no-referrer\r\n"));
            let port = server.port();
            drop(server);
            assert!(
                TcpStream::connect(("127.0.0.1", port)).is_err(),
                "listener closed on drop"
            );
        }
    }
}
