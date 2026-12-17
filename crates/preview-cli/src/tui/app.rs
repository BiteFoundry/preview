//! Viewer state: tabs, directory browser, input handling and hot reload.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::Result;
use bitefoundry_media::{
    DEFAULT_PREVIEW_BG_RGB, RenderedTerminalImage, TerminalGraphicsCaps, TerminalImageProtocol,
    color_to_rgb, decode_and_render_for_protocol, encode_png_rgba_fast,
};
use bitefoundry_runtime::desktop::{open_external_url, open_local_file};
use bitefoundry_runtime::safe_text::{is_openable_url, sanitize_terminal_inline};
use bitefoundry_runtime::watch::FileStamp;
use bitefoundry_theme::{
    ThemePickerLayout, ThemePickerOutcome, ThemePickerState, ThemeTokens, discover_themes,
    midnight_dark,
};
use bitefoundry_tui_preview::{
    ContentKind, HtmlPreviewLayout, HtmlPreviewOutcome, HtmlPreviewState, ImagePreviewOutcome,
    ImagePreviewState,
};
use crossterm::event::{
    Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use preview_core::code_data::{self, Highlighter};
use preview_core::{FileKind, Source, io as pio, office};
use ratatui::layout::{Position, Rect};

use crate::cli::{SourceOpts, TuiArgs};
use crate::output;

pub struct App {
    pub tabs: Vec<Tab>,
    pub active: usize,
    pub tree: Tree,
    pub show_tree: bool,
    pub tree_focus: bool,
    pub status: String,
    pub quit: bool,
    pub caps: TerminalGraphicsCaps,
    pub passthrough: bool,
    text_mode: bool,
    pub tokens: ThemeTokens,
    theme_id: String,
    pub picker: Option<ThemePickerState>,
    pub hits: Hits,
    pub next_watch_at: Instant,
    password: String,
    max_bytes: u64,
    dpi: f32,
    first_page: usize,
    next_id: u64,
}

/// Screen regions from the last frame, for mouse hit-testing.
#[derive(Default)]
pub struct Hits {
    pub tabs: Vec<Rect>,
    pub tree: Rect,
    pub content: Rect,
    pub html: HtmlPreviewLayout,
    pub picker: Option<ThemePickerLayout>,
}

pub struct Tab {
    pub title: String,
    /// Canonical path; `None` for stdin.
    pub path: Option<PathBuf>,
    kind: Option<FileKind>,
    stamp: Option<FileStamp>,
    pub body: Body,
}

pub enum Body {
    Html(Box<HtmlPreviewState>),
    Visual(Box<Visual>),
    Text(Box<TextView>),
    Message(String),
}

/// A PDF, SVG or raster image shown through [`ImagePreviewState`]; PDF pages are its gallery.
pub struct Visual {
    id: u64,
    source: Source,
    pub state: ImagePreviewState,
    png: Option<(usize, Vec<u8>)>,
    pub rendered: Option<(String, RenderedTerminalImage)>,
}

pub struct TextView {
    source: Source,
    pub lines: Vec<String>,
    pub highlighter: Option<Highlighter>,
    extension: String,
    dark: bool,
    pub top: usize,
    pub left: usize,
    pub wrap: bool,
    pretty: bool,
    pub search: Search,
}

#[derive(Default)]
pub struct Search {
    pub typing: bool,
    pub query: String,
    pub hits: Vec<usize>,
    pub current: usize,
}

pub struct Tree {
    pub dir: PathBuf,
    pub entries: Vec<Entry>,
    pub selected: usize,
    pub top: usize,
    hidden: bool,
}

pub struct Entry {
    pub name: String,
    pub path: PathBuf,
    pub is_dir: bool,
}

impl App {
    pub fn new(args: &TuiArgs) -> Result<Self> {
        let dir = std::path::absolute(".")?;
        Ok(Self {
            tabs: Vec::new(),
            active: 0,
            tree: Tree::new(dir),
            show_tree: false,
            tree_focus: false,
            status: String::new(),
            quit: false,
            caps: TerminalGraphicsCaps::default(),
            passthrough: false,
            text_mode: true,
            tokens: midnight_dark(),
            theme_id: "midnight-dark".into(),
            picker: None,
            hits: Hits::default(),
            next_watch_at: Instant::now(),
            password: output::password(&args.source)?,
            max_bytes: args.source.max_bytes,
            dpi: args.dpi,
            first_page: args.page as usize - 1,
            next_id: 0,
        })
    }

    pub fn set_graphics(&mut self, caps: TerminalGraphicsCaps, passthrough: bool, text_mode: bool) {
        (self.caps, self.passthrough, self.text_mode) = (caps, passthrough, text_mode);
        for tab in &mut self.tabs {
            if let Body::Visual(v) = &mut tab.body {
                v.state.protocol = caps.protocol;
            }
        }
    }

    pub fn open_stdin(&mut self, opts: &SourceOpts) -> Result<()> {
        let source = output::load_source(Path::new("-"), opts)?;
        let title = source.name.clone().unwrap_or_else(|| "stdin".into());
        let body = self.body(source, false);
        self.push(Tab {
            title,
            path: None,
            kind: opts.kind,
            stamp: None,
            body,
        });
        Ok(())
    }

    /// Opens a file in a tab (re-activating an existing one) or a directory in the browser.
    pub fn open_path(&mut self, path: &Path, kind: Option<FileKind>) {
        if let Err(err) = self.try_open(path, kind) {
            self.status = sanitize_terminal_inline(&format!("{}: {err:#}", path.display())).into();
        }
    }

    fn try_open(&mut self, path: &Path, kind: Option<FileKind>) -> Result<()> {
        pio::reject_unsafe_windows_path(path)?;
        let canonical = std::fs::canonicalize(path)?;
        if canonical.is_dir() {
            self.tree = Tree::new(std::path::absolute(path)?);
            (self.show_tree, self.tree_focus) = (true, true);
            return Ok(());
        }
        if let Some(i) = self
            .tabs
            .iter()
            .position(|t| t.path.as_ref() == Some(&canonical))
        {
            self.activate(i);
            return Ok(());
        }
        let stamp = FileStamp::capture(&canonical);
        let bytes = pio::read_regular_bounded(&canonical, self.max_bytes, false)?;
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned());
        let title = name.clone().unwrap_or_else(|| path.display().to_string());
        let body = self.body(Source::new(name, bytes, kind), true);
        self.push(Tab {
            title,
            path: Some(canonical),
            kind,
            stamp,
            body,
        });
        self.tree_focus = false;
        Ok(())
    }

    fn push(&mut self, tab: Tab) {
        self.tabs.push(tab);
        self.active = self.tabs.len() - 1;
    }

    fn body(&mut self, source: Source, is_file: bool) -> Body {
        let title = source.name.clone().unwrap_or_else(|| "stdin".into());
        match source.kind {
            FileKind::Html | FileKind::Markdown => {
                let kind = if source.kind == FileKind::Html {
                    ContentKind::Html
                } else {
                    ContentKind::Markdown
                };
                let state = HtmlPreviewState::from_content(
                    source.name.clone(),
                    kind,
                    source.text().into_owned(),
                )
                .with_copy_hint(false)
                .with_browser_hint(is_file);
                Body::Html(Box::new(state))
            }
            FileKind::Pdf | FileKind::Svg | FileKind::Image => {
                let pages = match source.kind {
                    FileKind::Pdf => source
                        .info(&self.password)
                        .ok()
                        .and_then(|i| i.pages)
                        .unwrap_or(1),
                    _ => 1,
                };
                let state = ImagePreviewState::new(
                    title,
                    self.first_page.min(pages.saturating_sub(1)),
                    pages,
                )
                .with_protocol(self.caps.protocol)
                .with_open_hint(is_file)
                .with_save_hint(false);
                self.next_id += 1;
                Body::Visual(Box::new(Visual {
                    id: self.next_id,
                    source,
                    state,
                    png: None,
                    rendered: None,
                }))
            }
            FileKind::Office => {
                let app = source
                    .name
                    .as_deref()
                    .and_then(office::office_app)
                    .unwrap_or("docx");
                Body::Message(format!(
                    "Office document ({} bytes).\n\nOpen it with the BiteFoundry {app} app; handing it off from here is not available yet.",
                    source.bytes.len()
                ))
            }
            FileKind::Binary => Body::Message("Binary file: nothing to preview.".into()),
            _ => match TextView::new(source, !self.tokens.is_light) {
                Ok(view) => Body::Text(Box::new(view)),
                Err(err) => Body::Message(format!("{err:#}")),
            },
        }
    }

    fn activate(&mut self, index: usize) {
        if index < self.tabs.len() {
            self.active = index;
            self.reload(index, false);
        }
    }

    /// Re-reads a file tab when its stamp changed (or always, when `force`). The view is replaced
    /// only when the file stamp is identical before and after the read.
    fn reload(&mut self, index: usize, force: bool) -> bool {
        let Some(tab) = self.tabs.get(index) else {
            return false;
        };
        let Some(path) = tab.path.clone() else {
            return false;
        };
        let before = FileStamp::capture(&path);
        if before.is_none() || (!force && before == tab.stamp) {
            return false;
        }
        let Ok(bytes) = pio::read_regular_bounded(&path, self.max_bytes, false) else {
            return false;
        };
        if FileStamp::capture(&path) != before {
            return false;
        }
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned());
        let mut body = self.body(Source::new(name, bytes, tab.kind), true);
        let tab = &mut self.tabs[index];
        carry_position(&tab.body, &mut body);
        (tab.body, tab.stamp) = (body, before);
        self.status = format!("reloaded {}", sanitize_terminal_inline(&tab.title));
        true
    }

    /// Hot-reload timer: checks the active tab every 500 ms (1 s without file tabs).
    pub fn tick(&mut self) -> bool {
        let now = Instant::now();
        if now < self.next_watch_at {
            return false;
        }
        let has_files = self.tabs.iter().any(|t| t.path.is_some());
        self.next_watch_at = now + Duration::from_millis(if has_files { 500 } else { 1000 });
        self.reload(self.active, false)
    }

    /// The pixel image of the active tab, keyed by the cache key it was drawn with.
    pub fn rendered_image(&self) -> Option<(&str, &RenderedTerminalImage)> {
        match &self.tabs.get(self.active)?.body {
            Body::Visual(v) => v.rendered.as_ref().map(|(k, r)| (k.as_str(), r)),
            _ => None,
        }
    }

    pub fn preview_bg(&self) -> (u8, u8, u8) {
        color_to_rgb(self.tokens.bg_elevated, DEFAULT_PREVIEW_BG_RGB)
    }

    pub fn prepare_visual(&mut self, area: Rect) {
        let bg = self.preview_bg();
        let (caps, dpi) = (self.caps, self.dpi);
        if let Some(Body::Visual(v)) = self.tabs.get_mut(self.active).map(|t| &mut t.body) {
            v.prepare(area, caps, bg, dpi, &self.password);
        }
    }

    pub fn handle_event(&mut self, event: Event) {
        match event {
            Event::Key(key) if key.kind != KeyEventKind::Release => self.handle_key(key),
            Event::Mouse(mouse) => self.handle_mouse(mouse),
            _ => {}
        }
    }

    fn handle_key(&mut self, key: KeyEvent) {
        if self.picker.is_some() {
            return self.picker_key(key);
        }
        self.status.clear();
        let (ctrl, alt) = (
            key.modifiers.contains(KeyModifiers::CONTROL),
            key.modifiers.contains(KeyModifiers::ALT),
        );
        if let Some(Body::Text(view)) = self.tabs.get_mut(self.active).map(|t| &mut t.body)
            && view.search.typing
            && !self.tree_focus
        {
            return view.search_key(key);
        }
        match key.code {
            KeyCode::Char('c') if ctrl => self.quit = true,
            KeyCode::Char('q') if !ctrl && !alt => self.quit = true,
            KeyCode::Char('w') if ctrl => self.close_tab(),
            KeyCode::Char('t') if ctrl => {
                let catalog = discover_themes(&[]);
                self.picker = Some(ThemePickerState::new(catalog, &self.theme_id));
            }
            KeyCode::Char('o') if ctrl => (self.show_tree, self.tree_focus) = (true, true),
            KeyCode::Tab if ctrl => self.cycle_tab(1),
            KeyCode::BackTab if ctrl => self.cycle_tab(self.tabs.len().saturating_sub(1)),
            KeyCode::Char(d @ '1'..='9') if alt => self.activate(d as usize - '1' as usize),
            KeyCode::Tab if self.show_tree => self.tree_focus = !self.tree_focus,
            KeyCode::Char('b') if !ctrl => {
                self.show_tree = !self.show_tree;
                self.tree_focus = self.show_tree;
            }
            KeyCode::Char('r') if !ctrl && self.tree_focus => self.tree.load(),
            KeyCode::Char('r') if !ctrl => {
                if !self.reload(self.active, true) {
                    self.status = "nothing to reload".into();
                }
            }
            _ if self.tree_focus && self.show_tree => self.tree_key(key),
            _ => self.content_key(key),
        }
    }

    fn picker_key(&mut self, key: KeyEvent) {
        let Some(picker) = &mut self.picker else {
            return;
        };
        match picker.handle_key(key) {
            ThemePickerOutcome::PreviewChanged(id) => self.set_theme(&id, false),
            ThemePickerOutcome::Confirmed(id) => self.set_theme(&id, true),
            ThemePickerOutcome::Cancelled { revert_to } => self.set_theme(&revert_to, true),
            ThemePickerOutcome::None | ThemePickerOutcome::FilterChanged => {}
        }
    }

    fn set_theme(&mut self, id: &str, close: bool) {
        let tokens = self
            .picker
            .as_ref()
            .and_then(|p| p.entry_by_id(id))
            .map(|e| e.tokens.clone());
        if let Some(tokens) = tokens {
            let dark = !tokens.is_light;
            self.tokens = tokens;
            for tab in &mut self.tabs {
                if let Body::Text(view) = &mut tab.body {
                    view.rehighlight(dark);
                }
                if let Body::Visual(v) = &mut tab.body {
                    v.rendered = None;
                }
            }
        }
        if close {
            self.theme_id = id.to_owned();
            self.picker = None;
            self.hits.picker = None;
        }
    }

    fn close_tab(&mut self) {
        if self.tabs.is_empty() {
            return;
        }
        self.tabs.remove(self.active);
        self.active = self.active.min(self.tabs.len().saturating_sub(1));
        if self.tabs.is_empty() {
            (self.show_tree, self.tree_focus) = (true, true);
        }
    }

    fn cycle_tab(&mut self, step: usize) {
        if !self.tabs.is_empty() {
            self.activate((self.active + step) % self.tabs.len());
        }
    }

    fn tree_key(&mut self, key: KeyEvent) {
        let tree = &mut self.tree;
        let last = tree.entries.len().saturating_sub(1);
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => tree.selected = tree.selected.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => tree.selected = (tree.selected + 1).min(last),
            KeyCode::PageUp => tree.selected = tree.selected.saturating_sub(10),
            KeyCode::PageDown => tree.selected = (tree.selected + 10).min(last),
            KeyCode::Home | KeyCode::Char('g') => tree.selected = 0,
            KeyCode::End | KeyCode::Char('G') => tree.selected = last,
            KeyCode::Char('.') => {
                tree.hidden = !tree.hidden;
                tree.load();
            }
            KeyCode::Backspace | KeyCode::Left | KeyCode::Char('h') => {
                if let Some(parent) = tree.dir.parent() {
                    *tree = Tree::new(parent.to_path_buf());
                }
            }
            KeyCode::Enter | KeyCode::Right | KeyCode::Char('l') => self.open_selected(),
            KeyCode::Esc => self.tree_focus = false,
            _ => {}
        }
    }

    fn open_selected(&mut self) {
        let Some(entry) = self.tree.entries.get(self.tree.selected) else {
            return;
        };
        if entry.is_dir {
            self.tree = Tree::new(entry.path.clone());
        } else {
            let path = entry.path.clone();
            self.open_path(&path, None);
        }
    }

    fn content_key(&mut self, key: KeyEvent) {
        let height = usize::from(self.hits.content.height.max(1));
        let text_mode = self.text_mode;
        let Some(tab) = self.tabs.get_mut(self.active) else {
            return;
        };
        let path = tab.path.clone();
        match &mut tab.body {
            Body::Html(state) => {
                let outcome = state.handle_key(key);
                self.on_html(outcome, path.as_deref());
            }
            Body::Visual(v) => {
                let outcome = v.state.handle_key(key);
                if text_mode {
                    v.state.protocol = TerminalImageProtocol::Halfblock;
                }
                self.on_image(outcome, path.as_deref());
            }
            Body::Text(view) => view.key(key, height),
            Body::Message(_) => {}
        }
    }

    fn on_html(&mut self, outcome: HtmlPreviewOutcome, path: Option<&Path>) {
        match outcome {
            HtmlPreviewOutcome::OpenInBrowser => self.open_local(path),
            HtmlPreviewOutcome::OpenUrl(url) if is_openable_url(&url) => {
                if let Err(err) = open_external_url(&url) {
                    self.status = format!("cannot open link: {err}");
                }
            }
            HtmlPreviewOutcome::OpenUrl(_) => {
                self.status = "link blocked: only http(s) and mailto links open".into()
            }
            HtmlPreviewOutcome::Toast(msg) => self.status = msg,
            _ => {}
        }
    }

    fn on_image(&mut self, outcome: ImagePreviewOutcome, path: Option<&Path>) {
        if outcome == ImagePreviewOutcome::OpenExternal {
            self.open_local(path);
        }
    }

    fn open_local(&mut self, path: Option<&Path>) {
        let Some(path) = path else { return };
        if let Err(err) = open_local_file(path) {
            self.status = format!("cannot open: {err}");
        }
    }

    fn handle_mouse(&mut self, mouse: MouseEvent) {
        let pos = Position::new(mouse.column, mouse.row);
        let scroll = match mouse.kind {
            MouseEventKind::ScrollDown => 3,
            MouseEventKind::ScrollUp => -3,
            MouseEventKind::Down(MouseButton::Left) => 0,
            _ => return,
        };
        if let (Some(picker), Some(layout)) = (&mut self.picker, &self.hits.picker) {
            if scroll != 0 {
                return;
            }
            match layout.row_at(pos.x, pos.y) {
                Some(row) => {
                    let id = picker.select_filtered(row).map(|e| e.id.clone());
                    if let Some(id) = id {
                        self.set_theme(&id, false);
                    }
                }
                None if !layout.is_in_modal(pos.x, pos.y) => {
                    let original = picker.original_theme_id().to_owned();
                    self.set_theme(&original, true);
                }
                None => {}
            }
            return;
        }
        if let Some(i) = self.hits.tabs.iter().position(|r| r.contains(pos)) {
            return self.activate(i);
        }
        if self.show_tree && self.hits.tree.contains(pos) {
            self.tree_focus = true;
            let tree = &mut self.tree;
            if scroll != 0 {
                tree.selected = tree
                    .selected
                    .saturating_add_signed(scroll)
                    .min(tree.entries.len().saturating_sub(1));
            } else if let Some(i) = (pos.y - self.hits.tree.y).checked_sub(1)
                && tree.top + usize::from(i) < tree.entries.len()
            {
                tree.selected = tree.top + usize::from(i);
                self.open_selected();
            }
            return;
        }
        if !self.hits.content.contains(pos) {
            return;
        }
        self.tree_focus = false;
        let Some(tab) = self.tabs.get_mut(self.active) else {
            return;
        };
        let path = tab.path.clone();
        match &mut tab.body {
            Body::Html(state) => {
                let outcome = if scroll == 0 {
                    state.handle_mouse_click(pos.x, pos.y, &self.hits.html)
                } else {
                    state.handle_scroll(scroll as i32)
                };
                self.on_html(outcome, path.as_deref());
            }
            Body::Visual(v) => {
                let outcome = if scroll == 0 {
                    let layout = v.state.last_layout;
                    v.state.handle_mouse_click(pos.x, pos.y, &layout)
                } else {
                    v.state.handle_scroll(scroll as i32)
                };
                self.on_image(outcome, path.as_deref());
            }
            Body::Text(view) => {
                view.top = view
                    .top
                    .saturating_add_signed(scroll)
                    .min(view.lines.len().saturating_sub(1))
            }
            Body::Message(_) => {}
        }
    }
}

