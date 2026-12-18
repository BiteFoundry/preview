//! One headless browser per session over the DevTools pipe: launch, request policy, screencast
//! frames, input and page capture.

use crate::browser::find_browser;
use crate::local_server::{Listener, LocalServer};
use crate::spawn::{self, Child, Killer};
use crate::transport::{self, Receiver, Sender};
use anyhow::{Context as _, Result, anyhow, bail};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use preview_core::image_svg::check_pixel_budget;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const NAVIGATE_TIMEOUT: Duration = Duration::from_secs(20);
const CAPTURE_TIMEOUT: Duration = Duration::from_secs(15);
pub(crate) const CLOSE_GRACE: Duration = Duration::from_millis(300);
pub const MAX_FRAME_WIDTH: u32 = 4096;
pub const MAX_FRAME_HEIGHT: u32 = 8192;
/// CSS page size used by [`capture_html_page`].
const PAGE_WIDTH: u32 = 1024;
const PAGE_HEIGHT: u32 = 768;
const OFFLINE_META: &str = "<meta http-equiv=\"Content-Security-Policy\" content=\"default-src 'none' \
'unsafe-inline' 'unsafe-eval' data: blob:; style-src 'unsafe-inline' data: blob:; script-src \
'unsafe-inline' 'unsafe-eval' data: blob:; img-src data: blob:; font-src data: blob:; \
connect-src 'none';\">";

/// What the page may reach besides its own document.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NetworkPolicy {
    /// `http(s):` anywhere (TUI and CLI).
    PublicAndLocal,
    /// Nothing but the session's own document server (MCP).
    Offline,
}

/// Straight RGBA8 pixels of one screencast frame, `width * height * 4` bytes.
#[derive(Debug, Clone)]
pub struct RenderedFrame {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

/// One captured page as PNG bytes.
#[derive(Debug, Clone)]
pub struct CapturedPage {
    pub width: u32,
    pub height: u32,
    pub png: Vec<u8>,
}

/// The document to open.
#[derive(Debug, Clone, Copy)]
pub enum HtmlInput<'a> {
    /// A file inside `base_dir`, served from a scoped loopback server.
    File {
        path: &'a Path,
        base_dir: &'a Path,
        entry_max_bytes: u64,
    },
    /// HTML text (stdin), loaded into `about:blank` with no server.
    Inline(&'a str),
}

/// CSS viewport size and the device scale fixed for the browser's lifetime.
#[derive(Debug, Clone, Copy)]
pub struct Viewport {
    pub width: u32,
    pub height: u32,
    pub scale: f32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyKind {
    /// Special and navigation keys: `rawKeyDown` + `keyUp`.
    Nav,
    /// A printable ASCII character: `rawKeyDown` + `char` + `keyUp`.
    Char,
    /// Committed text such as Korean or a paste: `Input.insertText`.
    InsertText,
}

#[derive(Debug, Clone)]
pub struct KeyEventInput {
    pub kind: KeyKind,
    /// DOM `key`, e.g. `ArrowRight` or `a`.
    pub key: String,
    /// DOM `code`, e.g. `ArrowRight` or `KeyA`.
    pub code: String,
    /// The character for `Char`, the text for `InsertText`.
    pub text: String,
    pub windows_virtual_key_code: u32,
    /// CDP modifier bits: Alt 1, Ctrl 2, Meta 4, Shift 8.
    pub modifiers: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseButton {
    Left,
    Middle,
    Right,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum MouseKind {
    Move,
    Down(MouseButton),
    Up(MouseButton),
    Wheel { dx: f64, dy: f64 },
}

/// A mouse event at CSS coordinates `(x, y)`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MouseEventInput {
    pub x: f64,
    pub y: f64,
    pub kind: MouseKind,
    pub buttons: u32,
    pub click_count: u32,
    pub modifiers: u32,
}

/// Stops a session or capture from another thread: the browser is killed, so the blocked call
/// returns an error promptly.
#[derive(Clone, Default)]
pub struct CancelHandle(Arc<Mutex<CancelState>>);

#[derive(Default)]
struct CancelState {
    cancelled: bool,
    killer: Option<(Killer, Arc<Link>)>,
}

impl CancelHandle {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        let mut state = lock(&self.0);
        state.cancelled = true;
        if let Some((killer, link)) = state.killer.take() {
            let _ = killer.kill();
            link.close("cancelled".into());
        }
    }

    pub fn is_cancelled(&self) -> bool {
        lock(&self.0).cancelled
    }

    /// Registers the browser to kill; false (and killed) when already cancelled.
    fn arm(&self, killer: Killer, link: Arc<Link>) -> bool {
        let mut state = lock(&self.0);
        if state.cancelled {
            let _ = killer.kill();
            return false;
        }
        state.killer = Some((killer, link));
        true
    }

