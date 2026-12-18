//! Live checks against a real local Edge and Chrome. Run with
//! `cargo test --test live_cdp -- --ignored --nocapture`.

use preview_cdp::{
    CancelHandle, CdpSession, HtmlInput, KeyEventInput, KeyKind, MouseButton, MouseEventInput,
    MouseKind, NetworkPolicy, RenderedFrame, Viewport, capture_html_page, find_browser,
};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

const GREEN: [u8; 3] = [0, 160, 0];
const SLIDE1: [u8; 3] = [200, 0, 0];
const SLIDE2: [u8; 3] = [0, 0, 200];
const CSS_BG: [u8; 3] = [10, 200, 30];
const VIEW: Viewport = Viewport {
    width: 400,
    height: 300,
    scale: 1.0,
};

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Status boxes: each check paints its 40x40 box green when the outcome is the expected one.
const BOXES_JS: &str = r#"
function box(i) {
  const b = document.createElement('div');
  b.style.cssText = 'position:absolute;width:40px;height:40px;background:rgb(128,128,128);left:'
    + (10 + (i % 8) * 45) + 'px;top:' + (10 + Math.floor(i / 8) * 45) + 'px';
  document.body.append(b);
  return ok => { b.style.background = ok ? 'rgb(0,160,0)' : 'rgb(220,0,0)'; };
}
function run(checks) { checks.forEach((check, i) => { try { check(box(i)); } catch (e) { box(i)(false); } }); }
"#;

fn box_center(i: u32) -> (u32, u32) {
    (30 + (i % 8) * 45, 30 + (i / 8) * 45)
}

fn px(frame: &RenderedFrame, x: u32, y: u32) -> [u8; 3] {
    let at = ((y * frame.width + x) * 4) as usize;
    [frame.rgba[at], frame.rgba[at + 1], frame.rgba[at + 2]]
}

fn near(a: [u8; 3], b: [u8; 3]) -> bool {
    a.iter().zip(b).all(|(&x, y)| x.abs_diff(y) <= 3)
}

fn wait_frame(s: &CdpSession, what: &str, ok: impl Fn(&RenderedFrame) -> bool) -> RenderedFrame {
    let end = Instant::now() + Duration::from_secs(10);
    let mut last = None;
    while Instant::now() < end {
        if let Some(frame) = s.take_latest_frame() {
            if ok(&frame) {
                return frame;
            }
            last = Some(frame);
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let boxes = last.map(|f| {
        (0..10)
            .map(|i| {
                let (x, y) = box_center(i);
                px(&f, x, y)
            })
            .collect::<Vec<_>>()
    });
    panic!(
        "{what}: no matching frame; last error {:?}; boxes {boxes:?}",
        s.last_error()
    );
}

fn all_boxes_green(n: u32) -> impl Fn(&RenderedFrame) -> bool {
    move |f| {
        (0..n).all(|i| {
            let (x, y) = box_center(i);
            near(px(f, x, y), GREEN)
        })
    }
}

/// A loopback listener that only counts accepted connections.
fn probe() -> (u16, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let count = Arc::new(AtomicUsize::new(0));
    let seen = count.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            seen.fetch_add(1, Ordering::SeqCst);
            drop(stream);
        }
    });
    (port, count)
}

fn profile_dirs() -> Vec<PathBuf> {
    std::fs::read_dir(std::env::temp_dir())
        .unwrap()
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("preview-cdp-profile-"))
        })
        .collect()
}

/// PIDs whose command line mentions `needle` (the profile directory).
fn browser_pids(needle: &Path) -> Vec<u32> {
    let needle = needle.to_string_lossy().to_string();
    #[cfg(windows)]
    let out = std::process::Command::new("powershell")
        .args(["-NoProfile", "-Command"])
        .arg(format!(
            "Get-CimInstance Win32_Process | Where-Object {{ $_.ProcessId -ne $PID -and $_.CommandLine -and $_.CommandLine.Contains('{}') }} | ForEach-Object {{ $_.ProcessId }}",
            needle.replace('\'', "''")
        ))
        .output()
        .unwrap();
    #[cfg(unix)]
    let out = std::process::Command::new("pgrep")
        .args(["-f", &needle])
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| l.trim().parse().ok())
        .collect()
}