/// Keeps the reader's place (page, zoom, scroll) across a hot reload.
fn carry_position(old: &Body, new: &mut Body) {
    match (old, new) {
        (Body::Text(o), Body::Text(n)) => {
            n.top = o.top.min(n.lines.len().saturating_sub(1));
            (n.left, n.wrap) = (o.left, o.wrap);
        }
        (Body::Visual(o), Body::Visual(n)) => {
            let (count, title) = (n.state.count, n.state.title.clone());
            n.state
                .set_current(o.state.index.min(count.saturating_sub(1)), count, title);
            (
                n.state.zoom_pct,
                n.state.pan_x,
                n.state.pan_y,
                n.state.protocol,
            ) = (
                o.state.zoom_pct,
                o.state.pan_x,
                o.state.pan_y,
                o.state.protocol,
            );
        }
        _ => {}
    }
}

impl Visual {
    /// Renders the current page and fits it to `area` when page, zoom, protocol or size changed.
    fn prepare(
        &mut self,
        area: Rect,
        caps: TerminalGraphicsCaps,
        bg: (u8, u8, u8),
        dpi: f32,
        password: &str,
    ) {
        let page = self.state.index;
        if self.png.as_ref().is_none_or(|(p, _)| *p != page) {
            self.rendered = None;
            let png = self
                .source
                .render(page, dpi, password)
                .and_then(|r| encode_png_rgba_fast(&r.rgba, r.width, r.height));
            match png {
                Ok(png) => {
                    self.png = Some((page, png));
                    self.state.set_error(None);
                }
                Err(err) => {
                    self.png = None;
                    self.state.set_error(Some(format!("{err:#}")));
                    return;
                }
            }
        }
        let Some((_, png)) = &self.png else { return };
        let caps = TerminalGraphicsCaps {
            protocol: self.state.protocol,
            ..caps
        };
        let key = format!(
            "preview:{}:{page}:{}:{}x{}:{}:{:?}",
            self.id,
            self.state.zoom_pct,
            area.width,
            area.height,
            caps.protocol.label(),
            bg
        );
        if self.rendered.as_ref().is_some_and(|(k, _)| *k == key) {
            return;
        }
        match decode_and_render_for_protocol(png, self.state.fit_box(area), bg, caps) {
            Ok(rendered) => self.rendered = Some((key, rendered)),
            Err(err) => {
                self.rendered = None;
                self.state.set_error(Some(format!("{err:#}")));
            }
        }
    }
}

