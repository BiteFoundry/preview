//! Interactive viewer: tabs, directory browser, hot reload and terminal graphics.

mod app;
mod view;

use std::borrow::Cow;
use std::io::{self, BufWriter, IsTerminal, Stdout, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use anyhow::Result;
use bitefoundry_media::pixel_layer::{
    PixelLayerTracker, clamp_pixel_rect_above_status, cleanup_kitty_graphics_with_passthrough,
    delete_kitty_image_with_passthrough, flush_kitty_cleanup_if_used, mark_always_update_rects,
    parse_pixel_key, reconcile_and_emit_pixels, was_global_kitty_used,
};
use bitefoundry_media::{
    ActivePixelGraphic, KITTY_PREVIEW_IMAGE_ID, TerminalGraphicsCaps,
    probe_terminal_graphics_caps_with_passthrough, write_tmux_passthrough,
};
use bitefoundry_tui_chrome::{
    SafeCursorBackend, TerminalGuard, TerminalOptions, install_panic_hook, open_resilient_terminal,
    register_panic_cleanup,
};
use crossterm::event;
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;

use crate::cli::{Mode, TuiArgs};
use app::App;

type Term = Terminal<SafeCursorBackend<CrosstermBackend<BufWriter<Stdout>>>>;

/// Set once graphics are probed so the panic hook can clean up through tmux.
static PASSTHROUGH: AtomicBool = AtomicBool::new(false);

pub fn run(args: TuiArgs) -> Result<()> {
    let text_mode = args.text_ui || args.mode == Mode::Text;
    let mut app = App::new(&args)?;
    if args.paths.is_empty() {
        if io::stdin().is_terminal() {
            app.open_path(Path::new("."), None);
        } else {
            app.open_stdin(&args.source)?;
        }
    } else {
        for path in &args.paths {
            app.open_path(path, args.source.kind);
        }
    }

    install_panic_hook();
    register_panic_cleanup(panic_cleanup);
    let guard = TerminalGuard::enter_with_options(TerminalOptions {
        keyboard_enhancement: true,
        ..TerminalOptions::default()
    })?;
    let (caps, passthrough) = if text_mode {
        (TerminalGraphicsCaps::default(), false)
    } else {
        probe_terminal_graphics_caps_with_passthrough(args.protocol.preference())
    };
    PASSTHROUGH.store(passthrough, Ordering::Relaxed);
    app.set_graphics(caps, passthrough, text_mode);

    let result = open_resilient_terminal(BufWriter::new(io::stdout()))
        .map_err(anyhow::Error::from)
        .and_then(|mut terminal| {
            terminal.hide_cursor()?;
            terminal.clear()?;
            event_loop(&mut terminal, &mut app)
        });
    let _ = kitty_cleanup(&mut io::stdout());
    drop(guard);
    result
}

fn event_loop(terminal: &mut Term, app: &mut App) -> Result<()> {
    let mut tracker = PixelLayerTracker::default();
    let mut dirty = true;
    while !app.quit {
        if dirty {
            draw(terminal, app, &mut tracker)?;
        }
        let timeout = app.next_watch_at.saturating_duration_since(Instant::now());
        dirty = if event::poll(timeout)? {
            app.handle_event(event::read()?);
            true
        } else {
            app.tick()
        };
    }
    Ok(())
}

/// Draws one frame, then erases and emits terminal pixel graphics around the cell flush.
fn draw(terminal: &mut Term, app: &mut App, tracker: &mut PixelLayerTracker) -> Result<()> {
    terminal.autoresize()?;
    let size = terminal.size()?;
    let mut placements = Vec::new();
    view::draw(
        &mut terminal.get_frame(),
        app,
        tracker.active_placements(),
        &mut placements,
    );
    let desired: Vec<ActivePixelGraphic> = placements
        .iter()
        .filter_map(|p| {
            let rect = clamp_pixel_rect_above_status(p.rect, size.width, size.height)?;
            Some(ActivePixelGraphic::new(
                p.cache_key.clone(),
                rect,
                p.protocol,
                0,
            ))
        })
        .collect();
    let passthrough = app.passthrough;
    let rendered = app.rendered_image();
    reconcile_and_emit_pixels(
        tracker,
        &mut io::stdout(),
        &desired,
        (size.width, size.height),
        |out, plan| {
            out.flush()?;
            if passthrough && (plan.delete_kitty || plan.emit_desired) {
                delete_kitty_image_with_passthrough(out, KITTY_PREVIEW_IMAGE_ID, true)?;
            }
            if plan.erase_and_redraw {
                mark_always_update_rects(terminal.current_buffer_mut(), &plan.erase_rects);
            }
            terminal.apply_buffer_with_cursor(None)?;
            Ok(())
        },
        |_, graphic| {
            let (key, image) = rendered?;
            let parsed = parse_pixel_key(&graphic.cache_key);
            if parsed.base_key != key || !image.protocol.is_pixel() {
                return None;
            }
            let full = || image.pixel_payload.as_deref().map(Cow::Borrowed);
            let payload = match parsed.crop {
                Some((x, y, w, h)) => image
                    .viewport_pixel_payload_cow(x, y, w, h)
                    .map(|(payload, _, _)| payload)
                    .or_else(|| (image.cols <= w && image.rows <= h).then(full).flatten())?,
                None => full()?,
            };
            if !passthrough {
                return Some(payload);
            }
            let mut wrapped = Vec::with_capacity(payload.len() + 16);
            write_tmux_passthrough(&mut wrapped, payload.as_bytes(), true).ok()?;
            String::from_utf8(wrapped).ok().map(Cow::Owned)
        },
    )?;
    Ok(())
}

/// Removes Kitty images this process placed; in tmux only our own image ID is deleted.
fn kitty_cleanup(out: &mut impl Write) -> io::Result<()> {
    if !PASSTHROUGH.load(Ordering::Relaxed) {
        return flush_kitty_cleanup_if_used(out, false).map(drop);
    }
    if was_global_kitty_used() {
        delete_kitty_image_with_passthrough(out, KITTY_PREVIEW_IMAGE_ID, true)?;
    }
    cleanup_kitty_graphics_with_passthrough(out, true)
}

fn panic_cleanup() {
    let _ = kitty_cleanup(&mut io::stdout());
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::time::Instant;

    use clap::Parser as _;
    use crossterm::event::{
        Event, KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
    };
    use ratatui::backend::TestBackend;
    use unicode_width::UnicodeWidthStr as _;

    use super::app::{App, Body};
    use super::view;
    use crate::cli::Cli;

    fn app() -> App {
        App::new(&Cli::try_parse_from(["preview"]).unwrap().tui).unwrap()
    }

    fn temp(name: &str, bytes: &[u8]) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("preview-tui-{}-{name}", std::process::id()));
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
        assert!(screen(&mut app).contains("Office document"));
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
}