    fn disarm(&self) {
        lock(&self.0).killer = None;
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// How `Fetch.requestPaused` is answered.
#[derive(Debug, PartialEq, Eq)]
enum Decision {
    Continue,
    ContinueWithoutReferer,
    Block,
}

struct RequestPolicy {
    network: NetworkPolicy,
    /// `http://127.0.0.1:<port>/<token>/` while a document server runs.
    doc_prefix: Option<String>,
    token: Option<String>,
}

impl RequestPolicy {
    fn decide(&self, url: &str, referer: Option<&str>) -> Decision {
        let Ok(url) = url::Url::parse(url) else {
            return Decision::Block;
        };
        match url.scheme() {
            "data" | "blob" => Decision::Continue,
            "about" if url.path() == "blank" => Decision::Continue,
            "http" | "https" => {
                let own = self.doc_prefix.as_deref();
                if own.is_some_and(|prefix| url.as_str().starts_with(prefix)) {
                    Decision::Continue
                } else if self.network == NetworkPolicy::Offline {
                    Decision::Block
                } else if self
                    .token
                    .as_deref()
                    .is_some_and(|token| referer.is_some_and(|r| r.contains(token)))
                {
                    Decision::ContinueWithoutReferer
                } else {
                    Decision::Continue
                }
            }
            _ => Decision::Block,
        }
    }
}

#[derive(Default)]
struct State {
    /// Replies to blocking calls, by command id.
    pending: HashMap<u64, Option<Value>>,
    /// Fire-and-forget commands whose failure is reported through `last_error`.
    reported: HashSet<u64>,
    /// `(targetId, sessionId)` of the page being shown.
    page: Option<(String, String)>,
    intercepting: bool,
    loaded: Option<String>,
    http_error: Option<(String, u64)>,
    frame: Option<RenderedFrame>,
    last_error: Option<String>,
    writer: Option<Sender>,
}

struct Setup {
    session: String,
    popup: Option<String>,
    method: &'static str,
    dedicated_worker: bool,
}

/// What the caller threads and the reader thread share.
struct Link {
    next_id: AtomicU64,
    state: Mutex<State>,
    wake: Condvar,
    policy: RequestPolicy,
}

impl Link {
    fn lock(&self) -> MutexGuard<'_, State> {
        lock(&self.state)
    }

    fn close(&self, error: String) {
        let mut state = self.lock();
        if state.writer.take().is_some() {
            state.last_error = Some(error);
        }
        state.pending.clear();
        state.reported.clear();
        state.frame = None;
        self.wake.notify_all();
    }

    fn write(&self, id: u64, method: &str, params: Value, session: Option<&str>) -> Result<()> {
        let result = self
            .lock()
            .writer
            .as_mut()
            .context("browser session closed")
            .and_then(|tx| {
                tx.send(id, method, params, session)
                    .with_context(|| format!("cannot send {method} to the browser"))
            });
        if let Err(error) = &result {
            self.close(format!("{error:#}"));
        }
        result
    }

    /// Sends without waiting for the reply.
    fn send(&self, method: &str, params: Value, session: Option<&str>) -> Result<u64> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed) + 1;
        self.write(id, method, params, session)?;
        Ok(id)
    }