impl TextView {
    fn new(source: Source, dark: bool) -> Result<Self> {
        let lines = code_data::source_lines(&source, true)?;
        let extension = match source.kind {
            FileKind::Json => "json".to_owned(),
            FileKind::Code => source
                .name
                .as_deref()
                .and_then(|n| Path::new(n).extension())
                .map(|e| e.to_string_lossy().to_ascii_lowercase())
                .unwrap_or_default(),
            _ => String::new(),
        };
        let mut view = Self {
            highlighter: None,
            dark,
            source,
            lines,
            extension,
            top: 0,
            left: 0,
            wrap: false,
            pretty: true,
            search: Search::default(),
        };
        view.rehighlight(dark);
        Ok(view)
    }

    fn rehighlight(&mut self, dark: bool) {
        self.dark = dark;
        self.highlighter = (!self.extension.is_empty())
            .then(|| Highlighter::new(&self.extension, dark))
            .flatten();
    }

    fn key(&mut self, key: KeyEvent, height: usize) {
        let last = self.lines.len().saturating_sub(1);
        match key.code {
            KeyCode::Down | KeyCode::Char('j') => self.top = (self.top + 1).min(last),
            KeyCode::Up | KeyCode::Char('k') => self.top = self.top.saturating_sub(1),
            KeyCode::PageDown | KeyCode::Char(' ') => self.top = (self.top + height).min(last),
            KeyCode::PageUp => self.top = self.top.saturating_sub(height),
            KeyCode::Home | KeyCode::Char('g') => self.top = 0,
            KeyCode::End | KeyCode::Char('G') => {
                self.top = last.saturating_sub(height.saturating_sub(1))
            }
            KeyCode::Right | KeyCode::Char('l') if !self.wrap => self.left += 4,
            KeyCode::Left | KeyCode::Char('h') => self.left = self.left.saturating_sub(4),
            KeyCode::Char('w') => {
                self.wrap = !self.wrap;
                self.left = 0;
            }
            KeyCode::Char('/') => {
                self.search = Search {
                    typing: true,
                    ..Search::default()
                }
            }
            KeyCode::Char('n') => self.jump(1),
            KeyCode::Char('N') => self.jump(-1),
            KeyCode::Char('p') if self.source.kind == FileKind::Json => {
                self.pretty = !self.pretty;
                if let Ok(lines) = code_data::source_lines(&self.source, self.pretty) {
                    self.lines = lines;
                    self.top = 0;
                    self.rehighlight(self.dark);
                    self.search.hits = code_data::search_lines(&self.lines, &self.search.query);
                }
            }
            _ => {}
        }
    }

