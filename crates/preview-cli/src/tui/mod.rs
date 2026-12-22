//! Interactive viewer: tabs, directory browser, hot reload and terminal graphics.

mod app;
#[cfg(feature = "office")]
mod office;
mod view;
#[cfg(feature = "cdp")]
mod web;
mod worker;

use std::borrow::Cow;
use std::collections::VecDeque;
use std::io::{self, BufWriter, IsTerminal, Stdout, Write};
use std::path::Path;
use std::sync::mpsc::RecvTimeoutError;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use bitefoundry_media::win_console::{register_event_consumer, take_buffered_events};
use bitefoundry_media::{
    ActivePixelGraphic, KittyImageIds, PixelLayerTracker, TerminalGraphicsCaps,
    clamp_pixel_rect_above_status, flush_and_reset_always_update, mark_always_update_rects,
    parse_pixel_key, probe_terminal_graphics_caps_cli_with_passthrough,
    reconcile_and_emit_pixels_with_options, refresh_cell_pixel_size_with_passthrough,
};
use bitefoundry_theme::{
    DEFAULT_OSC11_TIMEOUT, discover_app_themes, discover_themes, is_no_color_env,
    probe_terminal_brightness, resolve_auto_theme_id, shared_themes_dir,
};
use bitefoundry_tui_chrome::{
    EventReader, FramePacer, PasteBurstDetector, SafeCursorBackend, SyncGuard, TerminalGuard,
    TerminalOptions, earliest_deadline, event_invalidates_hitmap, install_panic_hook,
    refresh_cell_px_paused, register_panic_cleanup, run_with_suspended_tui,
};
use bitefoundry_tui_preview::PixelLayerPlacement;
use crossterm::event::{self, Event, MouseEventKind};
use ratatui::backend::{Backend, CrosstermBackend};
use ratatui::layout::Rect;
use ratatui::{Terminal, Viewport};

use crate::cli::{Mode, TuiArgs};
use app::App;

type Term = Terminal<SafeCursorBackend<CrosstermBackend<BufWriter<Stdout>>>>;
pub enum Input {
    Terminal(Event),
    #[cfg(feature = "cdp")]
    Ready(u64),
}

// The panic hook only accepts a function pointer.
static KITTY: Mutex<Option<KittyImageIds>> = Mutex::new(None);

fn safe_rect(cols: u16, rows: u16) -> Rect {
    Rect::new(0, 0, cols, rows.min(u16::MAX / cols.max(1)))
}

fn fixed_terminal<B: Backend>(backend: B) -> Result<Terminal<B>, B::Error> {
    let size = backend.size()?;
    let area = safe_rect(size.width, size.height);
    let mut terminal = Terminal::with_options(
        backend,
        ratatui::TerminalOptions {
            viewport: Viewport::Fixed(area),
        },
    )?;
    terminal.resize(area)?;
    Ok(terminal)
}

fn resize<B: Backend>(terminal: &mut Terminal<B>, cols: u16, rows: u16) -> Result<(), B::Error> {
    let area = safe_rect(cols, rows);
    if terminal.get_frame().area() != area {
        terminal.resize(area)?;
    }
    Ok(())
}

pub fn run(args: TuiArgs) -> Result<()> {
    let text_mode = args.text_ui || args.mode == Mode::Text;
    let mut app = App::new(&args)?;
    let _consumer = register_event_consumer();
    let tty_input = io::stdin().is_terminal();
    // Probed once, before raw mode: a later OSC 11 reply would race with key input.
    let no_color = is_no_color_env();
    let brightness = if no_color {
        None
    } else {
        probe_terminal_brightness(DEFAULT_OSC11_TIMEOUT)
    };

    // `<config>/preview-cli`, beside the shared `<config>/bitefoundry/themes`.
    let catalog = match shared_themes_dir().and_then(|d| Some(d.parent()?.parent()?.to_owned())) {
        Some(config) => discover_app_themes(&config.join("preview-cli")),
        None => discover_themes(&[]),
    };
    let theme = if no_color {
        "no-color"
    } else {
        resolve_auto_theme_id(brightness, "midnight-dark", "daylight-light")
    };
    app.set_theme_catalog(catalog, theme);
    if args.paths.is_empty() {
        if tty_input {
            app.open_path(Path::new("."), None);
        } else {
            app.open_stdin(&args.source)?;
        }
    } else {
        app.open_initial(&args.paths, args.source.kind);
    }
    install_panic_hook();
    register_panic_cleanup(panic_cleanup);
    let mut guard = TerminalGuard::enter_with_options(TerminalOptions {
        keyboard_enhancement: true,
        ..TerminalOptions::default()
    })?;
    let (caps, passthrough) = if text_mode {
        (TerminalGraphicsCaps::default(), false)
    } else {
        probe_terminal_graphics_caps_cli_with_passthrough(args.protocol.preference())
    };
    *KITTY.lock().unwrap() = Some(KittyImageIds::new(passthrough));
    app.set_graphics(caps, passthrough, text_mode);
    for ev in take_buffered_events() {
        app.input.0.send(Input::Terminal(ev))?;
    }
    // Piped stdin is the document, so keys are read synchronously from the terminal instead.
    let events = if tty_input {
        let tx = app.input.0.clone();
        Some(EventReader::spawn(move |ev| {
            tx.send(Input::Terminal(ev)).is_ok()
        })?)
    } else {
        None
    };

    let result = fixed_terminal(SafeCursorBackend::new(CrosstermBackend::new(
        BufWriter::new(io::stdout()),
    )))
    .map_err(anyhow::Error::from)
    .and_then(|mut terminal| {
        terminal.hide_cursor()?;
        terminal.clear()?;
        event_loop(&mut terminal, &mut app, &mut guard, events.as_ref())
    });
    drop(events);
    #[cfg(feature = "cdp")]
    app.stop_web();
    let _ = kitty_cleanup(&mut io::stdout());
    drop(guard);
    result
}

fn event_loop(
    terminal: &mut Term,
    app: &mut App,
    guard: &mut TerminalGuard,
    events: Option<&EventReader>,
) -> Result<()> {
    let mut tracker = PixelLayerTracker::default();
    // Where a live page's pixels are on screen.
    let mut web_shown = None;
    let mut pacer = FramePacer::default();
    let mut dirty = true;
    let mut hitmap_dirty = true;
    let mut queued = VecDeque::new();
    while !app.quit {
        let now = Instant::now();
        let frame_at = pacer.next_render_deadline(now);
        if dirty && frame_at.is_none() {
            draw(terminal, app, &mut tracker, &mut web_shown)?;
            pacer.mark_rendered(now);
            dirty = std::mem::take(&mut app.redraw);
            hitmap_dirty = dirty;
            if dirty {
                continue;
            }
        }
        // Wake for the next frame, the file watch, a background render or a live page's next
        // frame, whichever is first.
        let deadline = earliest_deadline(
            earliest_deadline(Some(app.next_watch_at), frame_at.filter(|_| dirty)),
            earliest_deadline(
                app.rendering().then(|| now + Duration::from_millis(20)),
                app.web_live().then(|| now + Duration::from_millis(16)),
            ),
        )
        .unwrap_or(app.next_watch_at);
        let timeout = deadline.saturating_duration_since(Instant::now());
        let read = |wait| next_input(events.is_some(), app, wait);
        if queued.is_empty()
            && let Some(input) = read(timeout)?
        {
            if cfg!(windows) {
                burst(input, || read(Duration::ZERO), &mut queued)?;
            } else {
                queued.push_back(input);
            }
        }
        let event = queued.pop_front();
        if let Some(Input::Terminal(ev)) = &event
            && needs_coordinates(app, ev)
            && (promote_selection(app, ev) || hitmap_dirty)
        {
            draw(terminal, app, &mut tracker, &mut web_shown)?;
            pacer.mark_rendered(Instant::now());
            dirty = std::mem::take(&mut app.redraw);
            hitmap_dirty = dirty;
        }
        let changed = match event {
            #[cfg(feature = "cdp")]
            Some(Input::Ready(req)) => app.finish_web(req),
            Some(Input::Terminal(Event::Resize(w, h))) => {
                resize(terminal, w, h)?;
                let (caps, passthrough) = (&mut app.caps, app.passthrough);
                refresh_cell_px_paused(events, guard, || {
                    refresh_cell_pixel_size_with_passthrough(caps, passthrough)
                });
                // The reader injects preserved records before resume. Direct poll has no reader.
                if events.is_none() {
                    for ev in take_buffered_events() {
                        app.input.0.send(Input::Terminal(ev))?;
                    }
                }
                app.handle_event(Event::Resize(w, h))
            }
            Some(Input::Terminal(ev)) => {
                let invalid = event_invalidates_hitmap(&ev)
                    || matches!(&ev, Event::Key(_) | Event::Paste(_))
                    || matches!(&ev, Event::Mouse(m) if matches!(m.kind, MouseEventKind::Drag(_) | MouseEventKind::Up(_)));
                let handled = app.handle_event(ev);
                dirty |= handled;
                handled && invalid
            }
            None => false,
        };
        let changed = changed | app.tick() | app.poll_renders();
        hitmap_dirty |= changed;
        dirty |= changed;
        #[cfg(feature = "cdp")]
        {
            dirty |= app.poll_web();
        }
        if let Some(url) = app.external_url.take()
            && let Err(err) = bitefoundry_runtime::desktop::open_external_url(&url)
        {
            app.status = format!("cannot open link: {err}");
        }
        if let Some(osc52) = app.clipboard.take() {
            let mut out = io::stdout();
            out.write_all(osc52.as_bytes())?;
            out.flush()?;
        }
        if let Some((name, bin, file)) = app.handoff.take() {
            let _ = kitty_cleanup(&mut io::stdout());
            let status = run_with_suspended_tui(terminal, guard, events, || {
                preview_core::office::app_command(&bin, &file).status()
            });
            (tracker, web_shown) = (PixelLayerTracker::default(), None);
            app.handed_off(name, status);
            hitmap_dirty = true;
            dirty = true;
        }
    }
    Ok(())
}

