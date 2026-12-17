//! Read-only Office Open XML views (feature `office`): a tab keeps the parsed document and its
//! view state, and the borrowing widget is built again on every draw.

use std::sync::Arc;

use bitefoundry_docx::tui::{DocViewState, DocViewer};
use bitefoundry_docx::{DocxDocument, OpcConfig};
use bitefoundry_pptx::tui::SlideDeckOutline;
use bitefoundry_pptx::{GraphicFrameKind, PptxDeck, ShapeKind, ShapeNode, TextBody, TextRun};
use bitefoundry_runtime::safe_text::sanitize_terminal_text;
use bitefoundry_theme::ThemeTokens;
use bitefoundry_tui_mouse::PaneDividerDrag;
use bitefoundry_xlsx::tui::{GridState, SpreadsheetGrid};
use bitefoundry_xlsx::{SheetGridData, XlsxWorkbook};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::Frame;
use ratatui::layout::{Position, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::Line;
use ratatui::widgets::{Paragraph, Wrap};

use super::view::message;

pub enum OfficeView {
    Docx(Box<Docx>),
    Xlsx(Box<Xlsx>),
    Pptx(Box<Pptx>),
}

pub struct Docx {
    doc: DocxDocument,
    state: DocViewState,
    /// The query being typed after `/`.
    search: Option<String>,
    /// Jump to the first match once the next draw has found the matches.
    jump: bool,
}

pub struct Xlsx {
    wb: XlsxWorkbook,
    sheet_idx: usize,
    /// The active sheet only, or why it cannot be shown.
    grid: Result<SheetGridData, String>,
    state: GridState,
}

pub struct Pptx {
    deck: PptxDeck,
    selected: usize,
    top: usize,
    slide_text: String,
    notes_text: String,
    scroll: u16,
    outline_width: u16,
    divider: PaneDividerDrag,
    /// The view's area on the last draw, for the mouse.
    area: Rect,
}

impl OfficeView {
    /// Parses a document for the view of its `app` (`docx`, `xlsx` or `pptx`).
    pub fn open(app: &str, bytes: Arc<Vec<u8>>) -> Result<Self, String> {
        let (bytes, config) = (Arc::unwrap_or_clone(bytes), OpcConfig::default());
        Ok(match app {
            "docx" => Self::Docx(Box::new(Docx {
                doc: DocxDocument::from_bytes(bytes, config).map_err(|e| format!("{e:#}"))?,
                state: DocViewState::new(),
                search: None,
                jump: false,
            })),
            "xlsx" => {
                let wb = XlsxWorkbook::from_bytes(bytes, config).map_err(|e| format!("{e:#}"))?;
                let mut view = Xlsx {
                    wb,
                    sheet_idx: 0,
                    grid: Err(String::new()),
                    state: GridState::new(),
                };
                view.load(0);
                Self::Xlsx(Box::new(view))
            }
            _ => {
                let deck = PptxDeck::from_bytes(bytes, config).map_err(|e| format!("{e:#}"))?;
                let mut view = Pptx {
                    deck,
                    selected: 0,
                    top: 0,
                    slide_text: String::new(),
                    notes_text: String::new(),
                    scroll: 0,
                    outline_width: 28,
                    divider: PaneDividerDrag::new(),
                    area: Rect::ZERO,
                };
                view.select(0);
                Self::Pptx(Box::new(view))
            }
        })
    }

    /// The DOCX search query being typed; it takes every key.
    pub fn typing(&self) -> Option<&str> {
        match self {
            Self::Docx(d) => d.search.as_deref(),
            _ => None,
        }
    }

    /// Status-line hints for the view.
    pub fn hints(&self) -> String {
        match self {
            Self::Docx(d) => {
                let (query, s) = (&d.state.search_query, &d.state);
                match s.active_match {
                    _ if query.is_empty() => "/ search".into(),
                    _ if s.total_matches == 0 => format!("/{query}: no matches"),
                    active => format!(
                        "/{query}: {}/{}  n/N next/prev",
                        active.map_or(0, |i| i + 1),
                        s.total_matches
                    ),
                }
            }
            Self::Xlsx(x) => {
                let names = x.wb.sheet_names();
                let name = names.get(x.sheet_idx).copied().unwrap_or("");
                format!("[ ] sheet {}/{}: {name}", x.sheet_idx + 1, names.len())
            }
            Self::Pptx(p) => format!(
                "slide {}/{}  Shift+↑↓ text",
                (p.selected + 1).min(p.deck.slides().len()),
                p.deck.slides().len()
            ),
        }
    }

    pub fn key(&mut self, key: KeyEvent) {
        match self {
            Self::Docx(d) => d.key(key),
            Self::Xlsx(x) => x.key(key),
            Self::Pptx(p) => p.key(key),
        }
    }

    /// A wheel turn of `scroll` rows (negative: up), or a left press when `scroll` is 0.
    pub fn mouse(&mut self, pos: Position, scroll: isize) {
        match self {
            Self::Docx(d) if scroll < 0 => d.state.scroll_up(scroll.unsigned_abs()),
            Self::Docx(d) => d.state.scroll_down(scroll.unsigned_abs()),
            Self::Xlsx(x) => x.move_by(scroll as i32, 0),
            Self::Pptx(p) => p.mouse(pos, scroll),
        }
    }

    /// Moves the slide outline's edge while it is dragged.
    pub fn drag(&mut self, x: u16) {
        if let Self::Pptx(p) = self
            && let Some(width) = p.divider.update(x, 12, p.area.width / 2)
        {
            p.outline_width = width;
        }
    }

    pub fn release(&mut self) {
        if let Self::Pptx(p) = self {
            p.divider.end();
        }
    }

    pub fn draw(&mut self, frame: &mut Frame, area: Rect, t: &ThemeTokens) {
        match self {
            Self::Docx(d) => {
                frame.render_stateful_widget(
                    DocViewer::from_document(&d.doc, t),
                    area,
                    &mut d.state,
                );
                // The matches of a new query are known only after a draw.
                if std::mem::take(&mut d.jump) && d.state.jump_to_next_match() {
                    let viewer = DocViewer::from_document(&d.doc, t);
                    frame.render_stateful_widget(viewer, area, &mut d.state);
                }
            }
            Self::Xlsx(x) => match &x.grid {
                Ok(grid) => {
                    frame.render_stateful_widget(SpreadsheetGrid::new(grid, t), area, &mut x.state)
                }
                Err(text) => message(frame, area, text, t),
            },
            Self::Pptx(p) => p.draw(frame, area, t),
        }
    }
}

impl Docx {
    fn key(&mut self, key: KeyEvent) {
        if let Some(query) = &mut self.search {
            match key.code {
                KeyCode::Char(c) => query.push(c),
                KeyCode::Backspace => {
                    query.pop();
                }
                KeyCode::Enter => {
                    let query = std::mem::take(query);
                    self.search = None;
                    self.state.set_search_query(query);
                    self.jump = true;
                }
                KeyCode::Esc => {
                    self.search = None;
                    self.state.set_search_query("");
                }
                _ => {}
            }
            return;
        }
        let s = &mut self.state;
        match key.code {
            KeyCode::Down | KeyCode::Char('j') => s.scroll_down(1),
            KeyCode::Up | KeyCode::Char('k') => s.scroll_up(1),
            KeyCode::PageDown => s.page_down(),
            KeyCode::PageUp => s.page_up(),
            KeyCode::Home => s.scroll = 0,
            // The next draw clamps it to the last page.
            KeyCode::End => s.scroll = s.total_lines,
            KeyCode::Char('/') => self.search = Some(String::new()),
            KeyCode::Char('n') => {
                s.jump_to_next_match();
            }
            KeyCode::Char('N') => {
                s.jump_to_prev_match();
            }
            _ => {}
        }
    }
}

impl Xlsx {
    /// Shows sheet `idx`; the previous sheet's cells are dropped.
    fn load(&mut self, idx: usize) {
        self.sheet_idx = idx;
        self.grid = match self.wb.sheet_names().get(idx) {
            Some(name) => (self.wb.read_sheet(name))
                .map_err(|e| sanitize_terminal_text(&format!("{e:#}")).into_owned()),
            None => Err("The workbook has no sheets.".into()),
        };
        self.state = GridState::new();
    }

    fn move_by(&mut self, rows: i32, cols: i32) {
        let (max_row, max_col) = self.size();
        self.state.move_cursor(rows, cols, max_row, max_col);
    }

    fn size(&self) -> (u32, u32) {
        self.grid
            .as_ref()
            .map_or((1, 1), |g| (g.max_row, g.max_col))
    }

    fn key(&mut self, key: KeyEvent) {
        let (max_row, max_col) = self.size();
        let sheets = self.wb.sheet_names().len();
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => self.move_by(-1, 0),
            KeyCode::Down | KeyCode::Char('j') => self.move_by(1, 0),
            KeyCode::Left | KeyCode::Char('h') => self.move_by(0, -1),
            KeyCode::Right | KeyCode::Char('l') => self.move_by(0, 1),
            KeyCode::PageUp => self.state.page_up(max_row),
            KeyCode::PageDown => self.state.page_down(max_row),
            KeyCode::Home => self.state.jump_home(),
            KeyCode::End => self.state.jump_end(max_row, max_col),
            KeyCode::Char('[') if self.sheet_idx > 0 => self.load(self.sheet_idx - 1),
            KeyCode::Char(']') if self.sheet_idx + 1 < sheets => self.load(self.sheet_idx + 1),
            _ => {}
        }
    }
}