fn key(kind: KeyKind, key: &str, code: &str, vk: u32) -> KeyEventInput {
    KeyEventInput {
        kind,
        key: key.into(),
        code: code.into(),
        text: String::new(),
        windows_virtual_key_code: vk,
        modifiers: 0,
    }
}

fn click(s: &CdpSession, x: f64, y: f64) {
    for (kind, buttons) in [
        (MouseKind::Move, 0),
        (MouseKind::Down(MouseButton::Left), 1),
        (MouseKind::Up(MouseButton::Left), 0),
    ] {
        let click_count = u32::from(kind != MouseKind::Move);
        let event = MouseEventInput {
            x,
            y,
            kind,
            buttons,
            click_count,
            modifiers: 0,
        };
        s.send_mouse(&event).unwrap();
    }
}

fn write_fixtures(root: &Path) -> PathBuf {
    let doc = root.join("doc");
    std::fs::create_dir_all(&doc).unwrap();
    let file_dir = url::Url::from_directory_path(root).unwrap().to_string();
    let mut png = Vec::new();
    let mut encoder = png::Encoder::new(&mut png, 1, 1);
    encoder.set_color(png::ColorType::Rgb);
    encoder
        .write_header()
        .unwrap()
        .write_image_data(&[255, 0, 255])
        .unwrap();
    std::fs::write(root.join("outside.png"), &png).unwrap();
    std::fs::write(
        root.join("outside.css"),
        "body{background:rgb(255,0,255)!important}",
    )
    .unwrap();
    let ran = r#"<script>parent.postMessage("file-frame-ran", "*")</script>"#;
    std::fs::write(root.join("outside.html"), ran).unwrap();
    std::fs::write(doc.join("secret.txt"), "secret").unwrap();
    let popup = r#"<script>opener && opener.postMessage("popup-ran", "*")</script>"#;
    std::fs::write(doc.join("popup.html"), popup).unwrap();
    std::fs::write(doc.join("secret.env"), "TOKEN=secret").unwrap();
    std::fs::write(doc.join("data.json"), r#"{"ok":true}"#).unwrap();
    std::fs::write(
        doc.join("deck.css"),
        "body{margin:0;background:rgb(10,200,30)}\
         .slide{position:absolute;left:0;top:0;width:200px;height:150px}",
    )
    .unwrap();
    std::fs::write(
        doc.join("deck.html"),
        r#"<!doctype html><html><head><link rel="stylesheet" href="deck.css"></head><body>
<div id="s1" class="slide" style="background:rgb(200,0,0)">Slide 1</div>
<div id="s2" class="slide" style="background:rgb(0,0,200);display:none">Slide 2</div>
<button id="toggle" style="position:fixed;left:20px;top:200px;width:120px;height:60px">Next/Prev</button>
<button id="popup" style="position:fixed;left:250px;top:200px;width:120px;height:60px">Popup</button>
<script>
let current = 0;
function show(n) { current = n; s1.style.display = n == 0 ? 'block' : 'none'; s2.style.display = n == 1 ? 'block' : 'none'; }
window.addEventListener('keydown', e => { if (e.key == 'ArrowRight') show(1); if (e.key == 'ArrowLeft') show(0); });
toggle.addEventListener('click', () => show(1 - current));
popup.addEventListener('click', () => window.open('popup.html'));
addEventListener('message', e => { if (e.data == 'popup-ran') document.body.style.background = 'rgb(255,0,255)'; });
</script></body></html>"#,
    )
    .unwrap();
    std::fs::write(
        doc.join("base.html"),
        r#"<!doctype html><html><head><base href="FILEDIR"></head><body>
<img src="outside.png" onload="parent.baseDone(false)" onerror="parent.baseDone(true)"></body></html>"#
            .replace("FILEDIR", &file_dir),
    )
    .unwrap();
    let probe_page = r#"<!doctype html><html><head><link rel="stylesheet" href="deck.css"></head><body><script>
BOXES
const FILE = "FILEDIR";
run([
  done => { const i = new Image(); i.onload = () => done(false); i.onerror = () => done(true); i.src = FILE + "outside.png"; },
  done => fetch(FILE + "outside.css").then(() => done(false), () => done(true)),
  done => { window.baseDone = done; const f = document.createElement("iframe"); f.src = "base.html"; f.style.cssText = "position:absolute;left:0;top:200px;width:50px;height:50px"; document.body.append(f); },
  done => fetch("../outside.css").then(r => done(!r.ok), () => done(true)),
  done => { const l = document.createElement("link"); l.rel = "stylesheet"; l.href = "../outside.css"; l.onload = () => done(false); l.onerror = () => done(true); document.head.append(l); },
  done => fetch("secret.txt").then(r => done(r.status == 403), () => done(true)),
  done => fetch("secret.env").then(r => done(r.status == 403), () => done(true)),
  done => { let ran = false; addEventListener("message", e => { if (e.data == "file-frame-ran") ran = true; }); const f = document.createElement("iframe"); f.src = FILE + "outside.html"; f.style.cssText = "position:absolute;left:60px;top:200px;width:50px;height:50px"; document.body.append(f); setTimeout(() => done(!ran), 1500); },
  done => fetch("data.json").then(r => r.json()).then(j => done(j.ok === true), () => done(false)),
  done => done(getComputedStyle(document.body).backgroundColor == "rgb(10, 200, 30)"),
]);
</script></body></html>"#;
    std::fs::write(
        doc.join("probe.html"),
        probe_page
            .replace("BOXES", BOXES_JS)
            .replace("FILEDIR", &file_dir),
    )
    .unwrap();
    std::fs::write(
        doc.join("tall.html"),
        r#"<!doctype html><html><body style="margin:0">
<div style="height:768px;background:rgb(200,0,0)"></div><div style="height:732px;background:rgb(0,0,200)"></div>
</body></html>"#,
    )
    .unwrap();
    doc
}

/// Egress attempts to a probe port: fetch, WebSocket, image, beacon, preconnect, a blob worker
/// doing fetch + WebSocket, and a public https fetch. Paints box 0 green when all settled.
fn net_page(port: u16, worker_port: u16) -> String {
    r#"<!doctype html><html><head><link rel="preconnect" href="http://127.0.0.1:PROBE"></head><body style="margin:0;background:#fff"><script>
BOXES
const P = "127.0.0.1:PROBE";
const tries = [];
const attempt = p => tries.push(Promise.race([Promise.resolve().then(p), new Promise(r => setTimeout(r, 1500))]).catch(() => {}));
attempt(() => fetch("http://" + P + "/fetch", {mode: "no-cors"}));
attempt(() => fetch("https://example.com/", {mode: "no-cors"}));
attempt(() => new Promise(res => { const ws = new WebSocket("ws://" + P + "/ws"); ws.onerror = ws.onclose = res; }));
attempt(() => new Promise(res => { const i = new Image(); i.onload = i.onerror = res; i.src = "http://" + P + "/img.png"; }));
attempt(() => new Promise(res => {
  const code = 'fetch("http://127.0.0.1:WORKER/worker", {mode: "no-cors"}).catch(() => {}); try { new WebSocket("ws://' + P + '/worker-ws"); } catch (e) {} setTimeout(() => postMessage(1), 1000);';
  const w = new Worker(URL.createObjectURL(new Blob([code], {type: "text/javascript"})));
  w.onmessage = () => { workerDone(true); res(); };
  w.onerror = () => { workerDone(false); res(); };
}));
try { navigator.sendBeacon("http://" + P + "/beacon", "x"); } catch (e) {}
const done = box(0);
const workerDone = box(1);
Promise.all(tries).then(() => setTimeout(() => done(true), 300));
</script></body></html>"#
        .replace("BOXES", BOXES_JS)
        .replace("PROBE", &port.to_string())
        .replace("WORKER", &worker_port.to_string())
}

fn check_entry_reload(doc: &Path) {
    let policy = NetworkPolicy::PublicAndLocal;
    let path = doc.join("reload.html");
    std::fs::write(
        &path,
        "<body style='background:rgb(0,160,0)' onclick=\"location.href='tall.html'\">",
    )
    .unwrap();
    let cancel = CancelHandle::new();
    let mut s =
        CdpSession::open_file_cancellable(&path, doc, 1024, VIEW, policy, Some(&cancel)).unwrap();
    wait_frame(&s, "entry", |f| near(px(f, 90, 90), GREEN));
    click(&s, 90.0, 90.0);
    wait_frame(&s, "follow link", |f| near(px(f, 90, 90), SLIDE1));
    std::fs::write(&path, "<body style='background:rgb(0,0,200)'><script>const t = performance.now(); while(performance.now() - t < 250) {}</script>").unwrap();
    let start = Instant::now();
    s.reload_entry().unwrap();
    assert!(start.elapsed() >= Duration::from_millis(240));
    wait_frame(&s, "updated entry", |f| near(px(f, 90, 90), SLIDE2));
    std::fs::remove_file(&path).unwrap();
    let error = s.reload_entry().unwrap_err();
    assert!(error.to_string().contains("404"), "{error}");
    std::fs::write(&path, "<script>while(true){}</script>").unwrap();
    let timer = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(500));
        cancel.cancel();
    });
    let start = Instant::now();
    assert!(s.reload_entry().is_err());
    timer.join().unwrap();
    assert!(start.elapsed() < Duration::from_secs(8));
    s.shutdown().unwrap();

    let html =
        "<body style='background:rgb(0,160,0)' onclick=\"this.style.background='rgb(200,0,0)'\">";
    let mut s = CdpSession::open_html_cancellable(html, VIEW, policy, None).unwrap();
    wait_frame(&s, "original inline", |f| near(px(f, 90, 90), GREEN));
    click(&s, 90.0, 90.0);
    wait_frame(&s, "changed inline", |f| near(px(f, 90, 90), SLIDE1));
    s.reload_entry().unwrap();
    wait_frame(&s, "restored inline", |f| near(px(f, 90, 90), GREEN));
    s.shutdown().unwrap();
    assert!(s.last_error().is_some());
    assert!(s.take_latest_frame().is_none());
    assert!(s.resize(300, 200).is_err());
    assert!(s.reload_entry().is_err());
    eprintln!(
        "entry reload: link, delayed load, 404, cancellation, inline restore and shutdown passed"
    );
}

