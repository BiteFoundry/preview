//! Live HTML (`Body::Web`): a local headless browser's screencast streamed into the content area
//! as dirty pixel bands, with the keyboard and mouse forwarded to the page.

use std::io::Write;
use std::time::{Duration, Instant};

use anyhow::{Result, ensure};
use bitefoundry_media::{
    CanvasBandGeom, KITTY_BAND_ID_BASE, KITTY_BAND_ROWS, SixelScratch, TerminalGraphicsCaps,
    TerminalImageProtocol, compute_dirty_sixel_strips, emit_kitty_dirty_bands,
    emit_sixel_strip_with_scratch, encode_iterm2_rgba, encode_kitty_band_rgba,
    write_tmux_passthrough,
};
use bitefoundry_tui_chrome::normalize_ime_key;
use crossterm::event::{
    KeyCode, KeyEvent, KeyModifiers, MouseButton as Button, MouseEvent, MouseEventKind,
};
use preview_cdp::{
    CdpSession, KeyEventInput, KeyKind, MouseButton, MouseEventInput, MouseKind, NetworkPolicy,
    Viewport,
};
use preview_core::Source;
use ratatui::layout::Rect;

/// Device pixels per CSS pixel, fixed so one terminal pixel is one CSS pixel.
const SCALE: f32 = 1.0;
/// Mouse moves are sent at most this often; the newest one wins.
const MOVE_EVERY: Duration = Duration::from_millis(16);
/// Presses on one cell within this window count as double and triple clicks.
const MULTI_CLICK: Duration = Duration::from_millis(500);

pub struct WebView {
    pub session: CdpSession,
    /// The document, for the rich view (`F6`) and hot reload.
    pub source: Source,
    geom: Option<CanvasBandGeom>,
    /// The newest frame that fits `geom`, and the pixels the terminal shows.
    frame: Vec<u8>,
    prev_rgba: Vec<u8>,
    sixel_scratch: SixelScratch,
    paused: bool,
    mouse: MouseState,
    pending_move: Option<MouseEventInput>,
    last_move: Instant,
    shown_error: Option<String>,
}

impl WebView {
    /// Starts the browser on `source`: a file from its canonical path, stdin as HTML text.
    pub fn open(source: Source, max_bytes: u64) -> Result<Self> {
        let viewport = Viewport {
            width: 1024,
            height: 768,
            scale: SCALE,
        };
        let policy = NetworkPolicy::PublicAndLocal;
        let session = match (&source.path, &source.base_dir) {
            (Some(path), Some(dir)) => {
                CdpSession::open_file(path, dir, max_bytes, viewport, policy)?
            }
            _ => CdpSession::open_html(&source.text(), viewport, policy)?,
        };
        Ok(Self {
            session,
            source,
            geom: None,
            frame: Vec::new(),
            prev_rgba: Vec::new(),
            sixel_scratch: SixelScratch::default(),
            paused: false,
            mouse: MouseState::default(),
            pending_move: None,
            last_move: Instant::now(),
            shown_error: None,
        })
    }

    /// Fits the page to `rect`. A new pixel size resizes the browser and drops the old frame; any
    /// change repaints in full.
    pub fn prepare(&mut self, rect: Rect, caps: &TerminalGraphicsCaps) {
        let geom = band_geom(rect, caps);
        if self.geom == Some(geom) {
            return;
        }
        if self.geom.map(px_size) != Some(px_size(geom)) {
            let (w, h) = px_size(geom);
            // A failed resize shows up in `last_error`; frames of the old size are dropped.
            let css = |px: u32| (px as f32 / SCALE) as u32;
            let _ = self.session.resize(css(w), css(h));
            self.frame.clear();
        }
        (self.geom, self.prev_rgba) = (Some(geom), Vec::new());
    }

    /// Forgets what the terminal shows, so the next draw repaints everything.
    pub fn invalidate(&mut self) {
        self.prev_rgba.clear();
    }

    pub fn paused(&self) -> bool {
        self.paused
    }

    /// Stops the screencast of a hidden page; a resumed page repaints in full.
    pub fn set_paused(&mut self, paused: bool) {
        if self.paused != paused {
            self.paused = paused;
            let _ = self.session.set_paused(paused);
            self.prev_rgba.clear();
        }
    }