impl Pptx {
    /// Selects slide `index` (clamped to the last) and extracts its text and speaker notes.
    fn select(&mut self, index: usize) {
        let slides = self.deck.slides();
        let Some(last) = slides.len().checked_sub(1) else {
            self.slide_text = "The presentation has no slides.".into();
            return;
        };
        self.selected = index.min(last);
        let id = slides[self.selected].slide_id;
        let text = match self.deck.shapes(id) {
            Ok(shapes) => {
                let mut lines = Vec::new();
                shapes_text(&shapes, &mut lines);
                lines.join("\n")
            }
            Err(err) => format!("{err:#}"),
        };
        let notes = match self.deck.notes(id) {
            Ok(notes) => notes.map_or(String::new(), |n| body_text(&n.body).join("\n")),
            Err(err) => format!("{err:#}"),
        };
        self.slide_text = sanitize_terminal_text(&text).into_owned();
        self.notes_text = sanitize_terminal_text(&notes).into_owned();
        self.scroll = 0;
    }

    fn key(&mut self, key: KeyEvent) {
        let page = usize::from(self.area.height.max(1));
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        match key.code {
            KeyCode::Up if shift => self.scroll = self.scroll.saturating_sub(1),
            KeyCode::Down if shift => self.scroll = self.scroll.saturating_add(1),
            KeyCode::Up | KeyCode::Char('k') => self.select(self.selected.saturating_sub(1)),
            KeyCode::Down | KeyCode::Char('j') => self.select(self.selected + 1),
            KeyCode::PageUp => self.select(self.selected.saturating_sub(page)),
            KeyCode::PageDown => self.select(self.selected + page),
            KeyCode::Home => self.select(0),
            KeyCode::End => self.select(usize::MAX),
            _ => {}
        }
    }