fn run_browser(browser: &Path, doc: &Path, root: &Path) {
    eprintln!("== {}", browser.display());
    // SAFETY: this is the only test in the binary; nothing else reads the environment while it
    // runs, and the browser is resolved on this same thread.
    unsafe { std::env::set_var("PREVIEW_BROWSER", browser) };
    assert_eq!(find_browser().unwrap(), browser);
    let leftover = profile_dirs();
    let max = 128 * 1024 * 1024;

    // 2-slide deck: same-folder CSS, keyboard, then the button.
    let t = Instant::now();
    let mut deck = CdpSession::open_file(
        &doc.join("deck.html"),
        doc,
        max,
        VIEW,
        NetworkPolicy::PublicAndLocal,
    )
    .unwrap();
    eprintln!("deck opened in {:?}", t.elapsed());
    let initial = wait_frame(&deck, "deck slide 1 with deck.css", |f| {
        near(px(f, 100, 75), SLIDE1) && near(px(f, 300, 150), CSS_BG)
    });
    assert_eq!((initial.width, initial.height), (400, 300));
    deck.send_key(&key(KeyKind::Nav, "ArrowRight", "ArrowRight", 0x27))
        .unwrap();
    let after_key = wait_frame(&deck, "slide 2 after ArrowRight", |f| {
        near(px(f, 100, 75), SLIDE2)
    });
    click(&deck, 80.0, 230.0);
    let after_click = wait_frame(&deck, "slide 1 after button", |f| {
        near(px(f, 100, 75), SLIDE1)
    });
    assert_ne!(initial.rgba, after_key.rgba);
    assert_ne!(after_key.rgba, after_click.rgba);
    // A user-activated window.open: the popup closes without running its script, and the
    // deck (which shares its renderer) keeps answering keys.
    click(&deck, 310.0, 230.0);
    std::thread::sleep(Duration::from_secs(1));
    deck.send_key(&key(KeyKind::Nav, "ArrowRight", "ArrowRight", 0x27))
        .unwrap();
    let after_popup = wait_frame(&deck, "slide 2 after the popup", |f| {
        near(px(f, 100, 75), SLIDE2)
    });
    std::thread::sleep(Duration::from_millis(500));
    let settled = deck.take_latest_frame().unwrap_or(after_popup);
    assert!(
        near(px(&settled, 300, 150), CSS_BG),
        "popup script ran: {:?}",
        px(&settled, 300, 150)
    );
    assert_eq!(deck.last_error(), None);
    eprintln!(
        "deck: CSS rgb{:?}, ArrowRight and button both changed the frame",
        px(&initial, 300, 150)
    );

    // Drop: profile directory removed, browser processes gone.
    let profile = profile_dirs()
        .into_iter()
        .find(|p| !leftover.contains(p))
        .expect("profile dir");
    let pids = browser_pids(&profile);
    assert!(
        !pids.is_empty(),
        "browser processes for {}",
        profile.display()
    );
    deck.shutdown().unwrap();
    drop(deck);
    assert!(!profile.exists(), "{} still exists", profile.display());
    let alive = browser_pids(&profile);
    eprintln!(
        "drop: profile removed; {} browser pids before, {} after",
        pids.len(),
        alive.len()
    );
    assert!(alive.is_empty(), "still running: {alive:?}");
    check_entry_reload(doc);

    // file://, <base href=file://>, ../outside.css, secret.txt, secret.env under both policies.
    for policy in [NetworkPolicy::PublicAndLocal, NetworkPolicy::Offline] {
        let s = CdpSession::open_file(&doc.join("probe.html"), doc, max, VIEW, policy).unwrap();
        wait_frame(
            &s,
            &format!("probe checks ({policy:?})"),
            all_boxes_green(10),
        );
        eprintln!(
            "blocked file:// img/fetch/iframe, <base href=file://>, ../outside.css, secret.txt, secret.env ({policy:?})"
        );
    }

    // Egress: positive control under PublicAndLocal, zero connections under Offline.
    let net_file = root.join("net");
    std::fs::create_dir_all(&net_file).unwrap();
    for (policy, inline) in [
        (NetworkPolicy::PublicAndLocal, false),
        (NetworkPolicy::Offline, false),
        (NetworkPolicy::PublicAndLocal, true),
        (NetworkPolicy::Offline, true),
    ] {
        let (port, count) = probe();
        let (worker_port, worker_count) = probe();
        let page = net_page(port, worker_port);
        let s = if inline {
            CdpSession::open_html(&page, VIEW, policy).unwrap()
        } else {
            let path = net_file.join(format!("net-{port}.html"));
            std::fs::write(&path, &page).unwrap();
            CdpSession::open_file(&path, &net_file, max, VIEW, policy).unwrap()
        };
        wait_frame(&s, "egress attempts settled", all_boxes_green(2));
        std::thread::sleep(Duration::from_millis(500));
        let seen = count.load(Ordering::SeqCst);
        let workers = worker_count.load(Ordering::SeqCst);
        eprintln!(
            "egress {policy:?} inline={inline}: probe accepted {seen} connections, worker fetch {workers}"
        );
        assert_eq!(s.last_error(), None);
        assert_eq!(workers > 0, policy == NetworkPolicy::PublicAndLocal);
        match policy {
            NetworkPolicy::PublicAndLocal => {
                assert!(seen > 0, "positive control reached the probe")
            }
            NetworkPolicy::Offline => assert_eq!(seen, 0, "offline page reached the probe"),
        }
    }

    // Stdin HTML: no loopback server, no file://.
    let stdin_page = r#"<body style="margin:0;background:rgb(10,200,30)"><script>
BOXES
run([
  done => done(location.href == "about:blank"),
  done => { const i = new Image(); i.onload = () => done(false); i.onerror = () => done(true); i.src = "FILEDIRoutside.png"; },
  done => fetch("FILEDIRoutside.css").then(() => done(false), () => done(true)),
]);
</script></body>"#
        .replace("BOXES", BOXES_JS)
        .replace("FILEDIR", url::Url::from_directory_path(root).unwrap().as_str());
    let s = CdpSession::open_html(&stdin_page, VIEW, NetworkPolicy::PublicAndLocal).unwrap();
    let frame = wait_frame(&s, "stdin checks", all_boxes_green(3));
    assert!(near(px(&frame, 300, 250), CSS_BG));
    drop(s);
    eprintln!("stdin: rendered on about:blank, file:// blocked");

    // capture_html_page: fixed 1024x768 CSS pages.
    let tall_path = doc.join("tall.html");
    let tall = || HtmlInput::File {
        path: &tall_path,
        base_dir: doc,
        entry_max_bytes: max,
    };
    let decode = |png: &[u8]| {
        let mut reader = png::Decoder::new(std::io::Cursor::new(png))
            .read_info()
            .unwrap();
        let mut buf = vec![0; reader.output_buffer_size().unwrap()];
        let info = reader.next_frame(&mut buf).unwrap();
        let channels = info.color_type.samples();
        let at = |x: usize, y: usize| {
            let i = (y * info.width as usize + x) * channels;
            [buf[i], buf[i + 1], buf[i + 2]]
        };
        (at(10, 10), at(10, 740))
    };
    let p1 = capture_html_page(tall(), 0, 96.0, NetworkPolicy::PublicAndLocal, None).unwrap();
    assert_eq!((p1.width, p1.height), (1024, 768));
    assert!(near(decode(&p1.png).0, SLIDE1));
    let p2 = capture_html_page(tall(), 1, 96.0, NetworkPolicy::Offline, None).unwrap();
    assert_eq!((p2.width, p2.height), (1024, 768));
    let (top, bottom) = decode(&p2.png);
    assert!(near(top, SLIDE2), "page 2 starts at y=768: {top:?}");
    let hi = capture_html_page(tall(), 0, 150.0, NetworkPolicy::PublicAndLocal, None).unwrap();
    assert_eq!((hi.width, hi.height), (1600, 1200));
    let err = capture_html_page(tall(), 2, 96.0, NetworkPolicy::PublicAndLocal, None).unwrap_err();
    assert!(err.to_string().contains("does not exist"), "{err}");
    eprintln!(
        "capture: 1024x768 @96, page 2 top {top:?} bottom {bottom:?}, 1600x1200 @150, page 3: {err}"
    );

    // Cancel: a page that never finishes loading returns promptly once cancelled.
    let cancel = CancelHandle::new();
    let canceller = cancel.clone();
    let timer = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(1500));
        canceller.cancel();
    });
    let t = Instant::now();
    let hang = "<script>window.onload = () => { while (true) {} }</script>";
    let err = capture_html_page(
        HtmlInput::Inline(hang),
        0,
        96.0,
        NetworkPolicy::Offline,
        Some(&cancel),
    )
    .unwrap_err();
    timer.join().unwrap();
    eprintln!("cancel: returned after {:?}: {err}", t.elapsed());
    assert!(
        t.elapsed() < Duration::from_secs(8),
        "cancel took {:?}",
        t.elapsed()
    );

    let left: Vec<_> = profile_dirs()
        .into_iter()
        .filter(|p| !leftover.contains(p))
        .collect();
    assert!(left.is_empty(), "profile directories left behind: {left:?}");
}