    /// Takes the newest frame that fits the canvas. Returns whether one arrived and a browser
    /// error not reported before.
    pub fn poll(&mut self) -> (bool, Option<String>) {
        self.flush_move(false);
        let fresh = match (self.session.take_latest_frame(), self.geom) {
            (Some(frame), Some(geom)) if (frame.width, frame.height) == px_size(geom) => {
                self.frame = frame.rgba;
                true
            }
            _ => false,
        };
        let error = self.session.last_error();
        let error = error.filter(|e| self.shown_error.as_ref() != Some(e));
        if error.is_some() {
            self.shown_error.clone_from(&error);
        }
        (fresh, error)
    }

    /// Writes what changed since the last frame shown. Returns the Kitty band IDs in use.
    pub fn emit(
        &mut self,
        out: &mut impl Write,
        protocol: TerminalImageProtocol,
        passthrough: bool,
    ) -> Result<u32> {
        let Some(geom) = self.geom.filter(|_| !self.frame.is_empty()) else {
            return Ok(0);
        };
        let (cur, prev) = (&self.frame, &mut self.prev_rgba);
        match protocol {
            TerminalImageProtocol::Sixel => {
                for strip in compute_dirty_sixel_strips(cur, prev, geom)? {
                    let scratch = &mut self.sixel_scratch;
                    emit_sixel_strip_with_scratch(
                        out,
                        cur,
                        prev,
                        geom,
                        strip,
                        passthrough,
                        scratch,
                    )?;
                }
            }
            TerminalImageProtocol::Kitty if passthrough => {
                emit_kitty_bands_tmux(out, cur, prev, geom)?
            }
            TerminalImageProtocol::Kitty => {
                emit_kitty_dirty_bands(out, cur, prev, geom)?;
            }
            TerminalImageProtocol::ITerm2 if cur != prev => {
                let (w, h) = px_size(geom);
                let image = encode_iterm2_rgba(cur, w, h, geom.cols, geom.rows)?;
                write!(out, "\x1b[{};{}H", geom.origin_row + 1, geom.origin_col + 1)?;
                write_tmux_passthrough(out, image.as_bytes(), passthrough)?;
                prev.clone_from(cur);
            }
            _ => {}
        }
        Ok(match protocol {
            TerminalImageProtocol::Kitty => u32::from(geom.rows.div_ceil(KITTY_BAND_ROWS)),
            _ => 0,
        })
    }

    pub fn key(&mut self, key: KeyEvent) {
        if let Some(input) = key_input(key) {
            self.flush_move(true);
            let _ = self.session.send_key(&input);
        }
    }

    pub fn paste(&mut self, text: &str) {
        let input = KeyEventInput {
            kind: KeyKind::InsertText,
            key: String::new(),
            code: String::new(),
            text: text.to_owned(),
            windows_virtual_key_code: 0,
            modifiers: 0,
        };
        let _ = self.session.send_key(&input);
    }

    pub fn mouse(&mut self, event: MouseEvent, rect: Rect, cell_px: (u16, u16)) {
        let now = Instant::now();
        let Some(input) = mouse_input(event, rect, cell_px, &mut self.mouse, now) else {
            return;
        };
        if input.kind == MouseKind::Move {
            self.pending_move = Some(input);
            self.flush_move(false);
        } else {
            self.flush_move(true);
            let _ = self.session.send_mouse(&input);
        }
    }

    /// Sends the newest pending move when due (or now, before another event).
    fn flush_move(&mut self, now: bool) {
        if (now || self.last_move.elapsed() >= MOVE_EVERY)
            && let Some(input) = self.pending_move.take()
        {
            let _ = self.session.send_mouse(&input);
            self.last_move = Instant::now();
        }
    }
}

/// The canvas inside `rect`. Sixel without exact cell metrics leaves the last row free so its
/// 6-pixel bands cannot spill onto the status line.
pub fn band_geom(rect: Rect, caps: &TerminalGraphicsCaps) -> CanvasBandGeom {
    let spare = u16::from(caps.protocol == TerminalImageProtocol::Sixel && !caps.cell_px_exact);
    let (cols, rows) = (rect.width.max(1), rect.height.saturating_sub(spare).max(1));
    CanvasBandGeom {
        origin_col: rect.x,
        origin_row: rect.y,
        cols,
        rows,
        px_w: u32::from(cols) * u32::from(caps.cell_px.0),
        cell_h: caps.cell_px.1,
    }
}

fn px_size(geom: CanvasBandGeom) -> (u32, u32) {
    (geom.px_w, u32::from(geom.rows) * u32::from(geom.cell_h))
}