    /// Sends without waiting; a failure reply shows up in `last_error`.
    fn send_reported(&self, method: &str, params: Value, session: &str) -> Result<()> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed) + 1;
        self.lock().reported.insert(id);
        self.write(id, method, params, Some(session))
    }

    /// Sends and waits for the reply's `result`.
    fn call(
        &self,
        method: &str,
        params: Value,
        session: Option<&str>,
        deadline: Instant,
    ) -> Result<Value> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed) + 1;
        self.lock().pending.insert(id, None);
        let reply = self.write(id, method, params, session).and_then(|()| {
            self.wait(deadline, method, |s| {
                s.pending.get_mut(&id).and_then(Option::take)
            })
        });
        self.lock().pending.remove(&id);
        let mut reply = reply?;
        if let Some(error) = reply.get("error") {
            bail!(
                "{method} failed: {}",
                error["message"].as_str().unwrap_or("unknown error")
            );
        }
        Ok(reply["result"].take())
    }

    fn wait<T>(
        &self,
        deadline: Instant,
        what: &str,
        mut ready: impl FnMut(&mut State) -> Option<T>,
    ) -> Result<T> {
        let mut state = self.lock();
        loop {
            if state.writer.is_none() {
                bail!(
                    "{} while waiting for {what}",
                    state
                        .last_error
                        .as_deref()
                        .unwrap_or("browser session closed")
                );
            }
            if let Some(value) = ready(&mut state) {
                return Ok(value);
            }
            let now = Instant::now();
            if now >= deadline {
                bail!("timed out waiting for {what}");
            }
            state = self
                .wake
                .wait_timeout(state, deadline - now)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }

    /// Routes one message on the reader thread. `child_init` maps the ids of setup commands
    /// sent to auto-attached targets to their session (and, for a popup, its target to close),
    /// which resumes once all have replied.
    fn dispatch(&self, mut message: Value, child_init: &mut HashMap<u64, Setup>) {
        if let Some(id) = message.get("id").and_then(Value::as_u64) {
            let mut state = self.lock();
            if state.writer.is_none() {
                return;
            }
            if let Some(slot) = state.pending.get_mut(&id) {
                *slot = Some(message);
                self.wake.notify_all();
            } else if state.reported.remove(&id) {
                if let Some(error) = message.get("error") {
                    state.last_error = Some(
                        error["message"]
                            .as_str()
                            .unwrap_or("command failed")
                            .to_owned(),
                    );
                }
            } else if let Some(setup) = child_init.remove(&id) {
                drop(state);
                let session = setup.session;
                let error = &message["error"];
                let worker_fallback = setup.dedicated_worker && error["code"] == -32601;
                if !worker_fallback && (!error.is_null() || !message["result"].is_object()) {
                    self.close(format!("{} failed for {session}: {error}", setup.method));
                    return;
                }
                if !child_init.values().any(|s| s.session == session) {
                    let _ = self.send("Runtime.runIfWaitingForDebugger", json!({}), Some(&session));
                    if let Some(target) = setup.popup {
                        let _ = self.send("Target.closeTarget", json!({"targetId": target}), None);
                    }
                }
            }
            return;
        }
        let session = message
            .get("sessionId")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let session = session.as_deref();
        let params = message["params"].take();
        match message["method"].as_str().unwrap_or_default() {
            "Target.attachedToTarget" => self.on_attached(&params, session, child_init),
            "Fetch.requestPaused" => self.on_request(&params, session),
            "Page.screencastFrame" => self.on_frame(&params, session),
            "Page.lifecycleEvent" | "Network.responseReceived" => {
                let mut state = self.lock();
                if state.page.as_ref().is_some_and(|(id, page)| {
                    Some(page.as_str()) == session && params["frameId"] == *id
                }) && let Some(loader) = params["loaderId"].as_str()
                {
                    if params["name"] == "load" {
                        state.loaded = Some(loader.to_owned());
                        self.wake.notify_all();
                    } else if params["type"] == "Document"
                        && let Some(status @ 400..) = params["response"]["status"].as_u64()
                    {
                        state.http_error = Some((loader.to_owned(), status));
                    }
                }
            }
            "Page.javascriptDialogOpening" => {
                let _ = self.send(
                    "Page.handleJavaScriptDialog",
                    json!({"accept": true}),
                    session,
                );
            }
            _ => {}
        }
    }

    fn on_attached(
        &self,
        params: &Value,
        parent: Option<&str>,
        child_init: &mut HashMap<u64, Setup>,
    ) {
        let info = &params["targetInfo"];
        let target_id = info["targetId"].as_str().unwrap_or_default();
        let Some(child) = params["sessionId"].as_str() else {
            return;
        };
        let mut setup = [
            ("Target.setAutoAttach", auto_attach()),
            ("Fetch.enable", fetch_all()),
        ];
        let mut popup = None;
        if info["type"] == "page" {
            let mut state = self.lock();
            if parent.is_none() && state.page.is_none() {
                state.page = Some((target_id.to_owned(), child.to_owned()));
                self.wake.notify_all();
                return;
            }
            // A popup (window.open, target=_blank) is never shown. Closing it while it waits
            // for the debugger leaves its opener paused, so it resumes first, with scripts off
            // and requests intercepted, and then closes.
            drop(state);
            setup[0] = (
                "Emulation.setScriptExecutionDisabled",
                json!({"value": true}),
            );
            popup = Some(target_id.to_owned());
        }
        // Dedicated workers may lack these domains. Only the intercepted parent page
        // can provide their Fetch policy. A failed send closes the link, as does a failed reply.
        let state = self.lock();
        let dedicated_worker = info["type"] == "worker"
            && state.intercepting
            && state
                .page
                .as_ref()
                .is_some_and(|(_, page)| Some(page.as_str()) == parent);
        drop(state);
        for (method, params) in setup {
            let Ok(id) = self.send(method, params, Some(child)) else {
                return;
            };
            child_init.insert(
                id,
                Setup {
                    session: child.to_owned(),
                    popup: popup.clone(),
                    method,
                    dedicated_worker,
                },
            );
        }
    }

    fn on_request(&self, params: &Value, session: Option<&str>) {
        let request_id = &params["requestId"];
        let request = &params["request"];
        let headers = request["headers"].as_object();
        let referer = headers
            .and_then(|h| {
                h.iter()
                    .find(|(name, _)| name.eq_ignore_ascii_case("referer"))
            })
            .and_then(|(_, value)| value.as_str());
        let url = request["url"].as_str().unwrap_or_default();
        let (method, params) = match self.policy.decide(url, referer) {
            Decision::Continue => ("Fetch.continueRequest", json!({"requestId": request_id})),
            Decision::ContinueWithoutReferer => {
                let kept: Vec<Value> = headers
                    .into_iter()
                    .flatten()
                    .filter(|(name, _)| !name.eq_ignore_ascii_case("referer"))
                    .map(|(name, value)| json!({"name": name, "value": value}))
                    .collect();
                (
                    "Fetch.continueRequest",
                    json!({"requestId": request_id, "headers": kept}),
                )
            }
            Decision::Block => (
                "Fetch.failRequest",
                json!({"requestId": request_id, "errorReason": "BlockedByClient"}),
            ),
        };
        let _ = self.send(method, params, session);
    }

    fn on_frame(&self, params: &Value, session: Option<&str>) {
        // The integer screencast id, not the string target session.
        let ack = json!({"sessionId": params["sessionId"]});
        if self.send("Page.screencastFrameAck", ack, session).is_err() {
            return;
        }
        let decoded = params["data"]
            .as_str()
            .context("screencast frame without data")
            .and_then(decode_frame);
        let mut state = self.lock();
        if state.writer.is_none() {
            return;
        }
        match decoded {
            Ok(frame) => state.frame = Some(frame),
            Err(e) => state.last_error = Some(format!("bad screencast frame: {e:#}")),
        }
    }
}

fn auto_attach() -> Value {
    json!({"autoAttach": true, "waitForDebuggerOnStart": true, "flatten": true})
}

fn fetch_all() -> Value {
    json!({"patterns": [{"urlPattern": "*"}]})
}

fn read_loop(link: &Link, mut receiver: Receiver) {
    let mut child_init = HashMap::new();
    while link.lock().writer.is_some() {
        match receiver.recv() {
            Ok(Some(message)) => link.dispatch(message, &mut child_init),
            Ok(None) => link.close("the browser closed the DevTools pipe".into()),
            Err(e) => link.close(format!("cannot read the DevTools pipe: {e}")),
        }
    }
}

/// Decodes a base64 PNG screencast frame into straight RGBA8.
fn decode_frame(data: &str) -> Result<RenderedFrame> {
    let bytes = BASE64.decode(data)?;
    let mut decoder = png::Decoder::new(io::Cursor::new(&bytes));
    decoder.set_transformations(png::Transformations::normalize_to_color8());
    let mut reader = decoder.read_info()?;
    let (width, height) = (reader.info().width, reader.info().height);
    check_pixel_budget(width, height)?;
    if width > MAX_FRAME_WIDTH || height > MAX_FRAME_HEIGHT {
        bail!("frame {width}x{height} exceeds {MAX_FRAME_WIDTH}x{MAX_FRAME_HEIGHT}");
    }
    let mut buf = vec![0; reader.output_buffer_size().context("frame too large")?];
    let out = reader.next_frame(&mut buf)?;
    buf.truncate(out.buffer_size());
    let rgba = match out.color_type {
        png::ColorType::Rgba => buf,
        png::ColorType::Rgb => buf
            .as_chunks::<3>()
            .0
            .iter()
            .flat_map(|&[r, g, b]| [r, g, b, 255])
            .collect(),
        png::ColorType::Grayscale => buf.iter().flat_map(|&g| [g, g, g, 255]).collect(),
        png::ColorType::GrayscaleAlpha => buf
            .as_chunks::<2>()
            .0
            .iter()
            .flat_map(|&[g, a]| [g, g, g, a])
            .collect(),
        png::ColorType::Indexed => bail!("palette frame was not expanded"),
    };
    if rgba.len() as u64 != u64::from(width) * u64::from(height) * 4 {
        bail!("frame {width}x{height} decoded to {} bytes", rgba.len());
    }
    Ok(RenderedFrame {
        width,
        height,
        rgba,
    })
}

