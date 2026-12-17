//! Interactive viewer: tabs, directory browser, hot reload and terminal graphics.

mod app;
mod view;
mod worker;

use std::borrow::Cow;
use std::io::{self, BufWriter, IsTerminal, Stdout, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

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
    register_panic_cleanup, run_with_suspended_tui,
};
use crossterm::event;
use preview_core::office;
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
    let mut guard = TerminalGuard::enter_with_options(TerminalOptions {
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
            event_loop(&mut terminal, &mut app, &mut guard)
        });
    let _ = kitty_cleanup(&mut io::stdout());
    drop(guard);
    result
}

fn event_loop(terminal: &mut Term, app: &mut App, guard: &mut TerminalGuard) -> Result<()> {
    let mut tracker = PixelLayerTracker::default();
    let mut dirty = true;
    while !app.quit {
        if dirty {
            draw(terminal, app, &mut tracker)?;
        }
        let mut timeout = app.next_watch_at.saturating_duration_since(Instant::now());
        if app.rendering() {
            timeout = timeout.min(Duration::from_millis(20));
        }
        dirty = if event::poll(timeout)? {
            app.handle_event(event::read()?);
            true
        } else {
            app.tick()
        };
        dirty |= app.poll_renders();
        if let Some((name, bin, file)) = app.handoff.take() {
            let _ = kitty_cleanup(&mut io::stdout());
            let status = run_with_suspended_tui(terminal, guard, None, || {
                office::app_command(&bin, &file).status()
            });
            tracker = PixelLayerTracker::default();
            app.handed_off(name, status);
            dirty = true;
        }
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
    use std::time::{Duration, Instant};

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

    #[cfg(feature = "pixel-html")]
    fn draw_sized(
        app: &mut App,
        width: u16,
        height: u16,
    ) -> (String, Vec<bitefoundry_tui_preview::PixelLayerPlacement>) {
        let mut terminal = ratatui::Terminal::new(TestBackend::new(width, height)).unwrap();
        let mut placements = Vec::new();
        terminal
            .draw(|frame| view::draw(frame, app, &[], &mut placements))
            .unwrap();
        let mut out = String::new();
        for (i, cell) in terminal.backend().buffer().content().iter().enumerate() {
            if i > 0 && i % usize::from(width) == 0 {
                out.push('\n');
            }
            out.push_str(cell.symbol());
        }
        (out, placements)
    }

    #[cfg(feature = "pixel-html")]
    #[test]
    fn html_tab_switches_on_set_graphics_toggles_f6_raw_reloads_and_respects_viewports() {
        use bitefoundry_media::pixel_layer::parse_pixel_key;
        use bitefoundry_media::{TerminalGraphicsCaps, TerminalImageProtocol as P};
        use bitefoundry_tui_preview::HtmlPreviewMode;

        let path = temp(
            "report.html",
            b"<body style=\"margin:0\"><div style=\"height:2400px\">hello</div></body>",
        );
        let mut app = app();
        app.open_path(&path, None);
        let other = temp("other.txt", b"x\n");
        app.open_path(&other, None);
        app.active = 0;
        let orig_path = app.tabs[0].path.clone();

        let kitty = TerminalGraphicsCaps {
            protocol: P::Kitty,
            cell_px: (10, 20),
            cell_px_exact: true,
        };
        app.set_graphics(kitty, false, false);
        assert_eq!((app.active, app.tabs[0].path.clone()), (0, orig_path));
        let orig_id = match &app.tabs[0].body {
            Body::Visual(v) => v.id,
            _ => panic!("expected pixel visual body after set_graphics(Kitty)"),
        };

        let wait = |app: &mut App, w: u16, h: u16| {
            let deadline = Instant::now() + Duration::from_secs(20);
            loop {
                let (_, pl) = draw_sized(app, w, h);
                if !app.rendering() {
                    return pl;
                }
                assert!(Instant::now() < deadline, "html render timed out");
                app.poll_renders();
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        let _ = wait(&mut app, 78, 24);
        // Protocol viewport / crop checks (including Sixel 74x19 inner and narrow 16x8, 5x6, 3x2).
        for (proto, exact, w, h) in [
            (P::Kitty, true, 78, 24),
            (P::ITerm2, true, 78, 24),
            (P::Sixel, true, 78, 24),
            (P::Sixel, false, 78, 24),
            (P::Halfblock, true, 78, 24),
            (P::Kitty, true, 16, 10),
        ] {
            app.set_graphics(
                TerminalGraphicsCaps {
                    protocol: proto,
                    cell_px: (10, 20),
                    cell_px_exact: exact,
                },
                false,
                false,
            );
            if let Body::Visual(v) = &mut app.tabs[0].body {
                v.state.protocol = proto;
            }
            if matches!(app.tabs[0].body, Body::Html(_)) {
                press(&mut app, KeyCode::F(6), KeyModifiers::NONE);
            }
            let pl = wait(&mut app, w, h);
            let Body::Visual(v) = &app.tabs[0].body else {
                panic!("visual")
            };
            assert_eq!(
                v.state.last_layout.max_pan_x, 0,
                "{proto:?} {exact} {w}x{h}"
            );
            assert_eq!(
                v.state.last_layout.max_pan_y, 0,
                "{proto:?} {exact} {w}x{h}"
            );
            if proto.is_pixel() {
                for p in &pl {
                    assert!(parse_pixel_key(&p.cache_key).crop.is_none(), "{p:?}");
                }
            } else {
                assert!(pl.is_empty());
                if let Some((_, r)) = &v.rendered {
                    assert!(r.cols <= w && r.lines.len() <= usize::from(h));
                }
            }
        }

        // Shrink to tiny 5x8 (content 5x6 -> inner 3x3 -> html_viewport None) and 3x4, then restore.
        app.set_graphics(kitty, false, false);
        let pl_tiny = wait(&mut app, 5, 8);
        assert!(pl_tiny.is_empty());
        let pl_min = wait(&mut app, 3, 4);
        assert!(pl_min.is_empty());
        let pl_restored = wait(&mut app, 78, 24);
        assert!(!pl_restored.is_empty());

        // Scroll, then hot reload to shorter content and verify clamp & override persistence.
        press(&mut app, KeyCode::Char('G'), KeyModifiers::SHIFT);
        let _ = wait(&mut app, 78, 24);
        std::fs::write(&path, b"<body style=\"margin:0\"><p>short</p></body>").unwrap();
        app.next_watch_at = Instant::now();
        press(&mut app, KeyCode::Char('r'), KeyModifiers::NONE);
        let _ = wait(&mut app, 78, 24);
        if let Body::Visual(v) = &app.tabs[0].body {
            assert_eq!(v.html.unwrap().scroll_y, 0);
        } else {
            panic!("expected pixel body preserved on reload");
        }

        // Ctrl+T theme picker preview and cancel restores background and clears placements while open.
        let orig_bg = app.preview_bg();
        press(&mut app, KeyCode::Char('t'), KeyModifiers::CONTROL);
        let (_, pl_picker) = draw_sized(&mut app, 78, 24);
        assert!(pl_picker.is_empty());
        press(&mut app, KeyCode::Down, KeyModifiers::NONE);
        let _ = draw_sized(&mut app, 78, 24);
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        assert_eq!(app.preview_bg(), orig_bg);

        // `m` switches directly to raw mode; `F6` switches back preserving id.
        press(&mut app, KeyCode::Char('m'), KeyModifiers::NONE);
        match &app.tabs[0].body {
            Body::Html(h) => assert_eq!(h.state.mode(), HtmlPreviewMode::Raw),
            _ => panic!("expected Html body"),
        }
        press(&mut app, KeyCode::F(6), KeyModifiers::NONE);
        match &app.tabs[0].body {
            Body::Visual(v) => assert!(v.id >= orig_id),
            _ => panic!("expected Visual body"),
        }

        // `--text-ui` keeps Halfblock on mouse clicks.
        app.set_graphics(TerminalGraphicsCaps::default(), false, true);
        let _ = wait(&mut app, 78, 24);
        let proto_btn = match &app.tabs[0].body {
            Body::Visual(v) => v.state.last_layout.protocol_button,
            _ => panic!("visual"),
        };
        if proto_btn.width > 0 && proto_btn.height > 0 {
            app.handle_event(Event::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: proto_btn.x,
                row: proto_btn.y,
                modifiers: KeyModifiers::NONE,
            }));
        }
        if let Body::Visual(v) = &app.tabs[0].body {
            assert_eq!(v.state.protocol, P::Halfblock);
        }
    }
}