    /// The slide outline, the divider column and the text pane of `area`.
    fn panes(&self, area: Rect) -> [Rect; 3] {
        let width = self.outline_width.min(area.width / 2);
        let outline = Rect { width, ..area };
        let divider = Rect::new(
            area.x + width,
            area.y,
            1.min(area.width - width),
            area.height,
        );
        let text_x = area.x + width + 2;
        let text = Rect::new(
            text_x,
            area.y,
            area.right().saturating_sub(text_x),
            area.height,
        );
        [outline, divider, text]
    }

    fn mouse(&mut self, pos: Position, scroll: isize) {
        let [outline, divider, _] = self.panes(self.area);
        if outline.contains(pos) {
            let row = self.top + usize::from(pos.y - outline.y);
            match scroll {
                0 if row < self.deck.slides().len() => self.select(row),
                0 => {}
                _ => self.select(self.selected.saturating_add_signed(scroll.signum())),
            }
        } else if scroll == 0 && divider.contains(pos) {
            self.divider.start(0, pos.x, outline.width);
        } else {
            let rows = scroll.clamp(-(i16::MAX as isize), i16::MAX as isize) as i16;
            self.scroll = self.scroll.saturating_add_signed(rows);
        }
    }

    fn draw(&mut self, frame: &mut Frame, area: Rect, t: &ThemeTokens) {
        self.area = area;
        let [outline, divider, pane] = self.panes(area);
        let slides = self.deck.slides();
        let rows = usize::from(outline.height.max(1));
        if self.selected < self.top {
            self.top = self.selected;
        } else if self.selected >= self.top + rows {
            self.top = self.selected + 1 - rows;
        }
        if let Some(slide) = slides.get(self.selected) {
            let visible = &slides[self.top..(self.top + rows).min(slides.len())];
            let widget = SlideDeckOutline::new(visible, t).selected(slide.slide_id);
            frame.render_widget(widget, outline);
        }
        let rule = Style::new().fg(t.border);
        for y in divider.top()..divider.bottom() {
            frame.buffer_mut().set_string(divider.x, y, "│", rule);
        }
        let mut lines: Vec<Line> = self.slide_text.lines().map(Line::raw).collect();
        if !self.notes_text.is_empty() {
            let heading = Style::new().fg(t.accent).add_modifier(Modifier::BOLD);
            lines.extend([Line::raw(""), Line::styled("Notes", heading)]);
            lines.extend(self.notes_text.lines().map(Line::raw));
        }
        // Wrapped rows, at least: the last line can still reach the top.
        let width = usize::from(pane.width.max(1));
        let wrapped: usize = lines.iter().map(|l| l.width().div_ceil(width).max(1)).sum();
        let max = u16::try_from(wrapped.saturating_sub(1)).unwrap_or(u16::MAX);
        self.scroll = self.scroll.min(max);
        let text = Paragraph::new(lines)
            .wrap(Wrap { trim: false })
            .scroll((self.scroll, 0))
            .style(Style::new().fg(t.fg_primary));
        frame.render_widget(text, pane);
    }
}

/// The text of `shapes` in order: a line per paragraph and a `|`-joined line per table row.
fn shapes_text(shapes: &[ShapeNode], out: &mut Vec<String>) {
    for shape in shapes {
        match &shape.kind {
            ShapeKind::Shape {
                text: Some(body), ..
            } => out.extend(body_text(body)),
            ShapeKind::Group { children, .. } => shapes_text(children, out),
            ShapeKind::GraphicFrame(GraphicFrameKind::Table(table)) => {
                for row in &table.rows {
                    let cells = row.cells.iter().filter(|c| !c.h_merge && !c.v_merge);
                    let cells: Vec<String> = cells.map(|c| body_text(&c.text).join(" ")).collect();
                    out.push(cells.join(" | "));
                }
            }
            _ => {}
        }
    }
}

fn body_text(body: &TextBody) -> Vec<String> {
    fn run(r: &TextRun) -> &str {
        if r.line_break { "\n" } else { &r.text }
    }
    body.paragraphs
        .iter()
        .map(|p| p.runs.iter().map(run).collect())
        .collect()
}