/// Width and height from a PNG header.
fn png_size(bytes: &[u8]) -> Result<(u32, u32)> {
    let reader = png::Decoder::new(io::Cursor::new(bytes)).read_info()?;
    Ok((reader.info().width, reader.info().height))
}

/// Puts the offline CSP `<meta>` right after `<head …>`, or first when there is none.
fn with_offline_csp(html: &str) -> String {
    let bytes = html.as_bytes();
    let head = (0..bytes.len()).find(|&i| {
        bytes[i..].len() > 5
            && bytes[i..i + 5].eq_ignore_ascii_case(b"<head")
            && (bytes[i + 5] == b'>' || bytes[i + 5].is_ascii_whitespace())
    });
    let at = head
        .and_then(|i| html[i..].find('>').map(|end| i + end + 1))
        .unwrap_or(0);
    format!("{}{OFFLINE_META}{}", &html[..at], &html[at..])
}

fn launch_args(
    profile: &Path,
    scale: f32,
    server: Option<&LocalServer>,
    blackhole: Option<&Listener>,
) -> Vec<OsString> {
    let mut user_data = OsString::from("--user-data-dir=");
    user_data.push(profile);
    let mut args: Vec<OsString> = vec![
        "--headless=new".into(),
        "--remote-debugging-pipe".into(),
        user_data,
        format!("--force-device-scale-factor={scale}").into(),
    ];
    for flag in [
        "--hide-scrollbars",
        "--no-first-run",
        "--no-default-browser-check",
        "--disable-extensions",
        "--mute-audio",
        "--disable-background-networking",
    ] {
        args.push(flag.into());
    }
    if let Some(blackhole) = blackhole {
        // Fetch does not see WebSockets or preconnects: everything but the document server goes
        // to a proxy that drops every connection, and no name resolves.
        args.push("--host-resolver-rules=MAP * ~NOTFOUND, EXCLUDE 127.0.0.1".into());
        args.push(format!("--proxy-server=http://127.0.0.1:{}", blackhole.port()).into());
        let bypass = match server {
            Some(server) => format!(
                "--proxy-bypass-list=<-loopback>;127.0.0.1:{}",
                server.port()
            ),
            None => "--proxy-bypass-list=<-loopback>".to_owned(),
        };
        args.push(bypass.into());
    }
    args.push("about:blank".into());
    args
}

/// A launched browser showing one page. Dropping it tears everything down.
struct Browser {
    link: Arc<Link>,
    child: Child,
    reader: Option<JoinHandle<()>>,
    writer: Option<JoinHandle<()>>,
    server: Option<LocalServer>,
    blackhole: Option<Listener>,
    profile: PathBuf,
    cancel: Option<CancelHandle>,
    target_id: String,
    page: String,
    inline: Option<String>,
    scale: f32,
    closed: bool,
}

impl Browser {
    fn launch(
        input: HtmlInput<'_>,
        view: Viewport,
        policy: NetworkPolicy,
        cancel: Option<&CancelHandle>,
    ) -> Result<Self> {
        if cancel.is_some_and(CancelHandle::is_cancelled) {
            bail!("cancelled");
        }
        let program = find_browser()?;
        let offline = policy == NetworkPolicy::Offline;
        let server = match input {
            HtmlInput::File {
                path,
                base_dir,
                entry_max_bytes,
            } => Some(LocalServer::start(
                path,
                base_dir,
                entry_max_bytes,
                offline,
            )?),
            HtmlInput::Inline(_) => None,
        };
        let blackhole = if offline {
            Some(Listener::blackhole()?)
        } else {
            None
        };
        let profile = std::env::temp_dir().join(format!(
            "preview-cdp-profile-{:016x}",
            rand::random::<u64>()
        ));
        std::fs::create_dir(&profile)
            .with_context(|| format!("cannot create {}", profile.display()))?;
        let args = launch_args(&profile, view.scale, server.as_ref(), blackhole.as_ref());
        let (child, to_browser, from_browser) = match spawn::spawn(&program, &args) {
            Ok(spawned) => spawned,
            Err(e) => {
                let _ = std::fs::remove_dir_all(&profile);
                return Err(anyhow!("cannot start {}: {e}", program.display()));
            }
        };
        let (writer, queue) = transport::channel();
        let link = Arc::new(Link {
            next_id: AtomicU64::new(0),
            state: Mutex::new(State {
                writer: Some(writer),
                ..State::default()
            }),
            wake: Condvar::new(),
            policy: RequestPolicy {
                network: policy,
                doc_prefix: server.as_ref().map(LocalServer::prefix),
                token: server.as_ref().map(|s| s.token().to_owned()),
            },
        });
        let mut browser = Browser {
            link: link.clone(),
            child,
            reader: None,
            writer: None,
            server,
            blackhole,
            profile,
            cancel: None,
            target_id: String::new(),
            page: String::new(),
            inline: match input {
                HtmlInput::Inline(html) if offline => Some(with_offline_csp(html)),
                HtmlInput::Inline(html) => Some(html.to_owned()),
                HtmlInput::File { .. } => None,
            },
            scale: view.scale,
            closed: false,
        };
        let output = link.clone();
        browser.writer = Some(
            std::thread::Builder::new()
                .name("preview-cdp-writer".into())
                .spawn(move || {
                    if let Err(e) = transport::write_loop(to_browser, queue) {
                        output.close(format!("cannot write the DevTools pipe: {e}"));
                    }
                })?,
        );
        browser.reader = Some(
            std::thread::Builder::new()
                .name("preview-cdp-reader".into())
                .spawn(move || read_loop(&link, Receiver::new(from_browser)))?,
        );
        if let Some(cancel) = cancel {
            browser.cancel = Some(cancel.clone());
            if !cancel.arm(browser.child.killer(), browser.link.clone()) {
                bail!("cancelled");
            }
        }
        browser.connect(view)?;
        browser.navigate()?;
        Ok(browser)
    }