/// Kitty bands through tmux: each placed with its own cursor move and each chunk wrapped on its
/// own. Deletes only by ID elsewhere, never the global `d=A` that would clear other panes.
fn emit_kitty_bands_tmux(
    out: &mut impl Write,
    cur: &[u8],
    prev: &mut Vec<u8>,
    geom: CanvasBandGeom,
) -> Result<()> {
    let (px_w, px_h) = px_size(geom);
    ensure!(
        cur.len() == px_w as usize * px_h as usize * 4,
        "RGBA frame of {} bytes does not match {geom:?}",
        cur.len()
    );
    let row_bytes = cur.len() / usize::from(geom.rows);
    let all = prev.len() != cur.len();
    let starts = (0..geom.rows).step_by(usize::from(KITTY_BAND_ROWS));
    for (band, row0) in starts.enumerate() {
        let rows = KITTY_BAND_ROWS.min(geom.rows - row0);
        let span = usize::from(row0) * row_bytes..usize::from(row0 + rows) * row_bytes;
        if !all && cur[span.clone()] == prev[span.clone()] {
            continue;
        }
        let band_h = u32::from(rows) * u32::from(geom.cell_h);
        let id = KITTY_BAND_ID_BASE + band as u32;
        let image = encode_kitty_band_rgba(&cur[span.clone()], px_w, band_h, geom.cols, rows, id)?;
        write!(
            out,
            "\x1b[{};{}H",
            geom.origin_row + row0 + 1,
            geom.origin_col + 1
        )?;
        for chunk in image.split_inclusive("\x1b\\") {
            write_tmux_passthrough(out, chunk.as_bytes(), true)?;
        }
        if !all {
            prev[span.clone()].copy_from_slice(&cur[span]);
        }
    }
    if all {
        prev.clear();
        prev.extend_from_slice(cur);
    }
    Ok(())
}

/// Keys the viewer keeps while the page has the keyboard.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Chrome {
    RichView,
    Quit,
    CloseTab,
    NextTab,
    PrevTab,
    Tab(usize),
    OpenFiles,
    ToggleFiles,
    Theme,
    Reload,
    Browser,
}

pub fn chrome_key(key: KeyEvent) -> Option<Chrome> {
    let key = normalize_ime_key(key);
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    Some(match key.code {
        KeyCode::F(6) => Chrome::RichView,
        KeyCode::Char('c' | 'q') if ctrl => Chrome::Quit,
        KeyCode::Char('w') if ctrl => Chrome::CloseTab,
        KeyCode::Tab if ctrl => Chrome::NextTab,
        KeyCode::BackTab if ctrl => Chrome::PrevTab,
        KeyCode::Char(d @ '1'..='9') if alt => Chrome::Tab(d as usize - '1' as usize),
        KeyCode::Char('o') if ctrl => Chrome::OpenFiles,
        KeyCode::Char('b') if ctrl => Chrome::ToggleFiles,
        KeyCode::Char('t') if ctrl => Chrome::Theme,
        KeyCode::Char('r') if ctrl => Chrome::Reload,
        KeyCode::Char('o') if alt => Chrome::Browser,
        _ => return None,
    })
}

/// CDP modifier bits: Alt 1, Ctrl 2, Meta 4, Shift 8.
fn cdp_modifiers(m: KeyModifiers) -> u32 {
    [
        (KeyModifiers::ALT, 1),
        (KeyModifiers::CONTROL, 2),
        (KeyModifiers::SUPER | KeyModifiers::META, 4),
        (KeyModifiers::SHIFT, 8),
    ]
    .into_iter()
    .filter(|(flag, _)| m.intersects(*flag))
    .map(|(_, bit)| bit)
    .sum()
}