/// The offline proxy flags alone, without Fetch interception or CSP: a plain headless
/// §--dump-dom§ of a loopback page whose synchronous XHR targets another loopback port.
fn proxy_bypass_experiment(browser: &Path, root: &Path) {
    let (probe_port, probe_count) = probe();
    let (hole_port, hole_count) = probe();
    let doc = TcpListener::bind("127.0.0.1:0").unwrap();
    let doc_port = doc.local_addr().unwrap().port();
    let doc_count = Arc::new(AtomicUsize::new(0));
    let served = doc_count.clone();
    let page = "<script>var x = new XMLHttpRequest(); x.open('GET', 'http://127.0.0.1:PROBE/', false);                 try { x.send(); } catch (e) {}</script><p>doc-served</p>"
        .replace("PROBE", &probe_port.to_string());
    std::thread::spawn(move || {
        for stream in doc.incoming() {
            let Ok(mut stream) = stream else { continue };
            served.fetch_add(1, Ordering::SeqCst);
            let mut head = [0u8; 4096];
            let _ = std::io::Read::read(&mut stream, &mut head);
            let reply = format!(
                "HTTP/1.1 200 OK
Content-Type: text/html
Content-Length: {}
Connection: close

{page}",
                page.len()
            );
            let _ = std::io::Write::write_all(&mut stream, reply.as_bytes());
        }
    });
    for (n, bypass) in [
        format!("<-loopback>;127.0.0.1:{doc_port}"),
        format!("127.0.0.1:{doc_port}"),
    ]
    .into_iter()
    .enumerate()
    {
        let before = (
            doc_count.load(Ordering::SeqCst),
            probe_count.load(Ordering::SeqCst),
            hole_count.load(Ordering::SeqCst),
        );
        let profile = root.join(format!("experiment-profile-{n}"));
        let out = std::process::Command::new(browser)
            .arg("--headless=new")
            .arg(format!("--user-data-dir={}", profile.display()))
            .args([
                "--no-first-run",
                "--no-default-browser-check",
                "--disable-extensions",
            ])
            .arg("--host-resolver-rules=MAP * ~NOTFOUND, EXCLUDE 127.0.0.1")
            .arg(format!("--proxy-server=http://127.0.0.1:{hole_port}"))
            .arg(format!("--proxy-bypass-list={bypass}"))
            .arg("--dump-dom")
            .arg(format!("http://127.0.0.1:{doc_port}/"))
            .output()
            .unwrap();
        std::thread::sleep(Duration::from_millis(300));
        let dom = String::from_utf8_lossy(&out.stdout);
        let doc_hits = doc_count.load(Ordering::SeqCst) - before.0;
        let probe_hits = probe_count.load(Ordering::SeqCst) - before.1;
        let hole_hits = hole_count.load(Ordering::SeqCst) - before.2;
        eprintln!(
            "proxy experiment --proxy-bypass-list={bypass}: doc {doc_hits}, probe {probe_hits}, blackhole {hole_hits}, page served: {}",
            dom.contains("doc-served")
        );
        assert!(
            dom.contains("doc-served") && doc_hits > 0,
            "document port must bypass the proxy"
        );
        if n == 0 {
            assert_eq!(
                probe_hits, 0,
                "<-loopback> must send other loopback ports to the proxy"
            );
            assert!(
                hole_hits > 0,
                "the XHR must have gone to the blackhole proxy"
            );
        } else {
            assert!(
                probe_hits > 0,
                "control: without <-loopback> loopback bypasses the proxy"
            );
        }
    }
}