// A fast drag can arrive as Down and a distant Up with no intermediate move.
fn promote_selection(app: &mut App, ev: &Event) -> bool {
    if let Event::Mouse(m) = ev
        && m.kind == MouseEventKind::Up(event::MouseButton::Left)
        && app.selection.is_pending()
    {
        return app.selection.on_drag((m.column, m.row).into());
    }
    false
}

fn needs_coordinates(app: &App, ev: &Event) -> bool {
    let Event::Mouse(mouse) = ev else {
        return false;
    };
    event_invalidates_hitmap(ev)
        || (matches!(mouse.kind, MouseEventKind::Up(_)) && !app.web_captured())
}

// Classify the whole ready run before dispatching its first key. Preserve the boundary event.
fn burst(
    first: Input,
    mut read: impl FnMut() -> Result<Option<Input>>,
    out: &mut VecDeque<Input>,
) -> Result<()> {
    let mut detector = PasteBurstDetector::new();
    let mut input = Some(first);
    while let Some(Input::Terminal(Event::Key(key))) = &input
        && PasteBurstDetector::is_candidate_key(key)
    {
        detector.push(*key);
        input = read()?;
    }
    match detector.into_paste_or_keys() {
        Ok(text) => out.push_back(Input::Terminal(Event::Paste(text))),
        Err(keys) => out.extend(keys.into_iter().map(|key| Input::Terminal(Event::Key(key)))),
    }
    out.extend(input);
    Ok(())
}

fn next_input(channel: bool, app: &App, timeout: Duration) -> Result<Option<Input>> {
    #[cfg(feature = "cdp")]
    let waiting = !app.jobs.is_empty();
    #[cfg(not(feature = "cdp"))]
    let waiting = false;
    if !channel && let Ok(ev) = app.input.1.try_recv() {
        return Ok(Some(ev));
    }
    if !channel && !waiting {
        return Ok(event::poll(timeout)?
            .then(event::read)
            .transpose()?
            .map(Input::Terminal));
    }
    let wait = if channel {
        timeout
    } else {
        if event::poll(Duration::ZERO)? {
            return Ok(Some(Input::Terminal(event::read()?)));
        }
        timeout.min(Duration::from_millis(16))
    };
    match app.input.1.recv_timeout(wait) {
        Ok(ev) => Ok(Some(ev)),
        Err(RecvTimeoutError::Timeout) => Ok(None),
        Err(RecvTimeoutError::Disconnected) => bail!("terminal input closed"),
    }
}

type WebSlot = (u64, Rect, TerminalGraphicsCaps);

/// Draws one frame inside a synchronized update, erasing and emitting terminal pixel graphics
/// around the cell flush. A live page's bands go out after the cells, never in the same frame as
/// the tracker's placements (the view places none for it).
fn draw(
    terminal: &mut Term,
    app: &mut App,
    tracker: &mut PixelLayerTracker,
    web_shown: &mut Option<WebSlot>,
) -> Result<()> {
    let size = terminal.get_frame().area();
    let prefix = app.html_pixel_prefix();
    let active = active_for_view(tracker.active_placements(), prefix.as_deref());
    let mut placements = Vec::new();
    view::draw(&mut terminal.get_frame(), app, &active, &mut placements);
    let (desired, deferred) = plan_graphics(placements, prefix.as_deref(), size.width, size.height);
    #[cfg(feature = "cdp")]
    let web_slot = app
        .active_web()
        .map(|web| web.canvas_rect())
        .filter(|rect| !rect.is_empty())
        .map(|rect| (app.tabs[app.active].id, rect, app.caps));
    #[cfg(not(feature = "cdp"))]
    let web_slot: Option<WebSlot> = None;
    // The page moved, resized, switched tabs or went away: delete its bands and repaint its cells.
    let web_left = web_shown
        .filter(|old| Some(*old) != web_slot)
        .map(|(_, rect, _)| rect.intersection(size));
    let rendered = app.rendered_image();
    let sync = SyncGuard::begin()?;
    let _cleanup = CleanupOnPanic;
    let mut owner = KITTY.lock().unwrap();
    let ids = owner.as_mut().unwrap();
    if web_left.is_some() {
        ids.delete_bands(&mut io::stdout())?;
    }
    reconcile_and_emit_pixels_with_options(
        tracker,
        &mut io::stdout(),
        &desired,
        (size.width, size.height),
        ids,
        |out, plan| {
            out.flush()?;
            if plan.erase_and_redraw {
                mark_always_update_rects(terminal.current_buffer_mut(), &plan.erase_rects);
            }
            if let Some(old) = web_left {
                mark_always_update_rects(terminal.current_buffer_mut(), &[old]);
            }
            flush_and_reset_always_update(terminal, None)?;
            Ok(())
        },
        |idx, graphic| {
            let payload = match deferred.get(idx) {
                Some(Some(inline)) => Cow::Borrowed(&**inline),
                _ => {
                    let (key, image) = rendered?;
                    let parsed = parse_pixel_key(&graphic.cache_key);
                    if parsed.base_key != key || !image.protocol.is_pixel() {
                        return None;
                    }
                    let full = || image.pixel_payload.as_deref().map(Cow::Borrowed);
                    match parsed.crop {
                        Some((x, y, w, h)) => image
                            .viewport_pixel_payload_cow(x, y, w, h)
                            .map(|(payload, _, _)| payload)
                            .or_else(|| {
                                (image.cols <= w && image.rows <= h).then(full).flatten()
                            })?,
                        None => full()?,
                    }
                }
            };
            Some(payload)
        },
    )?;
    #[cfg(feature = "cdp")]
    if let (Some((_, _, caps)), passthrough) = (web_slot, app.passthrough)
        && let Some(web) = app.active_web()
    {
        if *web_shown != web_slot {
            web.invalidate();
        }
        web.emit(&mut io::stdout(), caps.protocol, passthrough, ids)?;
    }
    *web_shown = web_slot;
    sync.finish()?;
    Ok(())
}

/// Clamps placements above the status line into the graphics to emit and, in lockstep, their
/// inline payloads (HTML graphics carry their own). HTML keys get `prefix`
/// (`t{tab_id}:g{generation}:`) so another tab or a reload never reuses them.
fn plan_graphics(
    placements: Vec<PixelLayerPlacement>,
    prefix: Option<&str>,
    width: u16,
    height: u16,
) -> (Vec<ActivePixelGraphic>, Vec<Option<Arc<str>>>) {
    let (mut desired, mut deferred) = (Vec::new(), Vec::new());
    for p in placements {
        if let Some(rect) = clamp_pixel_rect_above_status(p.rect, width, height) {
            let key = match prefix {
                Some(prefix) => format!("{prefix}{}", p.cache_key),
                None => p.cache_key,
            };
            let len = p.payload.as_deref().map_or(0, str::len);
            desired.push(ActivePixelGraphic::new(key, rect, p.protocol, len));
            deferred.push(p.payload);
        }
    }
    (desired, deferred)
}

/// The graphics on screen as the current view knows them: an HTML view sees only its own,
/// with `prefix` removed.
fn active_for_view(active: &[ActivePixelGraphic], prefix: Option<&str>) -> Vec<ActivePixelGraphic> {
    let Some(prefix) = prefix else {
        return active.to_vec();
    };
    active
        .iter()
        .filter_map(|g| {
            let key = g.cache_key.strip_prefix(prefix)?;
            Some(ActivePixelGraphic {
                cache_key: key.to_owned(),
                ..g.clone()
            })
        })
        .collect()
}

// A panic during emission runs the hook before unwinding releases the owner lock.
struct CleanupOnPanic;
impl Drop for CleanupOnPanic {
    fn drop(&mut self) {
        if std::thread::panicking() {
            panic_cleanup();
        }
    }
}

fn kitty_cleanup(out: &mut impl Write) -> io::Result<()> {
    let mut owner = match KITTY.try_lock() {
        Ok(owner) => owner,
        Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner(),
        Err(std::sync::TryLockError::WouldBlock) => return Ok(()),
    };
    if let Some(ids) = owner.as_mut() {
        ids.delete_bands(out)?;
        ids.delete_previews(out)?;
        out.flush()?;
    }
    Ok(())
}