    /// Attaches to the first page and installs download, auto-attach and request interception
    /// on `about:blank` before anything loads.
    fn connect(&mut self, view: Viewport) -> Result<()> {
        let deadline = Instant::now() + CONNECT_TIMEOUT;
        let link = &self.link;
        link.call("Target.setAutoAttach", auto_attach(), None, deadline)?;
        (self.target_id, self.page) =
            link.wait(deadline, "the browser's page", |s| s.page.clone())?;
        link.call(
            "Browser.setDownloadBehavior",
            json!({"behavior": "deny"}),
            None,
            deadline,
        )?;
        let metrics = json!({
            "width": view.width,
            "height": view.height,
            "deviceScaleFactor": view.scale,
            "mobile": false,
        });
        for (method, params) in [
            ("Page.enable", json!({})),
            ("Page.setLifecycleEventsEnabled", json!({"enabled": true})),
            ("Network.enable", json!({})),
            ("Target.setAutoAttach", auto_attach()),
            ("Fetch.enable", fetch_all()),
            ("Emulation.setDeviceMetricsOverride", metrics),
            ("Runtime.runIfWaitingForDebugger", json!({})),
        ] {
            link.call(method, params, Some(&self.page), deadline)?;
            if method == "Fetch.enable" {
                link.lock().intercepting = true;
            }
        }
        Ok(())
    }

    fn navigate(&mut self) -> Result<()> {
        if self.cancel.as_ref().is_some_and(CancelHandle::is_cancelled) {
            bail!("cancelled");
        }
        let deadline = Instant::now() + NAVIGATE_TIMEOUT;
        let url = if let Some(server) = &self.server {
            server.begin_load();
            server.entry_url()
        } else {
            // Restore the original origin too, even after following a link.
            "about:blank".to_owned()
        };
        let done = self.call("Page.navigate", json!({"url": url}), deadline)?;
        if let Some(error) = done["errorText"].as_str() {
            bail!("cannot load entry document: {error}");
        }
        let loader = done["loaderId"]
            .as_str()
            .context("no new document loaded")?;
        self.link.wait(deadline, "the page to load", |s| {
            (s.loaded.as_deref() == Some(loader)).then_some(())
        })?;
        if let Some((id, status)) = &self.link.lock().http_error
            && id == loader
        {
            bail!("cannot load entry document: HTTP {status}");
        }
        if let Some(html) = &self.inline {
            self.link.lock().loaded = None;
            let params = json!({"frameId": self.target_id, "html": html});
            self.call("Page.setDocumentContent", params, deadline)?;
            self.link.wait(deadline, "inline HTML to load", |s| {
                (s.loaded.as_deref() == Some(loader)).then_some(())
            })?;
        }
        Ok(())
    }

    fn call(&self, method: &str, params: Value, deadline: Instant) -> Result<Value> {
        self.link.call(method, params, Some(&self.page), deadline)
    }

    fn send(&self, method: &str, params: Value) -> Result<()> {
        self.link.send_reported(method, params, &self.page)
    }

    /// The caller enforces the grace period independently of a blocked pipe writer.
    fn close(&mut self) -> Result<()> {
        if std::mem::replace(&mut self.closed, true) {
            return Ok(());
        }
        if self.link.send("Browser.close", json!({}), None).is_ok() {
            #[cfg(windows)]
            self.child.wait_timeout(CLOSE_GRACE);
            // Waiting on the pipe lets the Unix leader exit without reaping it.
            #[cfg(unix)]
            drop(
                self.link
                    .wake
                    .wait_timeout_while(self.link.lock(), CLOSE_GRACE, |s| s.writer.is_some()),
            );
        }
        self.link.close("browser session closed".into());
        self.child.kill_and_wait()?;
        if let Some(cancel) = &self.cancel {
            cancel.disarm();
        }
        for thread in [self.writer.take(), self.reader.take()]
            .into_iter()
            .flatten()
        {
            let _ = thread.join();
        }
        self.server = None;
        self.blackhole = None;
        std::fs::remove_dir_all(&self.profile)
            .with_context(|| format!("cannot remove {}", self.profile.display()))
    }
}

impl Drop for Browser {
    fn drop(&mut self) {
        let _ = self.close();
    }
}

/// An interactive page: screencast frames out, keyboard and mouse in.
pub struct CdpSession {
    browser: Browser,
}

impl CdpSession {
    /// Opens `path` (inside `base_dir`) from a scoped loopback server and starts the screencast.
    pub fn open_file(
        path: &Path,
        base_dir: &Path,
        entry_max_bytes: u64,
        viewport: Viewport,
        policy: NetworkPolicy,
    ) -> Result<Self> {
        Self::open_file_cancellable(path, base_dir, entry_max_bytes, viewport, policy, None)
    }

    /// Like [`Self::open_file`], with cancellation through navigation and shutdown.
    pub fn open_file_cancellable(
        path: &Path,
        base_dir: &Path,
        entry_max_bytes: u64,
        viewport: Viewport,
        policy: NetworkPolicy,
        cancel: Option<&CancelHandle>,
    ) -> Result<Self> {
        let input = HtmlInput::File {
            path,
            base_dir,
            entry_max_bytes,
        };
        Self::open(input, viewport, policy, cancel)
    }

    /// Opens HTML text in `about:blank` (no server, no file access) and starts the screencast.
    pub fn open_html(html: &str, viewport: Viewport, policy: NetworkPolicy) -> Result<Self> {
        Self::open_html_cancellable(html, viewport, policy, None)
    }