/// The browser key event for a terminal key: navigation keys with their DOM key, code and Windows
/// virtual key; printable ASCII as a character (with Ctrl/Alt/Meta as a shortcut); other text such
/// as Hangul as committed text.
pub fn key_input(key: KeyEvent) -> Option<KeyEventInput> {
    let mut modifiers = cdp_modifiers(key.modifiers);
    let nav = |name: &str, vk: u32| {
        (
            KeyKind::Nav,
            name.to_owned(),
            name.to_owned(),
            String::new(),
            vk,
        )
    };
    let (kind, name, code, text, vk) = match key.code {
        KeyCode::Char(c) if !c.is_ascii() => (
            KeyKind::InsertText,
            String::new(),
            String::new(),
            c.to_string(),
            0,
        ),
        KeyCode::Char(c) => {
            let upper = c.to_ascii_uppercase();
            let code = match c {
                'a'..='z' | 'A'..='Z' => format!("Key{upper}"),
                '0'..='9' => format!("Digit{c}"),
                ' ' => "Space".into(),
                _ => String::new(),
            };
            let vk = if upper.is_ascii_alphanumeric() || c == ' ' {
                u32::from(upper)
            } else {
                0
            };
            let kind = if modifiers & 7 == 0 {
                KeyKind::Char
            } else {
                KeyKind::Nav
            };
            (kind, c.to_string(), code, c.to_string(), vk)
        }
        KeyCode::Enter => (
            KeyKind::Char,
            "Enter".into(),
            "Enter".into(),
            "\r".into(),
            13,
        ),
        KeyCode::Tab => nav("Tab", 9),
        KeyCode::BackTab => {
            modifiers |= 8;
            nav("Tab", 9)
        }
        KeyCode::Backspace => nav("Backspace", 8),
        KeyCode::Esc => nav("Escape", 27),
        KeyCode::PageUp => nav("PageUp", 33),
        KeyCode::PageDown => nav("PageDown", 34),
        KeyCode::End => nav("End", 35),
        KeyCode::Home => nav("Home", 36),
        KeyCode::Left => nav("ArrowLeft", 37),
        KeyCode::Up => nav("ArrowUp", 38),
        KeyCode::Right => nav("ArrowRight", 39),
        KeyCode::Down => nav("ArrowDown", 40),
        KeyCode::Insert => nav("Insert", 45),
        KeyCode::Delete => nav("Delete", 46),
        KeyCode::F(n @ 1..=12) => nav(&format!("F{n}"), 111 + u32::from(n)),
        _ => return None,
    };
    Some(KeyEventInput {
        kind,
        key: name,
        code,
        text,
        windows_virtual_key_code: vk,
        modifiers,
    })
}

/// Held buttons and the last press, for `buttons` and double/triple-click counts.
#[derive(Default)]
pub struct MouseState {
    buttons: u32,
    last_press: Option<(u16, u16, Instant)>,
    clicks: u32,
}