    fn search_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Char(c) => self.search.query.push(c),
            KeyCode::Backspace => {
                self.search.query.pop();
            }
            KeyCode::Esc => self.search = Search::default(),
            KeyCode::Enter => {
                self.search.typing = false;
                self.search.hits = code_data::search_lines(&self.lines, &self.search.query);
                self.search.current = self
                    .search
                    .hits
                    .iter()
                    .position(|&l| l >= self.top)
                    .unwrap_or(0);
                if let Some(&line) = self.search.hits.get(self.search.current) {
                    self.top = line;
                }
            }
            _ => {}
        }
    }

    fn jump(&mut self, step: isize) {
        let n = self.search.hits.len();
        if n == 0 {
            return;
        }
        self.search.current = (self.search.current as isize + step).rem_euclid(n as isize) as usize;
        self.top = self.search.hits[self.search.current];
    }
}

impl Tree {
    fn new(dir: PathBuf) -> Self {
        let mut tree = Self {
            dir,
            entries: Vec::new(),
            selected: 0,
            top: 0,
            hidden: false,
        };
        tree.load();
        tree
    }

    /// Lists the directory: `..` first, then directories, then files, each by name.
    fn load(&mut self) {
        let mut entries = Vec::new();
        if let Ok(read) = std::fs::read_dir(&self.dir) {
            for entry in read.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if !self.hidden && name.starts_with('.') {
                    continue;
                }
                let is_dir = entry.file_type().is_ok_and(|t| t.is_dir());
                let name = sanitize_terminal_inline(&name).into_owned();
                entries.push(Entry {
                    name,
                    path: entry.path(),
                    is_dir,
                });
            }
        }
        entries.sort_by(|a, b| {
            b.is_dir
                .cmp(&a.is_dir)
                .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
        });
        if let Some(parent) = self.dir.parent() {
            entries.insert(
                0,
                Entry {
                    name: "..".into(),
                    path: parent.to_path_buf(),
                    is_dir: true,
                },
            );
        }
        self.entries = entries;
        self.selected = self.selected.min(self.entries.len().saturating_sub(1));
    }
}
