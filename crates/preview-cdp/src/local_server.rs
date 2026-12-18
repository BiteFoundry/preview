//! Scoped `127.0.0.1` HTTP server that delivers one file-backed HTML document and its
//! same-folder web assets, so the browser never reads `file://` URLs.

use anyhow::{Context as _, Result, bail};
use bitefoundry_runtime::path_scope::{PathScope, check_unlinked};
use bitefoundry_runtime::safe_text::is_windows_reserved_name;
use bitefoundry_runtime::util::{constant_time_eq, hex_encode};
use preview_core::io::{is_unc_path, open_regular_file, reject_unsafe_windows_path};
use rand::RngCore as _;
use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak, mpsc};
use std::thread::{self, JoinHandle, ThreadId};
use std::time::{Duration, Instant};

const MAX_WORKERS: usize = 16;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);

/// Largest single non-entry asset (32 MiB).
pub(crate) const MAX_SUBRESOURCE_BYTES: u64 = 32 * 1024 * 1024;
/// Largest total of non-entry assets sent per document load (128 MiB).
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
    stop: mpsc::Sender<Option<ThreadId>>,
    thread: Option<JoinHandle<()>>,
}

impl Listener {
    pub(crate) fn blackhole() -> io::Result<Self> {
        Self::start(TcpListener::bind("127.0.0.1:0")?, None)
    }