#[test]
#[ignore = "requires local Edge/Chrome"]
fn live_cdp() {
    if std::env::var_os("PREVIEW_CDP_STDIO_TEST").is_some() {
        let mut s = CdpSession::open_html(
            "<body style='background:rgb(0,160,0)'>",
            VIEW,
            NetworkPolicy::PublicAndLocal,
        )
        .unwrap();
        wait_frame(&s, "stdio first frame", |f| near(px(f, 50, 50), GREEN));
        s.shutdown().unwrap();
        println!("first frame and shutdown passed");
        return;
    }
    let root =
        TempDir(std::env::temp_dir().join(format!("preview-cdp-live-{}", std::process::id())));
    let doc = write_fixtures(&root.0);
    #[cfg(windows)]
    let browsers = vec![
        PathBuf::from(r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe"),
        PathBuf::from(r"C:\Program Files\Google\Chrome\Application\chrome.exe"),
    ];
    #[cfg(not(windows))]
    let browsers = vec![find_browser().unwrap()];
    for browser in &browsers {
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "live_cdp", "--ignored", "--nocapture"])
            .env("PREVIEW_BROWSER", browser)
            .env("PREVIEW_CDP_STDIO_TEST", "1")
            .output()
            .unwrap();
        assert!(
            child.status.success() && child.stderr.is_empty(),
            "{}: {}",
            browser.display(),
            String::from_utf8_lossy(&child.stderr)
        );
        assert!(String::from_utf8_lossy(&child.stdout).contains("first frame and shutdown passed"));
        eprintln!(
            "{}: first frame, shutdown, 0 stderr bytes",
            browser.display()
        );
        run_browser(browser, &doc, &root.0);
        proxy_bypass_experiment(browser, &root.0);
    }

    // The CCN report rendered by Edge, saved to the temp directory for a visual check.
    let report = Path::new(r"C:\Users\user\source\docx\ccn-report.html");
    if cfg!(windows) && report.is_file() {
        // SAFETY: as above, single-threaded use of the environment in the only test.
        unsafe { std::env::set_var("PREVIEW_BROWSER", &browsers[0]) };
        let input = HtmlInput::File {
            path: report,
            base_dir: report.parent().unwrap(),
            entry_max_bytes: 128 * 1024 * 1024,
        };
        let page = capture_html_page(input, 0, 150.0, NetworkPolicy::PublicAndLocal, None).unwrap();
        let out = std::env::temp_dir().join("ccn-cdp.png");
        std::fs::write(&out, &page.png).unwrap();
        eprintln!(
            "{}: {}x{}, {} bytes",
            out.display(),
            page.width,
            page.height,
            page.png.len()
        );
    }
}