    /// Like [`Self::open_html`], with cancellation through navigation and shutdown.
    pub fn open_html_cancellable(
        html: &str,
        viewport: Viewport,
        policy: NetworkPolicy,
        cancel: Option<&CancelHandle>,
    ) -> Result<Self> {
        Self::open(HtmlInput::Inline(html), viewport, policy, cancel)
    }

    fn open(
        input: HtmlInput<'_>,
        viewport: Viewport,
        policy: NetworkPolicy,
        cancel: Option<&CancelHandle>,
    ) -> Result<Self> {
        let session = Self {
            browser: Browser::launch(input, viewport, policy, cancel)?,
        };
        session.set_paused(false)?;
        Ok(session)
    }

    /// Changes the CSS viewport; the device scale stays as launched.
    pub fn resize(&self, width: u32, height: u32) -> Result<()> {
        let params = json!({
            "width": width,
            "height": height,
            "deviceScaleFactor": self.browser.scale,
            "mobile": false,
        });
        self.browser
            .send("Emulation.setDeviceMetricsOverride", params)
    }

    /// Returns to the original entry and waits for the main document to load.
    pub fn reload_entry(&mut self) -> Result<()> {
        self.browser.navigate()
    }

    /// Requests an in-place reload of the current page without waiting for completion.
    pub fn reload(&self) -> Result<()> {
        if let Some(server) = &self.browser.server {
            server.begin_load();
        }
        match &self.browser.inline {
            Some(html) => {
                let params = json!({"frameId": self.browser.target_id, "html": html});
                self.browser.send("Page.setDocumentContent", params)
            }
            None => self
                .browser
                .send("Page.reload", json!({"ignoreCache": true})),
        }
    }

    /// Stops or restarts the screencast (an inactive tab sends no frames).
    pub fn set_paused(&self, paused: bool) -> Result<()> {
        if paused {
            self.browser.send("Page.stopScreencast", json!({}))
        } else {
            let params = json!({"format": "png", "everyNthFrame": 1});
            self.browser.send("Page.startScreencast", params)
        }
    }

    pub fn send_key(&self, key: &KeyEventInput) -> Result<()> {
        let event = |kind: &str| {
            let mut params = json!({
                "type": kind,
                "key": key.key,
                "code": key.code,
                "windowsVirtualKeyCode": key.windows_virtual_key_code,
                "modifiers": key.modifiers,
            });
            if kind == "char" {
                params["text"] = json!(key.text);
            }
            params
        };
        let kinds: &[&str] = match key.kind {
            KeyKind::InsertText => {
                return self
                    .browser
                    .send("Input.insertText", json!({"text": key.text}));
            }
            KeyKind::Nav => &["rawKeyDown", "keyUp"],
            KeyKind::Char => &["rawKeyDown", "char", "keyUp"],
        };
        for kind in kinds {
            self.browser.send("Input.dispatchKeyEvent", event(kind))?;
        }
        Ok(())
    }

    pub fn send_mouse(&self, mouse: &MouseEventInput) -> Result<()> {
        let name = |button: MouseButton| match button {
            MouseButton::Left => "left",
            MouseButton::Middle => "middle",
            MouseButton::Right => "right",
        };
        let (kind, button, dx, dy) = match mouse.kind {
            MouseKind::Move => ("mouseMoved", "none", 0.0, 0.0),
            MouseKind::Down(b) => ("mousePressed", name(b), 0.0, 0.0),
            MouseKind::Up(b) => ("mouseReleased", name(b), 0.0, 0.0),
            MouseKind::Wheel { dx, dy } => ("mouseWheel", "none", dx, dy),
        };
        let params = json!({
            "type": kind,
            "x": mouse.x,
            "y": mouse.y,
            "button": button,
            "buttons": mouse.buttons,
            "clickCount": mouse.click_count,
            "modifiers": mouse.modifiers,
            "deltaX": dx,
            "deltaY": dy,
        });
        self.browser.send("Input.dispatchMouseEvent", params)
    }

    /// The newest frame since the last call, if any.
    pub fn take_latest_frame(&self) -> Option<RenderedFrame> {
        self.browser.link.lock().frame.take()
    }

    /// Whether a frame is waiting for [`Self::take_latest_frame`].
    pub fn has_frame(&self) -> bool {
        self.browser.link.lock().frame.is_some()
    }

    /// The last asynchronous failure (a rejected input command, a bad frame, the browser exiting).
    pub fn last_error(&self) -> Option<String> {
        self.browser.link.lock().last_error.clone()
    }

    /// Closes the browser and removes its profile; also done on drop.
    pub fn shutdown(&mut self) -> Result<()> {
        self.browser.close()
    }
}