    fn start(listener: TcpListener, site: Option<Arc<Site>>) -> io::Result<Self> {
        let port = listener.local_addr()?.port();
        let (stop, events) = mpsc::channel();
        let done = stop.clone();
        let thread = thread::Builder::new()
            .name("preview-cdp-listener".into())
            .spawn(move || {
                let mut workers = HashMap::<ThreadId, (Weak<TcpStream>, JoinHandle<()>)>::new();
                loop {
                    // At capacity leave connections queued in the OS until a worker exits.
                    let event = if workers.len() == MAX_WORKERS {
                        events.recv().ok()
                    } else {
                        events.try_recv().ok()
                    };
                    match event {
                        Some(None) => break,
                        Some(Some(id)) => {
                            if let Some((_, worker)) = workers.remove(&id) {
                                let _ = worker.join();
                            }
                            continue;
                        }
                        None => {}
                    }
                    let Ok((stream, _)) = listener.accept() else {
                        continue;
                    };
                    let deadline = Instant::now() + REQUEST_TIMEOUT;
                    let Some(site) = site.clone() else { continue };
                    let epoch = site.epoch();
                    let stream = Arc::new(stream);
                    let socket = Arc::downgrade(&stream);
                    let done = done.clone();
                    if let Ok(worker) = thread::Builder::new()
                        .name("preview-cdp-http".into())
                        .spawn(move || {
                            let _ = site.serve(&stream, deadline, epoch);
                            let _ = done.send(Some(thread::current().id()));
                        })
                    {
                        workers.insert(worker.thread().id(), (socket, worker));
                    }
                }
                drop(listener);
                for (socket, worker) in workers.values() {
                    if let Some(socket) = socket.upgrade() {
                        let _ = socket.shutdown(Shutdown::Both);
                        worker.thread().unpark();
                    }
                }
                for (_, worker) in workers.into_values() {
                    let _ = worker.join();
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
        // Wake either a slot wait or a blocking accept.
        let _ = self.stop.send(None);
        // When the slot wake wins, Windows can otherwise retry the closed port for seconds.
        let addr = ([127, 0, 0, 1], self.port).into();
        let _ = TcpStream::connect_timeout(&addr, crate::session::CLOSE_GRACE);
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
    used: Mutex<Arc<AtomicU64>>,
    host: String,
    origin: String,
    token: String,
}

struct Response {
    status: u16,
    content_type: &'static str,
    body: Box<dyn Read>,
    len: u64,
    charge: Option<Arc<AtomicU64>>,
}

impl Response {
    fn error(status: u16) -> Self {
        Self {
            status,
            content_type: "text/plain; charset=utf-8",
            body: Box::new(reason(status).as_bytes()),
            len: reason(status).len() as u64,
            charge: None,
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
    site: Arc<Site>,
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
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let port = listener.local_addr()?.port();
        let site = Arc::new(Site {
            raw_root,
            scope,
            entry,
            entry_max_bytes,
            offline,
            budget,
            used: Mutex::default(),
            host: format!("127.0.0.1:{port}"),
            origin: format!("http://127.0.0.1:{port}"),
            token,
        });
        Ok(Self {
            listener: Listener::start(listener, Some(site.clone()))?,
            site,
            entry_path,
        })
    }

    pub(crate) fn port(&self) -> u16 {
        self.listener.port()
    }

    pub(crate) fn token(&self) -> &str {
        &self.site.token
    }

    pub(crate) fn begin_load(&self) {
        *self.site.used.lock().unwrap_or_else(|e| e.into_inner()) = Arc::default();
    }

    /// `http://127.0.0.1:<port>/<token>/`, the only URL prefix this server answers.
    pub(crate) fn prefix(&self) -> String {
        format!("http://127.0.0.1:{}/{}/", self.port(), self.token())
    }

    pub(crate) fn entry_url(&self) -> String {
        format!(
            "http://127.0.0.1:{}/{}{}",
            self.port(),
            self.token(),
            self.entry_path
        )
    }
}

// Windows shutdown need not interrupt an already-blocked recv. Keep both socket
// operations nonblocking and park only when the peer isn't ready.
fn transfer(deadline: Instant, mut op: impl FnMut() -> io::Result<usize>) -> io::Result<usize> {
    while let Some(left) = deadline.checked_duration_since(Instant::now()) {
        match op() {
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                thread::park_timeout(left.min(Duration::from_millis(2)));
            }
            result => return result,
        }
    }
    Err(io::ErrorKind::TimedOut.into())
}

struct TimedWriter<'a> {
    stream: &'a TcpStream,
    deadline: Instant,
    sent: u64,
}

impl Write for TimedWriter<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let n = transfer(self.deadline, || self.stream.write(bytes))?;
        self.sent += n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.stream.flush()
    }
}

impl Site {
    // A request keeps its load's counter even if the next load starts during a write.
    fn epoch(&self) -> Arc<AtomicU64> {
        self.used.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn serve(
        &self,
        mut stream: &TcpStream,
        deadline: Instant,
        epoch: Arc<AtomicU64>,
    ) -> io::Result<()> {
        stream.set_nonblocking(true)?;
        let mut head = Vec::new();
        let mut chunk = [0u8; 2048];
        while !head.windows(4).any(|w| w == b"\r\n\r\n") {
            let n = transfer(deadline, || stream.read(&mut chunk))?;
            if n == 0 || head.len() + n > MAX_HEAD_BYTES {
                return Ok(());
            }
            head.extend_from_slice(&chunk[..n]);
        }
        let head = String::from_utf8_lossy(&head);
        let is_head = head.starts_with("HEAD ");
        let response = self.respond(&head, epoch);
        let mut out = format!(
            "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\n\
             X-Content-Type-Options: nosniff\r\nReferrer-Policy: no-referrer\r\n\
             Cache-Control: no-store\r\nConnection: close\r\n",
            response.status,
            reason(response.status),
            response.content_type,
            response.len
        )
        .into_bytes();
        if self.offline {
            out.extend_from_slice(format!("Content-Security-Policy: {OFFLINE_CSP}\r\n").as_bytes());
        }
        out.extend_from_slice(b"\r\n");
        response.send(
            TimedWriter {
                stream,
                deadline,
                sent: 0,
            },
            &out,
            is_head,
        )
    }

    fn respond(&self, head: &str, epoch: Arc<AtomicU64>) -> Response {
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
        // The canonical (long) name decides, so 8.3 aliases and trailing dots cannot slip by.
        let entry = resolved == self.entry;
        let (content_type, cap) = if entry {
            ("text/html", self.entry_max_bytes)
        } else if let Some(mime) = asset_type(&resolved) {
            (mime, self.budget.asset)
        } else {
            return Response::error(403);
        };
        let file = match open_regular_file(&resolved, true) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Response::error(404),
            Err(_) => return Response::error(403),
        };
        let Ok(meta) = file.metadata() else {
            return Response::error(404);
        };
        let len = meta.len();
        if len > cap {
            return Response::error(413);
        }
        let charge = (!entry && method == "GET").then_some(epoch);
        if let Some(used) = &charge {
            let mut current = used.load(Ordering::Relaxed);
            loop {
                if len > self.budget.total - current {
                    return Response::error(413);
                }
                match used.compare_exchange(
                    current,
                    current + len,
                    Ordering::Relaxed,
                    Ordering::Relaxed,
                ) {
                    Ok(_) => break,
                    Err(actual) => current = actual,
                }
            }
        }
        Response {
            status: 200,
            content_type,
            body: Box::new(file),
            len,
            charge,
        }
    }
}

impl Response {
    fn send(self, mut writer: TimedWriter<'_>, header: &[u8], head: bool) -> io::Result<()> {
        let result = writer.write_all(header).and_then(|()| {
            if !head {
                io::copy(&mut self.body.take(self.len), &mut writer)?;
            }
            Ok(())
        });
        if let Some(used) = self.charge {
            // Count successful socket writes, including partial chunks, even on error.
            let sent = writer.sent.saturating_sub(header.len() as u64);
            used.fetch_sub(self.len - sent, Ordering::Relaxed);
        }
        result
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
            used: Mutex::default(),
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
        site.respond(&head, site.epoch()).status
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
        let send = |head: String| f.site.respond(&head, f.site.epoch()).status;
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
    fn asset_and_load_budgets() {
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
        assert_eq!(
            get(&f.site, "app.js"),
            200,
            "a denied reservation costs nothing"
        );
        assert_eq!(get(&f.site, "app.js"), 200);
        let entry = f.site.raw_root.join("index.html");
        std::fs::write(&entry, vec![b'x'; 2048]).unwrap();
        assert_eq!(get(&f.site, "index.html"), 413);
    }

    #[test]
    fn concurrent_reservations_and_late_short_body_refund() {
        let f = fixture("index.html", false, DEFAULT_BUDGET);
        let site = &f.site;
        let server = LocalServer::start_with(
            &site.entry,
            &site.raw_root,
            1024,
            false,
            Budget {
                asset: 10,
                total: 10,
            },
        )
        .unwrap();
        let site = &server.site;
        let request = |method: &str, file: &str| {
            let head = format!(
                "{method} /{}/{file} HTTP/1.1\r\nHost: {}\r\n\r\n",
                site.token, site.host
            );
            site.respond(&head, site.epoch())
        };
        let old = site.epoch();
        let response = request("GET", "big.js");
        assert_eq!(old.load(Ordering::Relaxed), 10);
        assert_eq!(request("HEAD", "big.js").len, 10);
        assert_eq!(request("HEAD", "index.html").len, 12);
        assert_eq!(request("HEAD", "style.css").status, 413);
        assert_eq!(request("HEAD", "secret.txt").status, 403);
        server.begin_load();
        let accepted = thread::scope(|scope| {
            let handles: Vec<_> = (0..16)
                .map(|_| scope.spawn(|| request("GET", "pic.png").status))
                .collect();
            handles
                .into_iter()
                .map(|h| h.join().unwrap())
                .filter(|&s| s == 200)
                .count()
        });
        assert_eq!(accepted, 3);
        std::fs::write(site.raw_root.join("big.js"), "abc").unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (socket, _) = listener.accept().unwrap();
        let writer = |deadline| TimedWriter {
            stream: &socket,
            deadline,
            sent: 0,
        };
        response
            .send(writer(Instant::now() + REQUEST_TIMEOUT), b"header", false)
            .unwrap();
        let mut data = [0; 9];
        client.read_exact(&mut data).unwrap();
        assert_eq!(&data, b"headerabc");
        assert_eq!(old.load(Ordering::Relaxed), 3);
        assert_eq!(site.epoch().load(Ordering::Relaxed), 9);
        let error = request("GET", "app.js")
            .send(writer(Instant::now()), b"header", false)
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert_eq!(site.epoch().load(Ordering::Relaxed), 9);
    }

    #[test]
    fn stalled_body_refunds_only_unsent_bytes() {
        let f = fixture("index.html", false, DEFAULT_BUDGET);
        std::fs::File::create(f.site.raw_root.join("big.js"))
            .unwrap()
            .set_len(MAX_SUBRESOURCE_BYTES)
            .unwrap();
        let epoch = f.site.epoch();
        let head = format!(
            "GET /{}/big.js HTTP/1.1\r\nHost: {}\r\n\r\n",
            f.site.token, f.site.host
        );
        let response = f.site.respond(&head, epoch.clone());
        assert_eq!(epoch.load(Ordering::Relaxed), MAX_SUBRESOURCE_BYTES);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (socket, _) = listener.accept().unwrap();
        socket.set_nonblocking(true).unwrap();
        let deadline = Instant::now() + Duration::from_millis(200);
        let writer = TimedWriter {
            stream: &socket,
            deadline,
            sent: 0,
        };
        let error = response.send(writer, b"header", false).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        drop(socket);
        let sent = io::copy(&mut client, &mut io::sink()).unwrap() - 6;
        assert!((1..MAX_SUBRESOURCE_BYTES).contains(&sent));
        assert_eq!(epoch.load(Ordering::Relaxed), sent);
    }

    #[test]
    fn parallel_assets_and_full_size_entry() {
        let f = fixture("index.html", false, DEFAULT_BUDGET);
        let len = 128 << 20;
        std::fs::File::create(&f.site.entry)
            .unwrap()
            .set_len(len)
            .unwrap();
        let server = LocalServer::start(&f.site.entry, &f.site.raw_root, len, false).unwrap();
        let fetch = |path: &str| {
            let mut s = TcpStream::connect(("127.0.0.1", server.port())).unwrap();
            write!(
                s,
                "GET /{}/{path} HTTP/1.1\r\nHost: {}\r\n\r\n",
                server.token(),
                server.site.host
            )
            .unwrap();
            std::io::BufReader::new(s)
        };
        let barrier = std::sync::Barrier::new(2 * MAX_WORKERS);
        thread::scope(|scope| {
            for _ in 0..2 * MAX_WORKERS {
                scope.spawn(|| {
                    barrier.wait();
                    let mut text = String::new();
                    fetch("style.css").read_to_string(&mut text).unwrap();
                    assert!(
                        text.starts_with("HTTP/1.1 200 OK") && text.ends_with("body{color:red}")
                    );
                });
            }
            scope.spawn(|| {
                use std::io::BufRead;
                let mut s = fetch("index.html");
                let mut header = String::new();
                while !header.ends_with("\r\n\r\n") {
                    assert!(s.read_line(&mut header).unwrap() > 0);
                }
                assert!(header.contains(&format!("Content-Length: {len}\r\n")));
                assert_eq!(io::copy(&mut s, &mut io::sink()).unwrap(), len);
            });
        });
        assert_eq!(
            server.site.epoch().load(Ordering::Relaxed),
            2 * MAX_WORKERS as u64 * 15
        );
    }

    #[test]
    fn drip_does_not_extend_deadline_and_shutdown_wakes_full_slots() {
        let f = fixture("index.html", false, DEFAULT_BUDGET);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (socket, _) = listener.accept().unwrap();
        let drip = thread::spawn(move || {
            for _ in 0..50 {
                if client.write_all(b"x").is_err() {
                    break;
                }
                thread::sleep(Duration::from_millis(25));
            }
        });
        let start = Instant::now();
        assert!(
            f.site
                .serve(&socket, start + Duration::from_millis(200), f.site.epoch())
                .is_err()
        );
        assert!(start.elapsed() < Duration::from_secs(1));
        drop(socket);
        drip.join().unwrap();
        let server = LocalServer::start(&f.site.entry, &f.site.raw_root, 1024, false).unwrap();
        let epoch = server.site.epoch();
        let clients: Vec<_> = (0..MAX_WORKERS + 1)
            .map(|_| TcpStream::connect(("127.0.0.1", server.port())).unwrap())
            .collect();
        let start = Instant::now();
        while Arc::strong_count(&epoch) < MAX_WORKERS + 2 {
            assert!(start.elapsed() < REQUEST_TIMEOUT);
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(Arc::strong_count(&epoch), MAX_WORKERS + 2);
        drop(server);
        assert!(start.elapsed() < Duration::from_secs(2));
        assert_eq!(Arc::strong_count(&epoch), 1);
        drop(clients);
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