fn panic_cleanup() {
    let _ = kitty_cleanup(&mut io::stdout());
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::time::{Duration, Instant};

    use clap::Parser as _;
    use crossterm::event::{
        Event, KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
    };
    use ratatui::backend::TestBackend;
    use unicode_width::UnicodeWidthStr as _;

    use preview_core::office::LEGACY_OFFICE_MESSAGE;
    use preview_core::{FileKind, Source};

    use super::app::{App, Body};
    use super::view;
    use crate::cli::Cli;

    fn app() -> App {
        App::new(&Cli::try_parse_from(["preview"]).unwrap().tui).unwrap()
    }

    fn temp(name: &str, bytes: &[u8]) -> PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let seq = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("preview-tui-{}-{seq}-{name}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(name);
        std::fs::write(&path, bytes).unwrap();
        path
    }

    fn screen(app: &mut App) -> String {
        let mut terminal = ratatui::Terminal::new(TestBackend::new(80, 20)).unwrap();
        terminal
            .draw(|frame| view::draw(frame, app, &[], &mut Vec::new()))
            .unwrap();
        let mut out = String::new();
        let mut wide = false;
        for (i, cell) in terminal.backend().buffer().content().iter().enumerate() {
            if i > 0 && i % 80 == 0 {
                out.push('\n');
            }
            if !std::mem::take(&mut wide) {
                out.push_str(cell.symbol());
                wide = cell.symbol().width() > 1;
            }
        }
        out
    }

    fn press(app: &mut App, code: KeyCode, modifiers: KeyModifiers) {
        app.handle_event(Event::Key(KeyEvent::new(code, modifiers)));
    }

    /// Three 200x100 pages ("Alpha", "Beta", "Gamma") with bookmarks to pages 1 and 3.
    fn book_pdf() -> Vec<u8> {
        let mut objects = vec![
            "<< /Type /Catalog /Pages 2 0 R /Outlines 10 0 R >>".to_owned(),
            "<< /Type /Pages /Kids [3 0 R 4 0 R 5 0 R] /Count 3 >>".to_owned(),
        ];
        for i in 0..3 {
            objects.push(format!("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 100] /Resources << /Font << /F1 9 0 R >> >> /Contents {} 0 R >>", 6 + i));
        }
        for text in ["Alpha", "Beta", "Gamma"] {
            let content = format!("BT /F1 18 Tf 20 50 Td ({text}) Tj ET");
            objects.push(format!(
                "<< /Length {} >>\nstream\n{content}\nendstream",
                content.len()
            ));
        }
        objects.extend(
            [
                "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>",
                "<< /Type /Outlines /First 11 0 R /Last 12 0 R >>",
                "<< /Title (Intro) /Parent 10 0 R /Next 12 0 R /Dest [3 0 R /Fit] >>",
                "<< /Title (Later) /Parent 10 0 R /Dest [5 0 R /Fit] >>",
            ]
            .map(String::from),
        );
        pdf_bytes(&objects)
    }

    fn four_page_pdf() -> Vec<u8> {
        let mut objects = vec![
            "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
            "<< /Type /Pages /Kids [4 0 R 6 0 R 8 0 R 10 0 R] /Count 4 >>".to_owned(),
            "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_owned(),
        ];
        for text in ["Alpha", "Beta", "Gamma", "Delta"] {
            let content = format!("BT /F1 18 Tf 20 50 Td ({text}) Tj ET");
            let stream = objects.len() + 2;
            objects.push(format!("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 100] /Resources << /Font << /F1 3 0 R >> >> /Contents {stream} 0 R >>"));
            objects.push(format!(
                "<< /Length {} >>\nstream\n{content}\nendstream",
                content.len()
            ));
        }
        pdf_bytes(&objects)
    }

    fn pdf_bytes(objects: &[String]) -> Vec<u8> {
        let mut out = String::from("%PDF-1.4\n");
        let mut offsets = Vec::new();
        for (i, object) in objects.iter().enumerate() {
            offsets.push(out.len());
            out += &format!("{} 0 obj\n{object}\nendobj\n", i + 1);
        }
        let xref = out.len();
        out += &format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1);
        for offset in offsets {
            out += &format!("{offset:010} 00000 n \n");
        }
        let size = objects.len() + 1;
        out += &format!("trailer\n<< /Size {size} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n");
        out.into_bytes()
    }

    fn type_text(app: &mut App, text: &str) {
        text.chars()
            .for_each(|c| press(app, KeyCode::Char(c), KeyModifiers::NONE));
    }

    #[test]
    fn reopening_a_path_reactivates_its_tab() {
        let (a, b) = (temp("a.txt", b"first\n"), temp("b.csv", b"x,y\n1,2\n"));
        let mut app = app();
        app.open_path(&a, None);
        app.open_path(&b, None);
        app.open_path(&a, None);
        assert_eq!((app.tabs.len(), app.active), (2, 0));
        press(&mut app, KeyCode::Char('2'), KeyModifiers::ALT);
        assert_eq!(app.active, 1);
        assert!(screen(&mut app).contains("x │ y"));
        press(&mut app, KeyCode::Char('w'), KeyModifiers::CONTROL);
        assert_eq!(app.tabs.len(), 1);
    }

    #[test]
    fn hot_reload_replaces_a_changed_file() {
        let path = temp("live.txt", b"one\n");
        let mut app = app();
        app.open_path(&path, None);
        std::fs::write(&path, b"two lines\nmore\n").unwrap();
        app.next_watch_at = Instant::now();
        assert!(app.tick());
        let Body::Text(view) = &app.tabs[0].body else {
            panic!("text tab")
        };
        assert_eq!(view.lines, ["two lines", "more"]);
        app.next_watch_at = Instant::now();
        assert!(!app.tick(), "unchanged file is not re-read");
    }

    #[test]
    fn search_finds_matches_and_jumps() {
        let path = temp("search.txt", b"alpha\nbeta\nALPHA gamma\n");
        let mut app = app();
        app.open_path(&path, None);
        press(&mut app, KeyCode::Char('/'), KeyModifiers::NONE);
        type_text(&mut app, "alp");
        assert!(screen(&mut app).contains("/alp"));
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        press(&mut app, KeyCode::Char('n'), KeyModifiers::NONE);
        let Body::Text(view) = &app.tabs[0].body else {
            panic!("text tab")
        };
        assert_eq!((view.search.hits.as_slice(), view.top), (&[0, 2][..], 2));
    }

    #[test]
    fn long_logical_line_uses_display_rows_for_navigation_and_search() {
        let mut app = app();
        let line = format!("{}needle", "a".repeat(77 * 53));
        app.open_piped(
            Source::new(None, line.into_bytes(), Some(FileKind::Text)),
            None,
        );
        screen(&mut app);
        type_text(&mut app, "w");
        screen(&mut app);
        let top = |app: &mut App| app.tabs[0].body.text_view().unwrap().top;
        for (key, expected) in [
            (KeyCode::Down, 1),
            (KeyCode::PageDown, 19),
            (KeyCode::Up, 18),
            (KeyCode::PageUp, 0),
        ] {
            press(&mut app, key, KeyModifiers::NONE);
            assert_eq!(top(&mut app), expected);
        }
        mouse(&mut app, MouseEventKind::ScrollDown, 4, 2);
        assert_eq!(top(&mut app), 3);
        press(&mut app, KeyCode::End, KeyModifiers::NONE);
        assert_eq!(top(&mut app), 36);
        assert!(screen(&mut app).contains("needle"));
        assert!(app.hits.text_scrollbar.is_some());
        type_text(&mut app, "/needle");
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(top(&mut app), 53);
        assert!(screen(&mut app).lines().nth(1).unwrap().contains("needle"));
    }

    #[test]
    fn startup_and_scrolled_tabs_keep_real_indices_and_counter() {
        let mut app = app();
        let paths: Vec<_> = (0..10)
            .map(|i| temp(&format!("test-very-long-name-{i}.txt"), b"Plain text"))
            .collect();
        app.open_initial(&paths[..1], None);
        assert_eq!(
            app.tree.dir,
            std::fs::canonicalize(paths[0].parent().unwrap()).unwrap()
        );
        app.open_initial(&paths, None);
        assert_eq!(app.active, 0);
        assert!(!screen(&mut app).contains("p pretty"));
        app.open_path(&paths[9], None);
        app.status = "한글".repeat(60);
        let text = screen(&mut app);
        assert!(text.lines().last().unwrap().ends_with(" 10/10 "));
        assert!(text.lines().next().unwrap().contains("10:test"));
        let (i, r) = app.hits.tabs[0];
        assert!(i > 0 && i < 9);
        mouse(&mut app, MouseEventKind::Down(MouseButton::Left), r.x, r.y);
        assert_eq!(app.active, i);
    }

    #[test]
    fn text_ui_pdf_outline_preempts_text_hits_and_preserves_position() {
        let mut app =
            App::new(&Cli::try_parse_from(["preview", "--text-ui"]).unwrap().tui).unwrap();
        app.open_path(&temp("book.pdf", &book_pdf()), None);
        let text = screen(&mut app);
        assert!(
            text.contains("Alpha") && !text.contains("F6 pixels"),
            "{text}"
        );
        press(&mut app, KeyCode::F(6), KeyModifiers::NONE);
        type_text(&mut app, "O");
        if let Body::Visual(v) = &mut app.tabs[0].body {
            v.outline.resize(65536, v.outline[1].clone());
            v.toc = Some(65534);
        }
        assert!(screen(&mut app).contains("Outline"));
        let (r, top) = app.hits.outline.unwrap();
        assert!(top > 0);
        mouse(&mut app, MouseEventKind::ScrollDown, r.x, r.y);
        assert_eq!(app.tabs[0].body.text_view().unwrap().top, 0);
        screen(&mut app);
        mouse(&mut app, MouseEventKind::Down(MouseButton::Left), r.x, r.y);
        assert!(screen(&mut app).contains("Gamma"));
        type_text(&mut app, "r");
        assert!(screen(&mut app).contains("── page 3 ──"));
        assert!(
            matches!(&app.tabs[0].body,Body::Visual(v) if v.text.is_some() && v.state.index==2)
        );
    }

    #[test]
    fn reload_recomputes_search_without_losing_raw_json_mode() {
        let path = temp("data.json", br#"{"key":1}"#);
        let mut app = app();
        app.open_path(&path, None);
        type_text(&mut app, "pw/key");
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        std::fs::write(&path, br#"{"key":2}"#).unwrap();
        type_text(&mut app, "r");
        let view = app.tabs[0].body.text_view().unwrap();
        assert!(view.wrap);
        assert_eq!(view.lines, [r#"{"key":2}"#]);
        assert_eq!(view.search.hits, [0]);
    }

    #[test]
    fn text_ui_pdf_page_keys_follow_search_and_keep_wrapping() {
        let mut app =
            App::new(&Cli::try_parse_from(["preview", "--text-ui"]).unwrap().tui).unwrap();
        let path = temp("four.pdf", &four_page_pdf());
        app.open_path(&path, None);
        screen(&mut app);
        type_text(&mut app, "/Gamma");
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        type_text(&mut app, "w");
        let view = app.tabs[0].body.text_view().unwrap();
        view.reflow(4);
        let hit = view.position().0;
        assert_eq!(view.lines[hit], "Gamma");
        for (key, page) in [(']', 3), ('[', 2)] {
            press(&mut app, KeyCode::Char(key), KeyModifiers::NONE);
            let Body::Visual(v) = &app.tabs[0].body else {
                panic!("PDF tab")
            };
            let (view, starts) = v.text.as_ref().unwrap();
            assert_eq!(v.state.index, page);
            assert_eq!(view.position().0, starts[page]);
            assert!(view.wrap);
            assert_eq!(view.search.query, "Gamma");
            assert_eq!(view.search.hits, [hit]);
        }
        // Exercise OpenExternal without launching a desktop application.
        app.tabs[0].path = Some(path.with_file_name("missing.pdf"));
        type_text(&mut app, "o");
        assert!(app.status.starts_with("cannot open:"), "{}", app.status);
    }

    #[test]
    fn pdf_tab_renders_in_background_and_jumps_by_number_outline_and_text() {
        let path = temp("book.pdf", &book_pdf());
        let mut app = app();
        app.open_path(&path, None);
        let deadline = Instant::now() + Duration::from_secs(20);
        screen(&mut app);
        while !app.poll_renders() {
            assert!(Instant::now() < deadline, "page render timed out");
            std::thread::sleep(Duration::from_millis(10));
        }
        screen(&mut app);
        let page = |app: &App| match &app.tabs[0].body {
            Body::Visual(v) => {
                assert!(v.state.error.is_none(), "{:?}", v.state.error);
                (v.state.index, v.rendered.is_some(), v.text.is_some())
            }
            _ => panic!("visual tab"),
        };
        assert_eq!(page(&app), (0, true, false));
        press(&mut app, KeyCode::Char('g'), KeyModifiers::NONE);
        type_text(&mut app, "q2");
        assert!(!app.quit && screen(&mut app).contains("go to page: 2"));
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(page(&app).0, 1);
        screen(&mut app);
        assert_eq!(
            page(&app),
            (1, false, false),
            "old page cannot remain while the next is loading"
        );
        press(&mut app, KeyCode::Char('O'), KeyModifiers::SHIFT);
        let outline = screen(&mut app);
        assert!(
            outline.contains("Outline") && outline.contains("Later"),
            "{outline}"
        );
        press(&mut app, KeyCode::Down, KeyModifiers::NONE);
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(page(&app).0, 2);
        press(&mut app, KeyCode::F(6), KeyModifiers::NONE);
        let text = screen(&mut app);
        assert!(
            text.contains("── page 3 ──") && text.contains("Gamma"),
            "{text}"
        );
        press(&mut app, KeyCode::F(6), KeyModifiers::NONE);
        assert!(!page(&app).2);
        type_text(&mut app, "+r");
        assert!(
            matches!(&app.tabs[0].body,Body::Visual(v) if !v.state.fit_mode && v.state.zoom_pct>100 && v.state.index==2)
        );
    }

    #[test]
    fn office_tab_hands_off_or_says_how_to_install() {
        let path = temp("memo.docx", b"PK\x03\x04\x14\0\0\0\x08\0rest");
        let mut app = app();
        app.open_path(&path, None);
        press(&mut app, KeyCode::Char('e'), KeyModifiers::NONE);
        match &app.handoff {
            Some((name, bin, file)) => {
                assert_eq!(*name, "docx");
                assert!(bin.is_file());
                assert_eq!(file, &std::fs::canonicalize(&path).unwrap());
            }
            None => assert!(
                app.status.contains("npm i -g @bitefoundry/docx"),
                "{}",
                app.status
            ),
        }
    }

    const OLE2: &[u8] = b"\xD0\xCF\x11\xE0\xA1\xB1\x1A\xE1\0\0\0\0";

    #[test]
    fn legacy_and_unnamed_office_documents_name_no_app_and_hand_off_nothing() {
        let mut app = app();
        let piped = Source::new(None, OLE2.to_vec(), Some(FileKind::Office));
        for name in ["old.doc", "old.XLS", "old.ppt", ""] {
            match name {
                "" => app.open_piped(piped.clone(), Some(FileKind::Office)),
                name => app.open_path(&temp(name, OLE2), None),
            }
            let text = screen(&mut app);
            let expected = match name {
                "" => "Office document (12 bytes) of unknown format.",
                _ => LEGACY_OFFICE_MESSAGE,
            };
            assert!(text.contains(expected), "{text}");
            assert!(!text.contains("docx") && !text.contains("e open"), "{text}");
            press(&mut app, KeyCode::Char('e'), KeyModifiers::NONE);
            press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
            assert!(
                app.handoff.is_none() && app.status.is_empty(),
                "{}",
                app.status
            );
        }
    }

    #[test]
    fn ole2_and_empty_files_never_offer_handoff() {
        let mut app = app();
        app.open_path(&temp("empty.pdf", b""), Some(FileKind::Pdf));
        assert!(screen(&mut app).contains("Empty file: nothing to preview."));
        for piped in [false, true] {
            if piped {
                app.open_piped(
                    Source::new(Some("locked.docx".into()), OLE2.to_vec(), None),
                    None,
                );
            } else {
                app.open_path(&temp("locked.docx", OLE2), None);
            }
            let text = screen(&mut app);
            assert!(
                text.contains("encrypted") && !text.contains("e open") && !text.contains("Save it"),
                "{text}"
            );
            for key in [KeyCode::Char('e'), KeyCode::Enter] {
                press(&mut app, key, KeyModifiers::NONE);
                assert!(app.handoff.is_none() && app.status.is_empty());
            }
        }
    }

    #[cfg(feature = "office")]
    #[test]
    fn docx_tab_shows_paragraphs_and_its_search_takes_every_key() {
        use bitefoundry_docx::{DocxDocument, MarkdownDoc, MdBlock, MdInline};
        let mut lines: Vec<String> = (1..=60).map(|i| format!("Filler paragraph {i}")).collect();
        lines.push("The quarterly needle".into());
        let blocks = lines
            .into_iter()
            .map(|line| MdBlock::Paragraph(vec![MdInline::Text(line)]));
        let doc = MarkdownDoc {
            blocks: blocks.collect(),
            footnotes: Vec::new(),
        };
        let path = temp(
            "report.docx",
            &DocxDocument::from_markdown_doc_bytes(&doc).unwrap(),
        );
        let mut app = app();
        app.open_path(&path, None);
        let text = screen(&mut app);
        assert!(
            text.contains("Filler paragraph 1") && !text.contains("needle"),
            "{text}"
        );
        assert!(text.contains("e open in docx  / search"), "{text}");
        press(&mut app, KeyCode::Char('/'), KeyModifiers::NONE);
        type_text(&mut app, "quarterly");
        assert!(!app.quit && app.handoff.is_none());
        assert!(screen(&mut app).contains("/quarterly▏"));
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        let text = screen(&mut app);
        assert!(text.contains("The quarterly needle"), "{text}");
        assert!(text.contains("/quarterly: 1/1"), "{text}");
        press(&mut app, KeyCode::Char('r'), KeyModifiers::NONE);
        screen(&mut app);
        assert!(screen(&mut app).contains("The quarterly needle"));
        press(&mut app, KeyCode::Char('e'), KeyModifiers::NONE);
        assert!(app.handoff.is_some() || app.status.contains("npm i -g @bitefoundry/docx"));
        press(&mut app, KeyCode::Char('q'), KeyModifiers::NONE);
        assert!(app.quit);
    }

    #[cfg(feature = "office")]
    #[test]
    fn docx_paste_preserves_altgr_and_cancels_with_ctrl_c() {
        let mut app = app();
        let doc = bitefoundry_docx::MarkdownDoc {
            blocks: vec![],
            footnotes: vec![],
        };
        let bytes = bitefoundry_docx::DocxDocument::from_markdown_doc_bytes(&doc).unwrap();
        app.open_path(&temp("paste.docx", &bytes), None);
        type_text(&mut app, "/");
        app.handle_event(Event::Paste("qx/n".into()));
        press(
            &mut app,
            KeyCode::Char('@'),
            KeyModifiers::CONTROL | KeyModifiers::ALT,
        );
        press(&mut app, KeyCode::Char('w'), KeyModifiers::CONTROL);
        assert!(screen(&mut app).contains("/qx/n@▏"));
        press(&mut app, KeyCode::Char('c'), KeyModifiers::CONTROL);
        assert!(!app.quit && !screen(&mut app).contains("qx/n"));
    }

    #[cfg(feature = "office")]
    fn workbook() -> Vec<u8> {
        const NS: &str = r#"xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main""#;
        const REL: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";
        const SHEET_CT: &str =
            "application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml";
        let types = format!(
            r#"<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/><Override PartName="/xl/worksheets/sheet1.xml" ContentType="{SHEET_CT}"/><Override PartName="/xl/worksheets/sheet2.xml" ContentType="{SHEET_CT}"/></Types>"#
        );
        let root = format!(
            r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="{REL}/officeDocument" Target="xl/workbook.xml"/></Relationships>"#
        );
        let book = format!(
            r#"<workbook {NS} xmlns:r="{REL}"><sheets><sheet name="Fruit" sheetId="1" r:id="rId1"/><sheet name="More" sheetId="2" r:id="rId2"/></sheets></workbook>"#
        );
        let book_rels = format!(
            r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="{REL}/worksheet" Target="worksheets/sheet1.xml"/><Relationship Id="rId2" Type="{REL}/worksheet" Target="worksheets/sheet2.xml"/></Relationships>"#
        );
        let sheet = |word: &str| {
            format!(
                r#"<worksheet {NS}><sheetData><row r="1"><c r="A1" t="inlineStr"><is><t>{word}</t></is></c><c r="B1"><v>42</v></c></row><row r="3"><c r="D3"><v>990</v></c></row><row r="80"><c r="A80"><v>1</v></c></row></sheetData></worksheet>"#
            )
        };
        let (one, two) = (sheet("apple"), sheet("banana"));
        let parts: [(&str, &[u8]); 6] = [
            ("[Content_Types].xml", types.as_bytes()),
            ("_rels/.rels", root.as_bytes()),
            ("xl/workbook.xml", book.as_bytes()),
            ("xl/_rels/workbook.xml.rels", book_rels.as_bytes()),
            ("xl/worksheets/sheet1.xml", one.as_bytes()),
            ("xl/worksheets/sheet2.xml", two.as_bytes()),
        ];
        bitefoundry_pptx::OpcPackage::create(&parts)
            .unwrap()
            .to_zip_bytes()
            .unwrap()
    }

    #[cfg(feature = "office")]
    #[test]
    fn xlsx_tab_shows_cells_and_switches_sheets() {
        let mut app = app();
        app.open_path(&temp("book.xlsx", &workbook()), None);
        let text = screen(&mut app);
        assert!(text.contains("apple") && text.contains("42"), "{text}");
        assert!(text.contains("[ ] sheet 1/2: Fruit"), "{text}");
        mouse(&mut app, MouseEventKind::ScrollDown, 9, 5);
        for _ in 0..2 {
            assert!(
                screen(&mut app)
                    .lines()
                    .nth(2)
                    .unwrap()
                    .starts_with("   4│")
            );
        }
        mouse(&mut app, MouseEventKind::Down(MouseButton::Left), 21, 5);
        press(&mut app, KeyCode::Up, KeyModifiers::NONE);
        assert!(
            screen(&mut app)
                .lines()
                .nth(2)
                .unwrap()
                .starts_with("   4│")
        );
        press(&mut app, KeyCode::Char(']'), KeyModifiers::NONE);
        let text = screen(&mut app);
        assert!(text.contains("banana") && !text.contains("apple"), "{text}");
        assert!(text.contains("[ ] sheet 2/2: More"), "{text}");
        press(&mut app, KeyCode::Char('r'), KeyModifiers::NONE);
        screen(&mut app);
        assert!(screen(&mut app).contains("banana"));
        press(&mut app, KeyCode::Char('['), KeyModifiers::NONE);
        assert!(screen(&mut app).contains("apple"));
    }

    #[cfg(feature = "office")]
    fn slides(note: &str, single: bool) -> Vec<u8> {
        use bitefoundry_pptx::{
            EditOptions, OpcConfig, PackagePatch, PptxDeck, PptxEdit, TextBody, TextParagraph,
            TextRun,
        };
        let sp = |id: u32, text: &str| {
            format!(
                r#"<p:sp><p:nvSpPr><p:cNvPr id="{id}" name="S{id}"/><p:cNvSpPr/><p:nvPr/></p:nvSpPr><p:spPr/><p:txBody><a:bodyPr/><a:p><a:r><a:t>{text}</a:t></a:r></a:p></p:txBody></p:sp>"#
            )
        };
        let cell = |text: &str| {
            format!(
                r#"<a:tc><a:txBody><a:bodyPr/><a:p><a:r><a:t>{text}</a:t></a:r></a:p></a:txBody></a:tc>"#
            )
        };
        let slide = format!(
            r#"<p:sld xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships" xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main"><p:cSld><p:spTree><p:nvGrpSpPr><p:cNvPr id="1" name=""/><p:cNvGrpSpPr/><p:nvPr/></p:nvGrpSpPr><p:grpSpPr/>{}<p:grpSp><p:nvGrpSpPr><p:cNvPr id="3" name="G"/><p:cNvGrpSpPr/><p:nvPr/></p:nvGrpSpPr><p:grpSpPr/>{}</p:grpSp><p:graphicFrame><p:nvGraphicFramePr><p:cNvPr id="5" name="T"/><p:cNvGraphicFramePr/><p:nvPr/></p:nvGraphicFramePr><p:xfrm><a:off x="0" y="0"/><a:ext cx="200" cy="100"/></p:xfrm><a:graphic><a:graphicData uri="http://schemas.openxmlformats.org/drawingml/2006/table"><a:tbl><a:tblGrid><a:gridCol w="100"/><a:gridCol w="100"/></a:tblGrid><a:tr h="100">{}{}</a:tr></a:tbl></a:graphicData></a:graphic></p:graphicFrame></p:spTree></p:cSld></p:sld>"#,
            sp(2, "Shape text"),
            sp(4, "Grouped text"),
            cell("Cell one"),
            cell("Cell two"),
        );
        let slide = if single {
            let a = slide.find("<p:grpSp>").unwrap();
            let b = slide.find("</p:spTree>").unwrap();
            format!("{}{}", &slide[..a], &slide[b..])
        } else {
            slide
        };
        let deck = PptxDeck::blank().unwrap();
        let mut patch = PackagePatch::default();
        patch.replace("ppt/slides/slide1.xml", slide);
        let bytes = deck.save_patched_to_bytes(&patch).unwrap();
        let deck = PptxDeck::from_bytes(bytes, OpcConfig::default()).unwrap();
        let run = TextRun {
            text: note.into(),
            ..TextRun::default()
        };
        let paragraph = TextParagraph {
            runs: vec![run],
            ..TextParagraph::default()
        };
        let body = TextBody {
            paragraphs: vec![paragraph],
            ..TextBody::default()
        };
        let slide_id = deck.slides()[0].slide_id;
        let edits = [
            PptxEdit::SetNotes { slide_id, body },
            PptxEdit::AddSlide {
                index: 1,
                layout_part: "ppt/slideLayouts/slideLayout1.xml".into(),
            },
        ];
        let (patch, _) = deck.apply_edits(&edits, &EditOptions::default()).unwrap();
        deck.save_patched_to_bytes(&patch).unwrap()
    }

    #[cfg(feature = "office")]
    #[test]
    fn pptx_wraps_before_a_wide_final_grapheme_after_a_workbook() {
        let mut app = app();
        let mut term = ratatui::Terminal::new(TestBackend::new(60, 20)).unwrap();
        app.open_path(&temp("first.xlsx", &workbook()), None);
        term.draw(|frame| view::draw(frame, &mut app, &[], &mut vec![]))
            .unwrap();
        let prev = term.backend().buffer().clone();
        assert_eq!(prev[(59, 4)].symbol(), "0");
        app.open_path(
            &temp(
                "second.pptx",
                &slides("발표자 메모: Q4 실적 하이라이트", true),
            ),
            None,
        );
        term.draw(|frame| view::draw(frame, &mut app, &[], &mut vec![]))
            .unwrap();
        let buf = term.backend().buffer();
        assert_eq!(buf[(59, 4)].symbol(), " ");
        assert_eq!(buf[(30, 5)].symbol(), "트");
        assert_ne!(buf[(0, 5)], prev[(0, 5)]);
    }

    #[cfg(feature = "office")]
    #[test]
    fn pptx_tab_lists_slides_with_their_text_and_notes() {
        let mut app = app();
        app.open_path(&temp("deck.pptx", &slides("Speak slowly", false)), None);
        let text = screen(&mut app);
        for needle in [
            "Shape text",
            "Grouped text",
            "Cell one | Cell two",
            "Notes",
            "Speak slowly",
        ] {
            assert!(text.contains(needle), "{needle}: {text}");
        }
        assert!(text.contains("e open in pptx  slide 1/2"), "{text}");
        assert!(text.lines().any(|line| line.starts_with("2 ")), "{text}");
        press(&mut app, KeyCode::Down, KeyModifiers::NONE);
        let text = screen(&mut app);
        assert!(
            text.contains("slide 2/2")
                && text.lines().nth(1).unwrap().starts_with("1 Shape text")
                && text.matches("Shape text").count() == 1,
            "{text}"
        );
    }

    #[test]
    fn draws_every_kind_and_the_theme_picker() {
        let svg = br#"<svg xmlns="http://www.w3.org/2000/svg" width="40" height="20"><rect width="40" height="20" fill="red"/></svg>"#;
        let files = [
            temp(
                "page.html",
                "<h1>보고서</h1><img src=\"보고서표.png\">".as_bytes(),
            ),
            temp("notes.md", b"# Notes\n\n- item\n"),
            temp("pic.svg", svg),
            temp("data.json", br#"{"b":1,"a":2}"#),
            temp("doc.docx", b"PK\x03\x04\x14\0\0\0\x08\0rest"),
            temp("blob.bin", b"\0\x01\x02\x03\0\0"),
        ];
        let mut app = app();
        for file in &files {
            app.open_path(file, None);
            let text = screen(&mut app);
            assert!(!text.contains('\x1b'), "{text}");
        }
        assert_eq!(app.tabs.len(), files.len());
        app.active = 0;
        let html = screen(&mut app);
        assert!(html.contains("보고서"), "{html}");
        app.active = 3;
        assert!(screen(&mut app).contains("\"b\": 1"));
        app.active = 4;
        let office = screen(&mut app);
        assert!(
            office.contains("open it in the BiteFoundry docx app"),
            "{office}"
        );
        press(&mut app, KeyCode::Char('t'), KeyModifiers::CONTROL);
        assert!(app.picker.is_some());
        screen(&mut app);
        let click = MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 0,
            row: 0,
            modifiers: KeyModifiers::NONE,
        };
        app.handle_event(Event::Mouse(click));
        assert!(app.picker.is_none(), "background click cancels the picker");
        press(&mut app, KeyCode::Char('b'), KeyModifiers::NONE);
        assert!(app.show_tree && app.tree_focus);
        assert!(screen(&mut app).contains("blob.bin"));
    }

    fn mouse(app: &mut App, kind: MouseEventKind, column: u16, row: u16) {
        app.handle_event(Event::Mouse(MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        }));
    }

    /// Screen cell (column, row) where `needle` starts.
    fn find(app: &mut App, needle: &str) -> (u16, u16) {
        let text = screen(app);
        let (row, line) = (text.lines().enumerate())
            .find(|(_, line)| line.contains(needle))
            .unwrap_or_else(|| panic!("{needle} not on screen:\n{text}"));
        let col = line[..line.find(needle).unwrap()].chars().count();
        (col as u16, row as u16)
    }

    fn key_event(code: KeyCode) -> super::Input {
        super::Input::Terminal(Event::Key(code.into()))
    }

    #[test]
    fn both_input_paths_classify_paste_before_shortcuts_and_preserve_the_boundary() {
        use super::Input::Terminal;
        for channel in [true, false] {
            let mut app = app();
            app.open_piped(
                Source::new(None, b"hello".to_vec(), Some(FileKind::Text)),
                None,
            );
            for code in [
                KeyCode::Char('q'),
                KeyCode::Enter,
                KeyCode::Char('x'),
                KeyCode::Left,
                KeyCode::Down,
            ] {
                app.input.0.send(key_event(code)).unwrap();
            }
            let mut out = super::VecDeque::new();
            let read = || super::next_input(channel, &app, Duration::ZERO);
            super::burst(read().unwrap().unwrap(), read, &mut out).unwrap();
            assert_eq!(out.len(), 2);
            let Some(Terminal(paste @ Event::Paste(_))) = out.pop_front() else {
                panic!()
            };
            assert_eq!(paste, Event::Paste("q\nx".into()));
            assert!(
                matches!(out.pop_front(),Some(Terminal(Event::Key(k))) if k.code==KeyCode::Left)
            );
            assert!(
                matches!(read().unwrap(),Some(Terminal(Event::Key(k))) if k.code==KeyCode::Down)
            );
            app.handle_event(paste.clone());
            assert!(!app.quit && app.tabs.len() == 1);
            type_text(&mut app, "/");
            app.handle_event(paste);
            press(&mut app, KeyCode::Char('w'), KeyModifiers::CONTROL);
            press(&mut app, KeyCode::Char('b'), KeyModifiers::ALT);
            press(
                &mut app,
                KeyCode::Char('@'),
                KeyModifiers::CONTROL | KeyModifiers::ALT,
            );
            assert_eq!(app.tabs[0].body.text_view().unwrap().search.query, "qx@");
            press(&mut app, KeyCode::Char('c'), KeyModifiers::CONTROL);
            assert!(!app.quit && !app.tabs[0].body.text_view().unwrap().search.typing);
            press(&mut app, KeyCode::Char('c'), KeyModifiers::CONTROL);
            assert!(app.quit);
        }
        let mut out = super::VecDeque::new();
        super::burst(key_event(KeyCode::Enter), || Ok(None), &mut out).unwrap();
        assert!(matches!(out.pop_front(),Some(Terminal(Event::Key(k))) if k.code==KeyCode::Enter));
    }

    #[test]
    fn common_shortcuts_and_tree_tab_do_not_steal_document_links() {
        let mut app = app();
        for _ in 0..3 {
            app.open_piped(
                Source::new(
                    None,
                    br#"<a href="https://example.org">link</a>"#.to_vec(),
                    Some(FileKind::Html),
                ),
                None,
            );
        }
        for (code, mods, index) in [
            (KeyCode::PageDown, KeyModifiers::CONTROL, 0),
            (KeyCode::PageUp, KeyModifiers::CONTROL, 2),
            (KeyCode::Left, KeyModifiers::ALT, 1),
            (KeyCode::Right, KeyModifiers::ALT, 2),
            (KeyCode::Char('2'), KeyModifiers::ALT, 1),
            (KeyCode::BackTab, KeyModifiers::CONTROL, 0),
            (KeyCode::Tab, KeyModifiers::CONTROL, 1),
        ] {
            press(&mut app, code, mods);
            assert_eq!(app.active, index);
        }
        press(&mut app, KeyCode::Char('b'), KeyModifiers::CONTROL);
        assert!(app.tree_focus && app.show_tree);
        press(&mut app, KeyCode::Tab, KeyModifiers::NONE);
        assert!(!app.tree_focus);
        screen(&mut app);
        press(&mut app, KeyCode::Tab, KeyModifiers::NONE);
        assert!(matches!(&app.tabs[1].body,Body::Html(h) if h.session.focused_control==Some(0)));
        assert!(!app.tree_focus);
        type_text(&mut app, "/abc");
        mouse(&mut app, MouseEventKind::ScrollDown, 1, 4);
        assert!(app.tree_focus && app.html_search.is_none());
        press(&mut app, KeyCode::Char('o'), KeyModifiers::CONTROL);
        assert!(app.tree_focus);
        mouse(&mut app, MouseEventKind::ScrollDown, 3, 0);
        assert_eq!(app.active, 1);
    }

    #[test]
    fn rich_search_and_input_keep_text_while_global_quit_wins() {
        for (kind, body) in [
            (FileKind::Html, "<p>needle needle</p>"),
            (FileKind::Markdown, "# needle needle"),
        ] {
            let mut app = app();
            app.open_piped(
                Source::new(None, body.as_bytes().to_vec(), Some(kind)),
                None,
            );
            let text = screen(&mut app);
            assert!(
                text.contains("/ search") && !text.contains("o open") && !text.contains("✕ Esc"),
                "{text}"
            );
            press(&mut app, KeyCode::Char('f'), KeyModifiers::CONTROL);
            app.handle_event(Event::Paste("needle".into()));
            assert!(screen(&mut app).contains("/needle▏"));
            press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
            let text = screen(&mut app);
            assert!(text.contains("1/2 matches"), "{text}");
            type_text(&mut app, "n");
            assert!(screen(&mut app).contains("2/2 matches"));
            type_text(&mut app, "N");
            assert!(screen(&mut app).contains("1/2 matches"));
            press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
            assert!(screen(&mut app).contains("/ search"));
            type_text(&mut app, "/qx/n");
            assert_eq!(app.html_search.as_deref(), Some("qx/n"));
            press(&mut app, KeyCode::Char('c'), KeyModifiers::CONTROL);
            assert!(!app.quit && app.html_search.is_none());
            type_text(&mut app, "/");
            press(&mut app, KeyCode::Char('q'), KeyModifiers::CONTROL);
            assert!(app.quit);
        }
        let mut app = app();
        app.open_piped(
            Source::new(
                None,
                br#"<input type="text"/>"#.to_vec(),
                Some(FileKind::Html),
            ),
            None,
        );
        screen(&mut app);
        press(&mut app, KeyCode::Tab, KeyModifiers::NONE);
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        type_text(&mut app, "qx/n");
        app.handle_event(Event::Paste("abc".into()));
        assert!(screen(&mut app).contains("qx/nabc"));
        press(&mut app, KeyCode::Char('c'), KeyModifiers::CONTROL);
        assert!(matches!(&app.tabs[0].body,Body::Html(h) if !h.is_editing_input()));
        assert!(!app.quit);
    }

    #[cfg(feature = "html-js")]
    #[test]
    fn script_url_requires_explicit_uppercase_o_on_the_originating_tab() {
        let mut app = app();
        let html = br#"<button onclick="window.open('https://example.org/script')">Visit</button>"#;
        let path = temp("button.html", html);
        app.open_path(&path, None);
        screen(&mut app);
        press(&mut app, KeyCode::Tab, KeyModifiers::NONE);
        let request = |app: &mut App| {
            press(app, KeyCode::Enter, KeyModifiers::NONE);
            let text = screen(app);
            assert!(
                text.contains("O open  Esc dismiss  https://example.org/script"),
                "{text}"
            );
            assert!(app.external_url.is_none());
        };
        request(&mut app);
        type_text(&mut app, "O");
        assert_eq!(
            app.external_url.take().as_deref(),
            Some("https://example.org/script")
        );
        assert!(!screen(&mut app).contains("Esc dismiss"));
        request(&mut app);
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        assert!(!screen(&mut app).contains("Esc dismiss"));
        request(&mut app);
        app.open_piped(
            Source::new(None, b"other".to_vec(), Some(FileKind::Text)),
            None,
        );
        press(&mut app, KeyCode::Char('1'), KeyModifiers::ALT);
        assert!(!screen(&mut app).contains("Esc dismiss"));
        request(&mut app);
        type_text(&mut app, "r");
        assert!(!screen(&mut app).contains("Esc dismiss") && app.external_url.is_none());
    }

    #[test]
    fn modal_isolation_theme_wheel_and_early_quit() {
        let mut app = app();
        app.set_theme_catalog(bitefoundry_theme::discover_themes(&[]), "midnight-dark");
        for _ in 0..2 {
            app.open_piped(
                Source::new(None, b"one\ntwo".to_vec(), Some(FileKind::Text)),
                None,
            );
        }
        screen(&mut app);
        type_text(&mut app, "q");
        mouse(&mut app, MouseEventKind::Down(MouseButton::Left), 2, 0);
        assert!(app.confirm.is_some() && app.active == 1);
        app.handle_event(Event::Paste("y".into()));
        assert!(!app.quit);
        type_text(&mut app, "n");
        assert!(!app.modal());
        press(&mut app, KeyCode::Char('t'), KeyModifiers::CONTROL);
        mouse(&mut app, MouseEventKind::Drag(MouseButton::Left), 9, 8);
        mouse(&mut app, MouseEventKind::Up(MouseButton::Left), 9, 8);
        assert!(app.clipboard.is_none());
        let text = screen(&mut app);
        assert!(text.contains("Apply") && !text.contains("Save"), "{text}");
        let picker = app.picker.as_ref().unwrap();
        let before = picker.selected;
        let kind = if before > 0 {
            MouseEventKind::ScrollUp
        } else {
            MouseEventKind::ScrollDown
        };
        mouse(&mut app, kind, 10, 10);
        let picker = app.picker.as_ref().unwrap();
        assert_ne!(picker.selected, before);
        assert_eq!(
            picker.selected_entry().unwrap().tokens.bg_canvas,
            app.tokens.bg_canvas
        );
        app.handle_event(Event::Paste("qx".into()));
        assert_eq!(app.picker.as_ref().unwrap().query, "qx");
        press(&mut app, KeyCode::Char('c'), KeyModifiers::CONTROL);
        assert!(!app.quit && !app.modal());
        type_text(&mut app, "q");
        press(&mut app, KeyCode::Char('c'), KeyModifiers::CONTROL);
        assert!(!app.quit && !app.modal());
        type_text(&mut app, "q");
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert!(app.quit);
    }

    #[test]
    fn protocol_cycles_once_and_scrollbar_releases_on_up_and_overlay() {
        use bitefoundry_media::{TerminalGraphicsCaps, TerminalImageProtocol as P};
        let mut app = app();
        let caps = TerminalGraphicsCaps {
            protocol: P::Kitty,
            ..Default::default()
        };
        app.set_graphics(caps, false, false);
        app.open_path(&temp("book.pdf", &book_pdf()), None);
        let text = screen(&mut app);
        assert!(!text.contains("Esc/q/v") && !text.contains("✕ Esc"));
        let Body::Visual(v) = &app.tabs[0].body else {
            panic!()
        };
        let button = v.state.last_layout.protocol_button;
        assert!(!button.is_empty(), "{text}");
        type_text(&mut app, "p");
        assert!(matches!(&app.tabs[0].body,Body::Visual(v) if v.state.protocol==P::Halfblock));
        mouse(
            &mut app,
            MouseEventKind::Down(MouseButton::Left),
            button.x,
            button.y,
        );
        let Body::Visual(v) = &mut app.tabs[0].body else {
            panic!()
        };
        assert_eq!(v.state.protocol, P::Kitty);
        let bar = ratatui::layout::Rect::new(65, 3, 1, 10);
        v.state.last_layout.v_scrollbar = bar;
        v.state.last_layout.v_scrollbar_geom =
            Some(bitefoundry_tui_mouse::ScrollbarGeom::new(bar, 100, 10, 0));
        mouse(&mut app, MouseEventKind::Down(MouseButton::Left), 65, 3);
        mouse(&mut app, MouseEventKind::Drag(MouseButton::Left), 65, 8);
        mouse(&mut app, MouseEventKind::Up(MouseButton::Left), 65, 8);
        assert!(
            matches!(&app.tabs[0].body,Body::Visual(v) if v.state.pan_y>0&&!v.state.scrollbar_drag.is_dragging())
        );
        mouse(&mut app, MouseEventKind::Down(MouseButton::Left), 65, 3);
        type_text(&mut app, "O");
        assert!(
            matches!(&app.tabs[0].body,Body::Visual(v) if v.toc.is_some()&&!v.state.scrollbar_drag.is_dragging())
        );
        press(&mut app, KeyCode::Char('c'), KeyModifiers::CONTROL);
        assert!(!app.quit);
        app.set_graphics(Default::default(), false, true);
        screen(&mut app);
        type_text(&mut app, "p");
        assert!(
            matches!(&app.tabs[0].body,Body::Visual(v) if v.state.protocol==P::Halfblock&&v.state.last_layout.protocol_button.is_empty())
        );
    }

    #[test]
    fn fast_selection_syncs_before_release_and_resets_on_reload_resize_and_push() {
        let mut app = app();
        app.open_path(&temp("fast.txt", b"alpha\nbeta\ngamma"), None);
        screen(&mut app);
        let pane = app.hits.text;
        let event = |kind, dx, dy| {
            Event::Mouse(MouseEvent {
                kind,
                column: pane.x + dx,
                row: pane.y + dy,
                modifiers: KeyModifiers::NONE,
            })
        };
        assert!(!app.handle_event(event(MouseEventKind::Moved, 0, 0)));
        let down = event(MouseEventKind::Down(MouseButton::Left), 0, 0);
        let up = event(MouseEventKind::Up(MouseButton::Left), 4, 2);
        assert!(super::needs_coordinates(&app, &down));
        assert!(super::needs_coordinates(
            &app,
            &event(MouseEventKind::ScrollDown, 1, 1)
        ));
        assert!(!super::needs_coordinates(
            &app,
            &Event::Key(KeyCode::Down.into())
        ));
        app.handle_event(down.clone());
        screen(&mut app);
        app.handle_event(event(MouseEventKind::Drag(MouseButton::Left), 3, 1));
        if super::needs_coordinates(&app, &up) {
            screen(&mut app);
        }
        app.handle_event(up);
        assert_eq!(app.selection.selected_text().unwrap(), "alpha\nbeta\ngamma");
        assert!(app.clipboard.take().is_some());
        app.handle_event(down.clone());
        let up = event(MouseEventKind::Up(MouseButton::Left), 4, 2);
        assert!(super::promote_selection(&mut app, &up));
        screen(&mut app);
        app.handle_event(up);
        assert_eq!(app.selection.selected_text().unwrap(), "alpha\nbeta\ngamma");
        assert!(app.clipboard.take().is_some());
        app.next_watch_at = Instant::now();
        let path = app.tabs[0].path.clone().unwrap();
        std::fs::write(path, "updated").unwrap();
        assert!(app.tick());
        assert!(!app.selection.is_active_or_selected());
        app.handle_event(down.clone());
        app.handle_event(Event::Resize(70, 2));
        assert!(!app.selection.is_pending());
        app.handle_event(down);
        app.open_piped(
            Source::new(None, b"next".to_vec(), Some(FileKind::Text)),
            None,
        );
        assert!(!app.selection.is_pending());
    }

    #[test]
    fn markdown_and_html_open_as_rich_text_and_close_like_images() {
        let svg = br#"<svg xmlns="http://www.w3.org/2000/svg" width="4" height="2"/>"#;
        let mut app = app();
        app.open_path(&temp("rich.md", b"# Title\n"), None);
        app.open_path(&temp("rich.html", b"<h1>Hi</h1>"), None);
        app.open_path(&temp("rich.svg", svg), None);
        assert!(
            app.tabs[..2]
                .iter()
                .all(|t| matches!(t.body, Body::Html(_)))
        );
        assert!(matches!(app.tabs[2].body, Body::Visual(_)));
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        type_text(&mut app, "vq");
        assert!(app.confirm.is_some() && !app.quit && app.tabs.len() == 3);
        assert!(screen(&mut app).contains("Quit preview?"));
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        assert!(app.confirm.is_none());
        press(&mut app, KeyCode::Char('w'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        assert_eq!(app.tabs.len(), 2);
        screen(&mut app);
        let close = app.hits.html.close_button;
        assert!(!close.is_empty());
        mouse(
            &mut app,
            MouseEventKind::Down(MouseButton::Left),
            close.x,
            close.y,
        );
        assert_eq!(app.tabs.len(), 1);
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        assert_eq!(app.tabs.len(), 1);
        type_text(&mut app, "x");
        assert!(app.tabs.is_empty());
        assert!(
            app.show_tree && app.tree_focus,
            "the last close opens the tree"
        );
    }

    #[cfg(feature = "html-js")]
    #[test]
    fn arrow_right_reaches_the_page_script() {
        let deck = br#"<div id="s1">Slide One</div><div id="s2" hidden>Slide Two</div>
            <script>
              document.addEventListener('keydown', function (e) {
                if (e.key === 'ArrowRight') {
                  document.getElementById('s1').hidden = true;
                  document.getElementById('s2').hidden = false;
                  e.preventDefault();
                }
              });
            </script>"#;
        let mut app = app();
        app.open_path(&temp("deck.html", deck), None);
        assert!(screen(&mut app).contains("Slide One"));
        press(&mut app, KeyCode::Right, KeyModifiers::NONE);
        let text = screen(&mut app);
        assert!(
            text.contains("Slide Two") && !text.contains("Slide One"),
            "{text}"
        );
    }

    #[test]
    fn html_link_follows_on_release_but_a_drag_selects_and_copies() {
        let page = br#"<p><a href="ftp://example.invalid/x">follow me</a></p>"#;
        let mut app = app();
        app.open_path(&temp("link.html", page), None);
        let focused = |app: &App| match &app.tabs[0].body {
            Body::Html(state) => state.session.focused_control,
            _ => unreachable!(),
        };

        let (x, y) = find(&mut app, "follow");
        mouse(&mut app, MouseEventKind::Down(MouseButton::Left), x, y);
        assert_eq!(focused(&app), None, "nothing activates on press");
        screen(&mut app);
        mouse(&mut app, MouseEventKind::Drag(MouseButton::Left), x + 6, y);
        screen(&mut app);
        mouse(&mut app, MouseEventKind::Up(MouseButton::Left), x + 6, y);
        assert_eq!(focused(&app), None, "a drag never follows the link");
        assert!(app.status.starts_with("copied"), "{}", app.status);
        assert!(app.clipboard.take().unwrap().contains("]52;c;"));

        mouse(&mut app, MouseEventKind::Down(MouseButton::Left), x, y);
        mouse(&mut app, MouseEventKind::Up(MouseButton::Left), x, y);
        assert!(focused(&app).is_some(), "a click follows the link");
    }

    #[test]
    fn html_graphics_keys_are_scoped_to_their_tab_and_reload() {
        use bitefoundry_media::TerminalImageProtocol as P;
        use bitefoundry_tui_preview::PixelLayerPlacement;
        use ratatui::layout::Rect;

        let mut app = app();
        app.open_path(&temp("scoped.html", b"<p>a</p>"), None);
        assert_eq!(app.html_pixel_prefix().as_deref(), Some("t1:g0:"));
        press(&mut app, KeyCode::Char('r'), KeyModifiers::NONE);
        assert_eq!(app.html_pixel_prefix().as_deref(), Some("t1:g1:"));
        let svg = br#"<svg xmlns="http://www.w3.org/2000/svg" width="4" height="2"/>"#;
        app.open_path(&temp("scoped.svg", svg), None);
        assert_eq!(app.html_pixel_prefix(), None);

        let rect = Rect::new(0, 0, 4, 2);
        let html = PixelLayerPlacement::new("html:n1", rect, P::Kitty, Some("PAYLOAD".into()));
        let (desired, deferred) = super::plan_graphics(vec![html], Some("t1:g1:"), 80, 24);
        assert_eq!(desired[0].cache_key, "t1:g1:html:n1");
        assert_eq!(deferred[0].as_deref(), Some("PAYLOAD"));
        let seen = super::active_for_view(&desired, Some("t1:g1:"));
        assert_eq!(seen[0].cache_key, "html:n1");
        assert!(super::active_for_view(&desired, Some("t1:g0:")).is_empty());
        assert!(super::active_for_view(&desired, Some("t2:g1:")).is_empty());

        let image = PixelLayerPlacement::new("preview:2:0", rect, P::Kitty, None);
        let (desired, deferred) = super::plan_graphics(vec![image], None, 80, 24);
        assert_eq!(desired[0].cache_key, "preview:2:0");
        assert_eq!(deferred, [None]);
        assert_eq!(super::active_for_view(&desired, None), desired);
    }

    #[test]
    fn text_view_scrollbar_drag_selection_and_tree_divider() {
        let lines: String = (1..=100).map(|i| format!("line {i}\n")).collect();
        let mut app = app();
        app.open_path(&temp("long.txt", lines.as_bytes()), None);
        screen(&mut app);
        let bar = app.hits.text_scrollbar.expect("100 lines overflow 18 rows");
        mouse(
            &mut app,
            MouseEventKind::Down(MouseButton::Left),
            bar.track.x,
            bar.track.bottom() - 1,
        );
        assert!(
            app.tabs[0].body.text_view().unwrap().top > 0,
            "track click pages down"
        );

        let (x, y) = find(&mut app, "line");
        mouse(&mut app, MouseEventKind::Down(MouseButton::Left), x, y);
        screen(&mut app);
        mouse(&mut app, MouseEventKind::Drag(MouseButton::Left), x + 3, y);
        screen(&mut app);
        mouse(&mut app, MouseEventKind::Up(MouseButton::Left), x + 3, y);
        assert_eq!(app.status, "copied 4 characters");

        press(&mut app, KeyCode::Char('b'), KeyModifiers::NONE);
        screen(&mut app);
        let divider = app.hits.divider;
        mouse(
            &mut app,
            MouseEventKind::Down(MouseButton::Left),
            divider.x,
            5,
        );
        mouse(
            &mut app,
            MouseEventKind::Drag(MouseButton::Left),
            divider.x - 10,
            5,
        );
        mouse(
            &mut app,
            MouseEventKind::Up(MouseButton::Left),
            divider.x - 10,
            5,
        );
        assert_eq!(app.tree_width, 20);
    }

    #[test]
    fn f6_keeps_markdown_and_html_without_pixel_graphics_in_the_rich_view() {
        use bitefoundry_media::{TerminalGraphicsCaps, TerminalImageProtocol};
        let kitty = TerminalGraphicsCaps {
            protocol: TerminalImageProtocol::Kitty,
            ..TerminalGraphicsCaps::default()
        };
        let md = temp("notes.md", b"# Notes\n");
        let html = temp("page.html", b"<h1>Page</h1>");
        for (path, caps, text_mode) in [
            (&md, kitty, false),
            (&html, TerminalGraphicsCaps::default(), false),
            (&html, kitty, true),
        ] {
            let mut app = app();
            app.open_path(path, None);
            app.set_graphics(caps, false, text_mode);
            press(&mut app, KeyCode::F(6), KeyModifiers::NONE);
            assert!(matches!(app.tabs[0].body, Body::Html(_)), "{path:?}");
        }
    }

    #[cfg(feature = "cdp")]
    #[test]
    #[ignore = "requires local Edge/Chrome"]
    fn live_web_completion_divider_reload_and_manual_rich_round_trip() {
        let mut app = App::new(
            &Cli::try_parse_from(["preview", "--mode", "pixel"])
                .unwrap()
                .tui,
        )
        .unwrap();
        let path = temp("live.html", b"<html>one</html>");
        app.open_initial(
            &[path.clone(), temp("second.html", b"<html>two</html>")],
            None,
        );
        assert!(app.jobs.is_empty() && app.active == 0);
        let Body::Html(rich) = &mut app.tabs[0].body else {
            panic!()
        };
        let mode = rich.toggle_mode();
        rich.set_scroll_y(3);
        let complete = |app: &mut App| {
            let super::Input::Ready(req) =
                app.input.1.recv_timeout(Duration::from_secs(30)).unwrap()
            else {
                panic!()
            };
            assert!(app.finish_web(req));
            assert!(app.web_live(), "{}", app.status);
        };
        app.set_graphics(
            bitefoundry_media::TerminalGraphicsCaps {
                protocol: bitefoundry_media::TerminalImageProtocol::Kitty,
                cell_px: (8, 16),
                cell_px_exact: true,
            },
            false,
            false,
        );
        assert_eq!(app.jobs.len(), 1);
        assert!(matches!(app.tabs[0].body, Body::Html(_)));
        complete(&mut app);
        type_text(&mut app, "qx");
        assert!(app.web_live() && !app.quit && app.tabs.len() == 2);
        screen(&mut app);
        mouse(&mut app, MouseEventKind::Down(MouseButton::Left), 2, 3);
        let up = Event::Mouse(MouseEvent {
            kind: MouseEventKind::Up(MouseButton::Left),
            column: 82,
            row: 20,
            modifiers: KeyModifiers::NONE,
        });
        assert!(app.web_captured() && !super::needs_coordinates(&app, &up));
        app.handle_event(up);
        assert!(!app.web_captured());
        mouse(&mut app, MouseEventKind::Down(MouseButton::Left), 2, 3);
        press(&mut app, KeyCode::Char('t'), KeyModifiers::CONTROL);
        app.poll_web();
        assert!(!app.web_captured() && !app.web_live());
        assert!(matches!(&app.tabs[0].body,Body::Web(web,_) if web.paused()));
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        app.poll_web();
        press(&mut app, KeyCode::Char('b'), KeyModifiers::CONTROL);
        assert!(app.tree_focus && app.show_tree);
        press(&mut app, KeyCode::Tab, KeyModifiers::NONE);
        screen(&mut app);
        let x = app.hits.divider.x;
        mouse(&mut app, MouseEventKind::Down(MouseButton::Left), x, 3);
        mouse(&mut app, MouseEventKind::Drag(MouseButton::Left), x - 4, 3);
        assert_eq!(app.tree_width, 30);
        screen(&mut app);
        assert_eq!(app.active_web().unwrap().canvas_rect().x, 30);
        mouse(&mut app, MouseEventKind::Up(MouseButton::Left), x - 4, 3);
        assert_eq!(app.tree_width, 26);
        screen(&mut app);
        assert_eq!(app.active_web().unwrap().canvas_rect().x, 26);
        std::fs::write(&path, b"<html>changed</html>").unwrap();
        press(&mut app, KeyCode::Char('r'), KeyModifiers::CONTROL);
        assert_eq!(app.tabs[0].generation, 0);
        assert!(!app.tick());
        assert_eq!(app.jobs.len(), 1);
        complete(&mut app);
        assert_eq!(app.tabs[0].generation, 1);
        press(&mut app, KeyCode::F(6), KeyModifiers::NONE);
        let Body::Html(rich) = &app.tabs[0].body else {
            panic!()
        };
        assert_eq!(rich.mode(), mode);
        assert_eq!(rich.scroll_y(), 3);
        assert!(rich.raw_html().contains("changed"));
        app.open_piped(
            Source::new(None, b"other".to_vec(), Some(FileKind::Text)),
            None,
        );
        press(&mut app, KeyCode::Char('1'), KeyModifiers::ALT);
        assert!(app.jobs.is_empty() && !app.web_live());
        press(&mut app, KeyCode::PageDown, KeyModifiers::CONTROL);
        assert_eq!(app.active, 1);
        assert_eq!(app.jobs.len(), 1);
        press(&mut app, KeyCode::F(6), KeyModifiers::NONE);
        app.stop_web();
        assert!(app.jobs.is_empty() && !app.web_live());
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn tmux_cleanup_deletes_only_owned_kitty_ids() {
        use bitefoundry_media::*;
        for passthrough in [false, true] {
            let mut ids = KittyImageIds::new(passthrough);
            let geom = CanvasBandGeom {
                origin_col: 0,
                origin_row: 0,
                cols: 1,
                rows: 5,
                px_w: 1,
                cell_h: 1,
            };
            emit_kitty_dirty_bands_with_options(
                &mut Vec::new(),
                &[0; 20],
                &mut vec![],
                geom,
                &mut ids,
            )
            .unwrap();
            let mut out = vec![];
            ids.delete_bands(&mut out).unwrap();
            let text = String::from_utf8(out).unwrap();
            for i in 0..2 {
                assert!(text.contains(&format!("i={}", ids.band_id(i))));
            }
            assert!(!text.contains("d=A") && !text.contains("d=a"));
            assert_eq!(text.contains("tmux;"), passthrough);
            let mut out = vec![];
            ids.delete_bands(&mut out).unwrap();
            assert!(out.is_empty());
        }
    }

    #[test]
    fn kitty_to_sixel_retires_only_owned_slots_once() {
        use bitefoundry_media::*;
        use std::borrow::Cow;
        let mut tracker = PixelLayerTracker::default();
        let mut ids = KittyImageIds::new(false);
        let owned = ids.preview_id(0);
        let mut frame = |key: &str, protocol, payload: &'static str| {
            let mut buf = Vec::new();
            let item = ActivePixelGraphic::new(
                key.to_owned(),
                super::Rect::new(0, 1, 2, 2),
                protocol,
                payload.len(),
            );
            reconcile_and_emit_pixels_with_options(
                &mut tracker,
                &mut buf,
                &[item],
                (80, 20),
                &mut ids,
                |_, _| Ok(()),
                |_, _| Some(Cow::Borrowed(payload)),
            )
            .unwrap();
            String::from_utf8(buf).unwrap()
        };
        assert!(
            frame("a", TerminalImageProtocol::Kitty, "\x1b_Gi=4242;data\x1b\\")
                .contains(&format!("i={owned}"))
        );
        let switched = frame("b", TerminalImageProtocol::Sixel, "data");
        assert_eq!(switched.matches(&format!("i={owned}")).count(), 1);
        assert!(!switched.contains("d=A"));
        assert!(!frame("c", TerminalImageProtocol::Sixel, "new").contains("\x1b_G"));
    }

    #[test]
    fn fixed_viewport_survives_large_and_empty_content_resizes() {
        let mut app = app();
        app.open_piped(
            Source::new(None, b"hello".to_vec(), Some(FileKind::Text)),
            None,
        );
        let mut term = super::fixed_terminal(TestBackend::new(80, 20)).unwrap();
        for (w, h, rows) in [(80, 20, 20), (400, 170, 163), (70, 2, 2), (80, 20, 20)] {
            term.backend_mut().resize(w, h);
            super::resize(&mut term, w, h).unwrap();
            assert_eq!(term.get_frame().area().height, rows);
            let mut pixels = vec![];
            view::draw(&mut term.get_frame(), &mut app, &[], &mut pixels);
            assert_eq!(app.hits.content.height, rows - 2);
            if rows == 2 {
                assert!(app.hits.text.is_empty() && pixels.is_empty());
            }
            let area = term.get_frame().area();
            super::mark_always_update_rects(term.current_buffer_mut(), &[area]);
            super::flush_and_reset_always_update(&mut term, None).unwrap();
            view::draw(&mut term.get_frame(), &mut app, &[], &mut pixels);
            // Clear only the physical test backend. Any spurious second-frame writes now show up.
            super::Backend::clear(term.backend_mut()).unwrap();
            super::flush_and_reset_always_update(&mut term, None).unwrap();
            term.backend()
                .assert_buffer(&ratatui::buffer::Buffer::empty(super::Rect::new(
                    0, 0, w, h,
                )));
        }
    }
}