/// Renders one 1024x768 CSS-pixel page of an HTML document to PNG at `dpi` (96 = 1:1).
pub fn capture_html_page(
    input: HtmlInput<'_>,
    page_index: usize,
    dpi: f32,
    policy: NetworkPolicy,
    cancel: Option<&CancelHandle>,
) -> Result<CapturedPage> {
    if !(dpi.is_finite() && dpi > 0.0 && dpi <= 300.0) {
        bail!("dpi must be a number in (0, 300]");
    }
    let view = Viewport {
        width: PAGE_WIDTH,
        height: PAGE_HEIGHT,
        scale: 1.0,
    };
    let mut browser = Browser::launch(input, view, policy, cancel)?;
    let deadline = Instant::now() + CAPTURE_TIMEOUT;
    let settle = "new Promise(r => requestAnimationFrame(() => requestAnimationFrame(() => r())))";
    browser.call(
        "Runtime.evaluate",
        json!({"expression": settle, "awaitPromise": true}),
        deadline,
    )?;
    let metrics = browser.call("Page.getLayoutMetrics", json!({}), deadline)?;
    let content_height = metrics["cssContentSize"]["height"]
        .as_f64()
        .context("Page.getLayoutMetrics returned no cssContentSize")?;
    let total_pages = (content_height.ceil() as u64)
        .div_ceil(u64::from(PAGE_HEIGHT))
        .max(1);
    if page_index as u64 >= total_pages {
        bail!(
            "page {} does not exist (the document has {total_pages})",
            page_index + 1
        );
    }
    let clip = json!({
        "x": 0,
        "y": page_index as u64 * u64::from(PAGE_HEIGHT),
        "width": PAGE_WIDTH,
        "height": PAGE_HEIGHT,
        "scale": f64::from(dpi) / 96.0,
    });
    let shot = browser.call(
        "Page.captureScreenshot",
        json!({"format": "png", "captureBeyondViewport": true, "clip": clip}),
        deadline,
    )?;
    let png = BASE64.decode(shot["data"].as_str().context("screenshot without data")?)?;
    let (width, height) = png_size(&png)?;
    check_pixel_budget(width, height)?;
    browser.close()?;
    Ok(CapturedPage { width, height, png })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy(network: NetworkPolicy) -> RequestPolicy {
        RequestPolicy {
            network,
            doc_prefix: Some("http://127.0.0.1:4000/0123456789abcdef0123456789abcdef/".into()),
            token: Some("0123456789abcdef0123456789abcdef".into()),
        }
    }

    fn test_link() -> (Link, std::sync::mpsc::Receiver<Value>) {
        let (writer, rx) = transport::channel();
        (
            Link {
                state: Mutex::new(State {
                    page: Some(("main".into(), "page".into())),
                    intercepting: true,
                    writer: Some(writer),
                    ..State::default()
                }),
                next_id: AtomicU64::new(0),
                wake: Condvar::new(),
                policy: policy(NetworkPolicy::Offline),
            },
            rx,
        )
    }

    fn attached(kind: &str) -> Value {
        json!({"sessionId": "child", "targetInfo": {"type": kind, "targetId": "target"}})
    }

    #[test]
    fn failed_send_and_eof_clear_all_waiters() {
        for disconnected in [false, true] {
            let (link, rx) = test_link();
            link.send_reported("Input.insertText", json!({}), "page")
                .unwrap();
            link.lock().pending.insert(123, None);
            if disconnected {
                drop(rx);
            } else {
                link.close("eof".into());
            }
            assert!(
                link.send_reported("Page.stopScreencast", json!({}), "page")
                    .is_err()
            );
            assert!(
                link.call(
                    "Page.enable",
                    json!({}),
                    None,
                    Instant::now() + CONNECT_TIMEOUT
                )
                .is_err()
            );
            let state = link.lock();
            assert!(state.writer.is_none() && state.last_error.is_some());
            assert!(state.reported.is_empty() && state.pending.is_empty());
        }
    }

    #[test]
    fn stalled_writer_never_blocks_reader_or_resumes_partial_setup() {
        for action in ["frame", "blocked request", "setup"] {
            let (link, queue) = test_link();
            let mut init = HashMap::new();
            let room = usize::from(action == "setup");
            for _ in 0..transport::MAX_COMMANDS - room {
                link.send_reported("Input.insertText", json!({}), "page")
                    .unwrap();
            }
            match action {
                "frame" => link.on_frame(&json!({"sessionId": 2}), Some("page")),
                "blocked request" => link.on_request(
                    &json!({"requestId":"id","request":{"url":"https://example.org/"}}),
                    Some("page"),
                ),
                _ => {
                    link.on_attached(&attached("iframe"), Some("page"), &mut init);
                    let id = *init.keys().next().unwrap();
                    link.dispatch(json!({"id":id,"result":{}}), &mut init);
                }
            }
            assert!(link.lock().writer.is_none());
            assert!(link.lock().reported.is_empty());
            assert!(
                queue
                    .try_iter()
                    .all(|m| m["method"] != "Runtime.runIfWaitingForDebugger")
            );
        }
    }

    #[test]
    fn child_needs_every_setup_reply_except_intercepted_worker_method_not_found() {
        for (kind, parent, intercepting, code, resume) in [
            ("iframe", "page", true, -32601, false),
            ("page", "page", true, -32601, false),
            ("shared_worker", "page", true, -32601, false),
            ("worker", "other", true, -32601, false),
            ("worker", "page", false, -32601, false),
            ("worker", "page", true, -32000, false),
            ("worker", "page", true, -32601, true),
        ] {
            let (link, queue) = test_link();
            link.lock().intercepting = intercepting;
            let mut init = HashMap::new();
            link.on_attached(&attached(kind), Some(parent), &mut init);
            let first = queue.try_recv().unwrap();
            let fetch = queue.try_recv().unwrap();
            assert_eq!(fetch["method"], "Fetch.enable");
            link.dispatch(json!({"id":fetch["id"],"error":{"code":code}}), &mut init);
            assert!(queue.try_recv().is_err());
            link.dispatch(json!({"id":first["id"],"result":{}}), &mut init);
            assert_eq!(link.lock().last_error.is_none(), resume);
            if resume {
                let message = queue.try_recv().unwrap();
                assert_eq!(message["method"], "Runtime.runIfWaitingForDebugger");
                assert_eq!(message["sessionId"], "child");
            }
            assert!(queue.try_recv().is_err());
        }
    }

    #[test]
    fn fetch_policy() {
        use Decision::*;
        let doc = "http://127.0.0.1:4000/0123456789abcdef0123456789abcdef/a.css";
        let leak = "http://127.0.0.1:4000/0123456789abcdef0123456789abcdef/index.html";
        for network in [NetworkPolicy::PublicAndLocal, NetworkPolicy::Offline] {
            let p = policy(network);
            for (url, want) in [
                ("about:blank", Continue),
                ("data:text/plain,hi", Continue),
                ("blob:http://127.0.0.1:4000/5f2a", Continue),
                (doc, Continue),
                ("file:///C:/Windows/win.ini", Block),
                ("file://server/share/x.css", Block),
                ("FILE:///etc/passwd", Block),
                ("chrome://settings", Block),
                ("ftp://example.com/x", Block),
                ("javascript:alert(1)", Block),
                ("about:config", Block),
                ("not a url", Block),
            ] {
                assert_eq!(p.decide(url, None), want, "{network:?} {url}");
            }
            let outside = [
                "https://example.com/",
                "http://127.0.0.1:4000/other/a.css",
                "http://127.0.0.1:4000/0123456789abcdef0123456789abcdef/../x",
                "http://127.0.0.1:4001/",
                "http://localhost:4000/0123456789abcdef0123456789abcdef/a.css",
            ];
            for url in outside {
                let want = match network {
                    NetworkPolicy::PublicAndLocal => Continue,
                    NetworkPolicy::Offline => Block,
                };
                assert_eq!(p.decide(url, None), want, "{network:?} {url}");
            }
            let stripped = match network {
                NetworkPolicy::PublicAndLocal => ContinueWithoutReferer,
                NetworkPolicy::Offline => Block,
            };
            assert_eq!(p.decide("https://cdn.test/x.js", Some(leak)), stripped);
            assert_eq!(
                p.decide(doc, Some(leak)),
                Continue,
                "own server keeps its referer"
            );
        }
        let stdin = RequestPolicy {
            network: NetworkPolicy::PublicAndLocal,
            doc_prefix: None,
            token: None,
        };
        assert_eq!(
            stdin.decide("https://cdn.test/x.js", Some("about:blank")),
            Decision::Continue
        );
        assert_eq!(stdin.decide("file:///etc/passwd", None), Decision::Block);
    }

    #[test]
    fn offline_meta_goes_after_head_or_first() {
        let with_head = with_offline_csp("<!doctype html><HEAD lang=en><title>x</title></head>");
        assert!(with_head.starts_with(
            "<!doctype html><HEAD lang=en><meta http-equiv=\"Content-Security-Policy\""
        ));
        let header_only = with_offline_csp("<header>x</header>");
        assert!(header_only.starts_with("<meta http-equiv"));
        assert!(header_only.ends_with("<header>x</header>"));
        assert!(with_offline_csp("").starts_with("<meta"));
        assert!(OFFLINE_META.contains("connect-src 'none';"));
    }

    #[test]
    fn frames_normalize_to_rgba() {
        let encode = |color: png::ColorType, data: &[u8], palette: Option<Vec<u8>>| {
            let mut out = Vec::new();
            let mut encoder = png::Encoder::new(&mut out, 2, 1);
            encoder.set_color(color);
            if let Some(palette) = palette {
                encoder.set_palette(palette);
            }
            encoder
                .write_header()
                .unwrap()
                .write_image_data(data)
                .unwrap();
            BASE64.encode(out)
        };
        let rgb = decode_frame(&encode(png::ColorType::Rgb, &[1, 2, 3, 4, 5, 6], None)).unwrap();
        assert_eq!((rgb.width, rgb.height), (2, 1));
        assert_eq!(rgb.rgba, [1, 2, 3, 255, 4, 5, 6, 255]);
        let gray = decode_frame(&encode(png::ColorType::Grayscale, &[7, 8], None)).unwrap();
        assert_eq!(gray.rgba, [7, 7, 7, 255, 8, 8, 8, 255]);
        let palette = Some(vec![10, 20, 30, 40, 50, 60]);
        let indexed = decode_frame(&encode(png::ColorType::Indexed, &[1, 0], palette)).unwrap();
        assert_eq!(indexed.rgba, [40, 50, 60, 255, 10, 20, 30, 255]);
        let rgba = decode_frame(&encode(
            png::ColorType::Rgba,
            &[1, 2, 3, 4, 5, 6, 7, 8],
            None,
        ))
        .unwrap();
        assert_eq!(rgba.rgba, [1, 2, 3, 4, 5, 6, 7, 8]);
        assert!(decode_frame("not base64!").is_err());
        assert!(decode_frame(&BASE64.encode(b"not a png")).is_err());
        let mut tall = Vec::new();
        let mut encoder = png::Encoder::new(&mut tall, 1, MAX_FRAME_HEIGHT + 1);
        encoder.set_color(png::ColorType::Grayscale);
        let pixels = vec![0u8; (MAX_FRAME_HEIGHT + 1) as usize];
        encoder
            .write_header()
            .unwrap()
            .write_image_data(&pixels)
            .unwrap();
        assert!(decode_frame(&BASE64.encode(tall)).is_err());
    }

    #[test]
    fn capture_rejects_bad_dpi_before_launching() {
        for dpi in [0.0, -1.0, 300.5, f32::NAN, f32::INFINITY] {
            let err = capture_html_page(
                HtmlInput::Inline("<p>x</p>"),
                0,
                dpi,
                NetworkPolicy::Offline,
                None,
            )
            .unwrap_err();
            assert!(err.to_string().contains("dpi"), "{dpi}: {err}");
        }
    }

    #[test]
    fn cancelled_handle_stops_before_launch() {
        let cancel = CancelHandle::new();
        cancel.cancel();
        let view = Viewport {
            width: 10,
            height: 10,
            scale: 1.0,
        };
        let path = Path::new("missing");
        for open in [
            CdpSession::open_html_cancellable("", view, NetworkPolicy::Offline, Some(&cancel)),
            CdpSession::open_file_cancellable(
                path,
                path,
                1,
                view,
                NetworkPolicy::Offline,
                Some(&cancel),
            ),
        ] {
            assert_eq!(open.err().unwrap().to_string(), "cancelled");
        }
        let err = capture_html_page(
            HtmlInput::Inline("<p>x</p>"),
            0,
            96.0,
            NetworkPolicy::Offline,
            Some(&cancel),
        )
        .unwrap_err();
        assert_eq!(err.to_string(), "cancelled");
    }
}