/// The browser mouse event at the CSS-pixel center of the cell under the pointer; `None`
/// outside `rect`.
pub fn mouse_input(
    event: MouseEvent,
    rect: Rect,
    (cell_w, cell_h): (u16, u16),
    state: &mut MouseState,
    now: Instant,
) -> Option<MouseEventInput> {
    let col = event
        .column
        .checked_sub(rect.x)
        .filter(|c| *c < rect.width)?;
    let row = event.row.checked_sub(rect.y).filter(|r| *r < rect.height)?;
    let css = |cell: u16, size: u16| (f64::from(cell) + 0.5) * f64::from(size) / f64::from(SCALE);
    let button = |b| match b {
        Button::Left => (MouseButton::Left, 1),
        Button::Right => (MouseButton::Right, 2),
        Button::Middle => (MouseButton::Middle, 4),
    };
    let step = 3.0 * f64::from(cell_h) / f64::from(SCALE);
    let kind = match event.kind {
        MouseEventKind::Down(b) => {
            let (b, bit) = button(b);
            state.buttons |= bit;
            let again = (state.last_press).is_some_and(|(c, r, at)| {
                (c, r) == (col, row) && now.duration_since(at) < MULTI_CLICK
            });
            state.clicks = if again { state.clicks % 3 + 1 } else { 1 };
            state.last_press = Some((col, row, now));
            MouseKind::Down(b)
        }
        MouseEventKind::Up(b) => {
            let (b, bit) = button(b);
            state.buttons &= !bit;
            MouseKind::Up(b)
        }
        MouseEventKind::Drag(_) | MouseEventKind::Moved => MouseKind::Move,
        MouseEventKind::ScrollDown => MouseKind::Wheel { dx: 0.0, dy: step },
        MouseEventKind::ScrollUp => MouseKind::Wheel { dx: 0.0, dy: -step },
        MouseEventKind::ScrollRight => MouseKind::Wheel { dx: step, dy: 0.0 },
        MouseEventKind::ScrollLeft => MouseKind::Wheel { dx: -step, dy: 0.0 },
    };
    let pressed = matches!(kind, MouseKind::Down(_) | MouseKind::Up(_));
    Some(MouseEventInput {
        x: css(col, cell_w),
        y: css(row, cell_h),
        kind,
        buttons: state.buttons,
        click_count: if pressed { state.clicks } else { 0 },
        modifiers: cdp_modifiers(event.modifiers),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
        KeyEvent::new(code, modifiers)
    }

    #[test]
    fn keys_map_to_browser_events() {
        let shift_left = key_input(key(KeyCode::Left, KeyModifiers::SHIFT)).unwrap();
        assert_eq!(
            (
                shift_left.kind,
                shift_left.key.as_str(),
                shift_left.code.as_str()
            ),
            (KeyKind::Nav, "ArrowLeft", "ArrowLeft")
        );
        assert_eq!(
            (shift_left.windows_virtual_key_code, shift_left.modifiers),
            (37, 8)
        );

        let a = key_input(key(KeyCode::Char('a'), KeyModifiers::NONE)).unwrap();
        assert_eq!(
            (a.kind, a.key.as_str(), a.code.as_str(), a.text.as_str()),
            (KeyKind::Char, "a", "KeyA", "a")
        );
        assert_eq!(a.windows_virtual_key_code, 65);

        let ctrl_a = key_input(key(KeyCode::Char('a'), KeyModifiers::CONTROL)).unwrap();
        assert_eq!((ctrl_a.kind, ctrl_a.modifiers), (KeyKind::Nav, 2));

        let hangul = key_input(key(KeyCode::Char('한'), KeyModifiers::NONE)).unwrap();
        assert_eq!(
            (hangul.kind, hangul.text.as_str()),
            (KeyKind::InsertText, "한")
        );

        let enter = key_input(key(KeyCode::Enter, KeyModifiers::NONE)).unwrap();
        assert_eq!((enter.kind, enter.text.as_str()), (KeyKind::Char, "\r"));
        let back_tab = key_input(key(KeyCode::BackTab, KeyModifiers::NONE)).unwrap();
        assert_eq!((back_tab.key.as_str(), back_tab.modifiers), ("Tab", 8));
    }

    #[test]
    fn viewer_keys_stay_with_the_viewer_and_page_keys_go_to_the_page() {
        let none = KeyModifiers::NONE;
        for (k, m, action) in [
            (KeyCode::F(6), none, Chrome::RichView),
            (KeyCode::Char('q'), KeyModifiers::CONTROL, Chrome::Quit),
            (KeyCode::Char('c'), KeyModifiers::CONTROL, Chrome::Quit),
            (KeyCode::Char('w'), KeyModifiers::CONTROL, Chrome::CloseTab),
            (KeyCode::Char('2'), KeyModifiers::ALT, Chrome::Tab(1)),
            (
                KeyCode::Char('b'),
                KeyModifiers::CONTROL,
                Chrome::ToggleFiles,
            ),
            (KeyCode::Char('r'), KeyModifiers::CONTROL, Chrome::Reload),
            (KeyCode::Char('o'), KeyModifiers::ALT, Chrome::Browser),
            // Korean IME layout: Alt+ㅐ is Alt+O.
            (KeyCode::Char('ㅐ'), KeyModifiers::ALT, Chrome::Browser),
        ] {
            assert_eq!(chrome_key(key(k, m)), Some(action), "{k:?} {m:?}");
        }
        for k in ['q', 'b', 'r', 'o', 'ㅂ']
            .map(KeyCode::Char)
            .into_iter()
            .chain([KeyCode::Tab])
        {
            assert_eq!(chrome_key(key(k, none)), None, "{k:?}");
            assert!(key_input(key(k, none)).is_some(), "{k:?}");
        }
    }

    #[test]
    fn mouse_maps_cells_to_css_pixel_centers_and_counts_clicks() {
        let rect = Rect::new(10, 2, 40, 20);
        let mut state = MouseState::default();
        let at = |kind, column, row| MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        };
        let t0 = Instant::now();
        let down = at(MouseEventKind::Down(Button::Left), 12, 3);
        let first = mouse_input(down, rect, (8, 16), &mut state, t0).unwrap();
        assert_eq!(
            (first.x, first.y, first.buttons, first.click_count),
            (20.0, 24.0, 1, 1)
        );
        let up = at(MouseEventKind::Up(Button::Left), 12, 3);
        assert_eq!(
            mouse_input(up, rect, (8, 16), &mut state, t0)
                .unwrap()
                .buttons,
            0
        );
        let soon = t0 + Duration::from_millis(100);
        let second = mouse_input(down, rect, (8, 16), &mut state, soon).unwrap();
        assert_eq!(second.click_count, 2);
        let wheel = at(MouseEventKind::ScrollDown, 12, 3);
        let wheel = mouse_input(wheel, rect, (8, 16), &mut state, soon).unwrap();
        assert_eq!(wheel.kind, MouseKind::Wheel { dx: 0.0, dy: 48.0 });
        assert!(
            mouse_input(
                at(MouseEventKind::Moved, 9, 3),
                rect,
                (8, 16),
                &mut state,
                soon
            )
            .is_none()
        );
    }

    #[test]
    fn canvas_fills_the_content_area_except_the_last_row_for_inexact_sixel() {
        let rect = Rect::new(31, 1, 49, 22);
        let caps = |protocol, cell_px_exact| TerminalGraphicsCaps {
            protocol,
            cell_px: (9, 18),
            cell_px_exact,
        };
        let sixel = band_geom(rect, &caps(TerminalImageProtocol::Sixel, false));
        assert_eq!(
            (sixel.origin_col, sixel.origin_row, sixel.cols, sixel.rows),
            (31, 1, 49, 21)
        );
        assert_eq!((sixel.px_w, px_size(sixel).1), (49 * 9, 21 * 18));
        assert_eq!(
            band_geom(rect, &caps(TerminalImageProtocol::Sixel, true)).rows,
            22
        );
        assert_eq!(
            band_geom(rect, &caps(TerminalImageProtocol::Kitty, false)).rows,
            22
        );
    }

    #[test]
    fn tmux_kitty_bands_resend_only_changed_bands_and_never_delete_globally() {
        let geom = CanvasBandGeom {
            origin_col: 0,
            origin_row: 1,
            cols: 2,
            rows: 5,
            px_w: 4,
            cell_h: 2,
        };
        let mut frame = vec![255u8; 4 * 10 * 4];
        let (mut prev, mut out) = (Vec::new(), Vec::new());
        emit_kitty_bands_tmux(&mut out, &frame, &mut prev, geom).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(
            text.contains("i=4300") && text.contains("i=4301"),
            "{text:?}"
        );
        assert!(
            text.contains("\x1bPtmux;") && !text.contains("d=A"),
            "{text:?}"
        );

        let mut out = Vec::new();
        emit_kitty_bands_tmux(&mut out, &frame, &mut prev, geom).unwrap();
        assert!(out.is_empty());
        frame[4 * 9 * 4] = 0; // the last pixel row, in the second band
        emit_kitty_bands_tmux(&mut out, &frame, &mut prev, geom).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(
            text.contains("i=4301") && !text.contains("i=4300"),
            "{text:?}"
        );
        assert_eq!(prev, frame);
    }

    #[test]
    #[ignore = "requires local Edge/Chrome"]
    fn live_page_streams_bands_that_fit_the_canvas() {
        let dir = std::env::temp_dir().join(format!("preview-web-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("live.html");
        std::fs::write(
            &path,
            "<body style='margin:0;background:#0a64c8'>live</body>",
        )
        .unwrap();
        let path = std::fs::canonicalize(&path).unwrap();
        let source = Source::new(None, Vec::new(), Some(preview_core::FileKind::Html))
            .with_base_dir(path.parent().unwrap().to_path_buf())
            .with_path(path);
        let mut web = WebView::open(source, 1 << 20).unwrap();
        let caps = TerminalGraphicsCaps {
            protocol: TerminalImageProtocol::Kitty,
            cell_px: (8, 16),
            cell_px_exact: true,
        };
        web.prepare(Rect::new(0, 1, 40, 12), &caps);
        let deadline = Instant::now() + Duration::from_secs(15);
        while !web.poll().0 {
            let error = web.session.last_error();
            assert!(Instant::now() < deadline, "no 320x192 frame: {error:?}");
            std::thread::sleep(Duration::from_millis(20));
        }
        let mut out = Vec::new();
        assert_eq!(
            web.emit(&mut out, TerminalImageProtocol::Kitty, false)
                .unwrap(),
            3
        );
        let kitty = String::from_utf8(out).unwrap();
        assert!(kitty.contains("i=4300") && kitty.contains("i=4302"));
        let mut again = Vec::new();
        web.emit(&mut again, TerminalImageProtocol::Kitty, false)
            .unwrap();
        assert!(again.is_empty(), "an unchanged frame is not sent again");
        web.invalidate();
        let mut sixel = Vec::new();
        web.emit(&mut sixel, TerminalImageProtocol::Sixel, false)
            .unwrap();
        assert!(sixel.windows(2).any(|w| w == b"\x1bP"));
        drop(web);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
