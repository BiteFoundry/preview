//! Viewer state: tabs, directory browser, input handling and hot reload.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::Result;
use bitefoundry_media::{
    DEFAULT_PREVIEW_BG_RGB, RenderedTerminalImage, TerminalGraphicsCaps, TerminalImageProtocol,
    color_to_rgb, decode_and_render_for_protocol, encode_png_rgba_fast,
};
#[cfg(feature = "pixel-html")]
use bitefoundry_media::{
    FitBox, MAX_RENDER_PX_H, MAX_RENDER_PX_W, compute_pixel_fit_for_protocol,
    compute_sixel_safe_pixel_height,
};
use bitefoundry_runtime::desktop::{open_external_url, open_local_file};
use bitefoundry_runtime::safe_text::sanitize_terminal_text;
use bitefoundry_runtime::safe_text::{is_openable_url, sanitize_terminal_inline};
use bitefoundry_runtime::watch::FileStamp;
use bitefoundry_theme::{
    ThemePickerLayout, ThemePickerOutcome, ThemePickerState, ThemeTokens, discover_themes,
    midnight_dark,
};
#[cfg(feature = "pixel-html")]
use bitefoundry_tui_preview::HtmlPreviewMode;
use bitefoundry_tui_preview::{
    ContentKind, HtmlPreviewLayout, HtmlPreviewOutcome, HtmlPreviewState, ImagePreviewOutcome,
    ImagePreviewState,
};
use crossterm::event::{
    Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use preview_core::code_data::{self, Highlighter};
use preview_core::{FileKind, OutlineItem, Source, io as pio, office, pdf};
use ratatui::layout::{Position, Rect};

#[cfg(feature = "pixel-html")]
use super::worker::HtmlKey;
use super::worker::{Key, Renderer};
use crate::cli::{Mode, SourceOpts, TuiArgs};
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
    mode: Mode,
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
    renderer: Option<Renderer>,
    /// Office app name, its binary and the canonical file to open once the TUI is suspended.
    pub handoff: Option<(&'static str, PathBuf, PathBuf)>,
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
    /// Optional user override from `F6`/`m` (`None` follows `prefers_pixel_html`).
    #[cfg(feature = "pixel-html")]
    html_pixel_override: Option<bool>,
    pub body: Body,
}

pub enum Body {
    Html(Box<HtmlView>),
    Visual(Box<Visual>),
    Text(Box<TextView>),
    Office { app: &'static str, text: String },
    Message(String),
}

/// Cell-based HTML/Markdown view preserving its source and id for `F6` toggling.
pub struct HtmlView {
    #[cfg(feature = "pixel-html")]
    id: u64,
    #[cfg(feature = "pixel-html")]
    source: Source,
    pub state: HtmlPreviewState,
}

/// Vertical scroll state (in CSS pixels) for pixel-rendered HTML/Markdown tabs.
#[cfg(feature = "pixel-html")]
#[derive(Debug, Default, Clone, Copy)]
pub struct HtmlScroll {
    pub scroll_y: u32,
    pub content_height: u32,
    pub logical_h: u32,
}

/// A PDF, SVG, raster image or pixel-rendered HTML/Markdown view shown through [`ImagePreviewState`].
pub struct Visual {
    pub(super) id: u64,
    source: Source,
    pub state: ImagePreviewState,
    png: Option<(Key, Vec<u8>)>,
    pub rendered: Option<(String, RenderedTerminalImage)>,
    pub outline: Vec<OutlineItem>,
    /// Extracted text shown instead of pixels (`F6`), with the first line of each page.
    pub text: Option<(Box<TextView>, Vec<usize>)>,
    /// CSS scroll state when displaying HTML or Markdown in pixel mode.
    #[cfg(feature = "pixel-html")]
    pub html: Option<HtmlScroll>,
    /// Page number being typed after `g`.
    pub jump: Option<String>,
    /// Selected bookmark while the outline popover (`O`) is open.
    pub toc: Option<usize>,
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
            mode: args.mode,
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
            renderer: None,
            handoff: None,
        })
    }

    fn prefers_pixel_html(&self) -> bool {
        #[cfg(feature = "pixel-html")]
        {
            !self.text_mode && (self.mode == Mode::Pixel || self.caps.protocol.is_pixel())
        }
        #[cfg(not(feature = "pixel-html"))]
        {
            let _ = self.mode;
            false
        }
    }

    pub fn set_graphics(&mut self, caps: TerminalGraphicsCaps, passthrough: bool, text_mode: bool) {
        (self.caps, self.passthrough, self.text_mode) = (caps, passthrough, text_mode);
        #[cfg(feature = "pixel-html")]
        let want_pixel = self.prefers_pixel_html();
        for i in 0..self.tabs.len() {
            #[cfg(feature = "pixel-html")]
            if self.tabs[i].html_pixel_override.is_none() {
                let current_pixel = match &self.tabs[i].body {
                    Body::Html(_) => Some(false),
                    Body::Visual(v) if v.html.is_some() => Some(true),
                    _ => None,
                };
                if current_pixel.is_some_and(|p| p != want_pixel) {
                    let is_file = self.tabs[i].path.is_some();
                    let old =
                        std::mem::replace(&mut self.tabs[i].body, Body::Message(String::new()));
                    let (id, source) = match old {
                        Body::Html(h) => (h.id, h.source),
                        Body::Visual(v) => (v.id, v.source),
                        _ => unreachable!(),
                    };
                    self.tabs[i].body = self.html_body(Some(id), source, is_file, want_pixel);
                    continue;
                }
            }
            if let Body::Visual(v) = &mut self.tabs[i].body {
                v.state.protocol = caps.protocol;
            }
        }
    }

    pub fn open_stdin(&mut self, opts: &SourceOpts) -> Result<()> {
        let source = output::load_source(Path::new("-"), opts)?;
        let title = source.name.clone().unwrap_or_else(|| "stdin".into());
        let body = self.body(source, false, None);
        self.push(Tab {
            title,
            path: None,
            kind: opts.kind,
            stamp: None,
            #[cfg(feature = "pixel-html")]
            html_pixel_override: None,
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
        let mut source = Source::new(name, bytes, kind);
        if let Some(dir) = canonical.parent() {
            source = source.with_base_dir(dir.to_path_buf());
        }
        let body = self.body(source, true, None);
        self.push(Tab {
            title,
            path: Some(canonical),
            kind,
            stamp,
            #[cfg(feature = "pixel-html")]
            html_pixel_override: None,
            body,
        });
        self.tree_focus = false;
        Ok(())
    }

    /// Builds either the pixel or cell HTML/Markdown body, sharing one path across open,
    /// `set_graphics`, `reload` and `F6`/`m`.
    fn html_body(
        &mut self,
        reuse_id: Option<u64>,
        source: Source,
        is_file: bool,
        pixel: bool,
    ) -> Body {
        #[cfg(feature = "pixel-html")]
        let id = reuse_id.unwrap_or_else(|| {
            self.next_id += 1;
            self.next_id
        });
        #[cfg(not(feature = "pixel-html"))]
        let _ = (reuse_id, pixel);

        #[cfg(feature = "pixel-html")]
        if pixel {
            let title = source.name.clone().unwrap_or_else(|| "stdin".into());
            let state = ImagePreviewState::new(title, 0, 1)
                .with_protocol(self.caps.protocol)
                .with_open_hint(is_file)
                .with_save_hint(false);
            return Body::Visual(Box::new(Visual {
                id,
                source,
                state,
                png: None,
                rendered: None,
                outline: Vec::new(),
                text: None,
                html: Some(HtmlScroll::default()),
                jump: None,
                toc: None,
            }));
        }

        let kind = if source.kind == FileKind::Html {
            ContentKind::Html
        } else {
            ContentKind::Markdown
        };
        let state =
            HtmlPreviewState::from_content(source.name.clone(), kind, source.text().into_owned())
                .with_copy_hint(false)
                .with_browser_hint(is_file);
        Body::Html(Box::new(HtmlView {
            #[cfg(feature = "pixel-html")]
            id,
            #[cfg(feature = "pixel-html")]
            source,
            state,
        }))
    }

    #[cfg(feature = "pixel-html")]
    fn toggle_html_mode(&mut self, to_raw: bool) {
        let Some(tab) = self.tabs.get(self.active) else {
            return;
        };
        let is_file = tab.path.is_some();
        let old = std::mem::replace(
            &mut self.tabs[self.active].body,
            Body::Message(String::new()),
        );
        let (id, source, target_pixel) = match old {
            Body::Html(h) => (h.id, h.source, !to_raw),
            Body::Visual(v) if v.html.is_some() => (v.id, v.source, false),
            other => {
                self.tabs[self.active].body = other;
                return;
            }
        };
        let mut body = self.html_body(Some(id), source, is_file, target_pixel);
        if to_raw && let Body::Html(h) = &mut body {
            h.state.set_mode(HtmlPreviewMode::Raw);
        }
        let tab = &mut self.tabs[self.active];
        tab.html_pixel_override = Some(target_pixel);
        tab.body = body;
    }

    fn push(&mut self, tab: Tab) {
        self.tabs.push(tab);
        self.active = self.tabs.len() - 1;
    }

    fn body(&mut self, source: Source, is_file: bool, html_pixel: Option<bool>) -> Body {
        let title = source.name.clone().unwrap_or_else(|| "stdin".into());
        match source.kind {
            FileKind::Html | FileKind::Markdown => {
                let pixel = html_pixel.unwrap_or_else(|| self.prefers_pixel_html());
                self.html_body(None, source, is_file, pixel)
            }
            FileKind::Pdf | FileKind::Svg | FileKind::Image => {
                let info = (source.kind == FileKind::Pdf)
                    .then(|| source.info(&self.password).ok())
                    .flatten();
                let pages = info.as_ref().and_then(|i| i.pages).unwrap_or(1);
                let outline = info.map(|i| i.outline).unwrap_or_default();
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
                    outline,
                    text: None,
                    #[cfg(feature = "pixel-html")]
                    html: None,
                    jump: None,
                    toc: None,
                }))
            }
            FileKind::Office => {
                let app = source
                    .name
                    .as_deref()
                    .and_then(office::office_app)
                    .unwrap_or("docx");
                let action = if is_file {
                    format!("Press e or Enter to open it in the BiteFoundry {app} app.")
                } else {
                    format!("Save it to a file to open it in the BiteFoundry {app} app.")
                };
                let text = format!(
                    "Office document ({} bytes).\n\n{action}",
                    source.bytes.len()
                );
                Body::Office { app, text }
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
        #[cfg(feature = "pixel-html")]
        let html_override = tab.html_pixel_override;
        #[cfg(not(feature = "pixel-html"))]
        let html_override = None;
        let tab_kind = tab.kind;
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned());
        let mut source = Source::new(name, bytes, tab_kind);
        if let Some(dir) = path.parent() {
            source = source.with_base_dir(dir.to_path_buf());
        }
        let mut body = self.body(source, true, html_override);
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
        let (caps, dpi, dark) = (self.caps, self.dpi, !self.tokens.is_light);
        if let Some(Body::Visual(v)) = self.tabs.get_mut(self.active).map(|t| &mut t.body) {
            let renderer =
                (self.renderer).get_or_insert_with(|| Renderer::new(self.password.clone()));
            v.prepare(area, caps, bg, dpi, dark, renderer);
        }
    }

    /// Collects background renders; true when the page on screen arrived.
    pub fn poll_renders(&mut self) -> bool {
        self.renderer.as_mut().is_some_and(Renderer::poll)
    }

    /// The page on screen is still being rendered.
    pub fn rendering(&self) -> bool {
        self.renderer.as_ref().is_some_and(Renderer::waiting)
    }

    /// After the Office app exits: reports a failure and re-reads the file.
    pub fn handed_off(&mut self, app: &str, status: std::io::Result<std::process::ExitStatus>) {
        self.reload(self.active, true);
        self.status = match status {
            Ok(status) if status.success() => String::new(),
            Ok(status) => format!("{app} exited with {status}"),
            Err(err) => format!("cannot run {app}: {err}"),
        };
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
        let body = self.tabs.get_mut(self.active).map(|t| &mut t.body);
        if let Some(Body::Visual(v)) = &body
            && (v.jump.is_some() || v.toc.is_some())
            && !self.tree_focus
        {
            return self.content_key(key);
        }
        if let Some(view) = body.and_then(Body::text_view)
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
            #[cfg(feature = "pixel-html")]
            Body::Html(_) if key.code == KeyCode::F(6) => self.toggle_html_mode(false),
            Body::Html(view) => {
                let outcome = view.state.handle_key(key);
                self.on_html(outcome, path.as_deref());
            }
            #[cfg(feature = "pixel-html")]
            Body::Visual(v) if v.html.is_some() && key.code == KeyCode::F(6) => {
                self.toggle_html_mode(false);
            }
            #[cfg(feature = "pixel-html")]
            Body::Visual(v)
                if v.html.is_some()
                    && key.code == KeyCode::Char('m')
                    && !key.modifiers.contains(KeyModifiers::CONTROL)
                    && !key.modifiers.contains(KeyModifiers::ALT) =>
            {
                self.toggle_html_mode(true);
            }
            Body::Visual(v) => {
                let dark = !self.tokens.is_light;
                #[cfg(feature = "pixel-html")]
                if v.html.is_some() && v.html_scroll_key(key) {
                    return;
                }
                if v.source.kind == FileKind::Pdf && v.pdf_key(key, height, &self.password, dark) {
                    return;
                }
                let outcome = v.state.handle_key(key);
                if text_mode {
                    v.state.protocol = TerminalImageProtocol::Halfblock;
                }
                self.on_image(outcome, path.as_deref());
            }
            Body::Text(view) => view.key(key, height),
            Body::Office { app, .. } if matches!(key.code, KeyCode::Char('e') | KeyCode::Enter) => {
                let app = *app;
                self.office_handoff(app, path);
            }
            Body::Office { .. } | Body::Message(_) => {}
        }
    }

    /// Queues the Office app for the file, or says how to install it.
    fn office_handoff(&mut self, app: &'static str, path: Option<PathBuf>) {
        let Some(path) = path else {
            self.status = format!("stdin has no file to open in {app}");
            return;
        };
        match office::find_app(app) {
            Some(bin) => self.handoff = Some((app, bin, path)),
            None => self.status = format!("{app} is not installed: npm i -g @bitefoundry/{app}"),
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
        let text_mode = self.text_mode;
        let Some(tab) = self.tabs.get_mut(self.active) else {
            return;
        };
        let path = tab.path.clone();
        match &mut tab.body {
            Body::Html(view) => {
                let outcome = if scroll == 0 {
                    view.state.handle_mouse_click(pos.x, pos.y, &self.hits.html)
                } else {
                    view.state.handle_scroll(scroll as i32)
                };
                self.on_html(outcome, path.as_deref());
            }
            #[cfg(feature = "pixel-html")]
            Body::Visual(v) if scroll != 0 && v.html.is_some() => {
                v.scroll_html((scroll as i32) * 40);
            }
            Body::Visual(v) => {
                let outcome = if scroll == 0 {
                    let layout = v.state.last_layout;
                    v.state.handle_mouse_click(pos.x, pos.y, &layout)
                } else {
                    v.state.handle_scroll(scroll as i32)
                };
                if text_mode {
                    v.state.protocol = TerminalImageProtocol::Halfblock;
                }
                self.on_image(outcome, path.as_deref());
            }
            Body::Text(view) => view.scroll(scroll),
            Body::Office { .. } | Body::Message(_) => {}
        }
    }
}

impl Body {
    /// The scrollable text of a text tab or of a PDF shown as text.
    pub fn text_view(&mut self) -> Option<&mut TextView> {
        match self {
            Body::Text(view) => Some(view),
            Body::Visual(v) => v.text.as_mut().map(|(view, _)| &mut **view),
            _ => None,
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
        (Body::Html(o), Body::Html(n)) => {
            n.state.set_mode(o.state.mode());
            n.state.set_scroll_y(o.state.scroll_y());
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
            #[cfg(feature = "pixel-html")]
            if let (Some(oh), Some(nh)) = (o.html, &mut n.html) {
                nh.scroll_y = oh.scroll_y;
            }
        }
        _ => {}
    }
}

impl Visual {
    /// Fits the current page to `area` once the worker has rendered it. PDF pages render at
    /// `dpi` scaled by the zoom; HTML/Markdown renders directly to the effective viewport pixels.
    fn prepare(
        &mut self,
        area: Rect,
        caps: TerminalGraphicsCaps,
        bg: (u8, u8, u8),
        dpi: f32,
        dark: bool,
        renderer: &mut Renderer,
    ) {
        if self.text.is_some() {
            return;
        }
        #[cfg(feature = "pixel-html")]
        if self.html.is_some() {
            return self.prepare_html(area, caps, bg, dark, renderer);
        }
        #[cfg(not(feature = "pixel-html"))]
        let _ = dark;

        let page = self.state.index;
        let dpi = match self.source.kind {
            FileKind::Pdf => dpi * f32::from(self.state.zoom_pct) / 100.0,
            _ => dpi,
        };
        let wanted = Key::page(self.id, page, dpi);
        if self.png.as_ref().is_none_or(|(k, _)| *k != wanted) {
            let png = match renderer.page(&self.source, wanted, self.state.count) {
                None => return self.state.set_loading(true),
                Some(Ok(out)) => {
                    encode_png_rgba_fast(&out.page.rgba, out.page.width, out.page.height)
                        .map_err(|e| format!("{e:#}"))
                }
                Some(Err(err)) => Err(err),
            };
            self.state.set_loading(false);
            self.rendered = None;
            match png {
                Ok(png) => {
                    self.png = Some((wanted, png));
                    self.state.set_error(None);
                }
                Err(err) => {
                    self.png = None;
                    self.state.set_error(Some(err));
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

    #[cfg(feature = "pixel-html")]
    fn prepare_html(
        &mut self,
        area: Rect,
        caps: TerminalGraphicsCaps,
        bg: (u8, u8, u8),
        dark: bool,
        renderer: &mut Renderer,
    ) {
        let protocol = self.state.protocol;
        let Some((cols, rows, phys_w, phys_h)) = html_viewport(area, caps, protocol) else {
            self.rendered = None;
            self.state.set_loading(false);
            return;
        };
        let scale = f32::from(self.state.zoom_pct) / 100.0;
        let logical_h = (phys_h as f32 / scale).floor().max(1.0) as u32;
        let scroll_y = {
            let html = self.html.as_mut().expect("html visual");
            html.logical_h = logical_h;
            html.scroll_y
        };
        let hk = HtmlKey {
            doc: self.id,
            width: phys_w,
            height: phys_h,
            zoom_pct: self.state.zoom_pct,
            scroll_y,
            dark,
            bg: [bg.0, bg.1, bg.2],
        };
        let wanted = Key::Html(hk);
        if self.png.as_ref().is_none_or(|(k, _)| *k != wanted) {
            let keep_previous = matches!(&self.png, Some((Key::Html(prev), _)) if prev.same_frame_except_scroll(hk))
                && self
                    .rendered
                    .as_ref()
                    .is_some_and(|(_, r)| r.protocol == protocol);
            if !keep_previous {
                self.rendered = None;
            }
            let result = match renderer.page(&self.source, wanted, 1) {
                None => return self.state.set_loading(true),
                Some(Ok(out)) => {
                    let applied = if let Some(m) = out.html {
                        let html = self.html.as_mut().expect("html visual");
                        html.content_height = m.content_height;
                        html.scroll_y = m.applied_scroll_y;
                        m.applied_scroll_y
                    } else {
                        hk.scroll_y
                    };
                    encode_png_rgba_fast(&out.page.rgba, out.page.width, out.page.height)
                        .map(|png| (applied, png))
                        .map_err(|e| format!("{e:#}"))
                }
                Some(Err(err)) => Err(err),
            };
            self.state.set_loading(false);
            self.rendered = None;
            match result {
                Ok((applied, png)) => {
                    let stored = Key::Html(HtmlKey {
                        scroll_y: applied,
                        ..hk
                    });
                    self.png = Some((stored, png));
                    self.state.set_error(None);
                }
                Err(err) => {
                    self.png = None;
                    self.state.set_error(Some(err));
                    return;
                }
            }
        }
        let Some((Key::Html(stored), png)) = &self.png else {
            return;
        };
        let caps = TerminalGraphicsCaps { protocol, ..caps };
        let key = format!(
            "preview-html:{}:{}:{}:{}x{}:{}x{}:{}:{}:{:?}",
            self.id,
            stored.scroll_y,
            self.state.zoom_pct,
            phys_w,
            phys_h,
            cols,
            rows,
            dark,
            protocol.label(),
            bg
        );
        if self.rendered.as_ref().is_some_and(|(k, _)| *k == key) {
            return;
        }
        match decode_and_render_for_protocol(png, FitBox::fixed(cols, rows), bg, caps) {
            Ok(rendered) => self.rendered = Some((key, rendered)),
            Err(err) => {
                self.rendered = None;
                self.state.set_error(Some(format!("{err:#}")));
            }
        }
    }

    #[cfg(feature = "pixel-html")]
    fn html_scroll_key(&mut self, key: KeyEvent) -> bool {
        let Some(html) = &mut self.html else {
            return false;
        };
        let page_step = (html.logical_h.saturating_mul(9) / 10).max(40);
        match key.code {
            KeyCode::Down | KeyCode::Char('j') => self.scroll_html(80),
            KeyCode::Up | KeyCode::Char('k') => self.scroll_html(-80),
            KeyCode::PageDown | KeyCode::Char(' ') => self.scroll_html(page_step as i32),
            KeyCode::PageUp => self.scroll_html(-(page_step as i32)),
            KeyCode::Home | KeyCode::Char('g') => html.scroll_y = 0,
            KeyCode::End | KeyCode::Char('G') => {
                html.scroll_y = html.content_height.saturating_sub(html.logical_h);
            }
            _ => return false,
        }
        true
    }

    #[cfg(feature = "pixel-html")]
    fn scroll_html(&mut self, delta: i32) {
        let Some(html) = &mut self.html else { return };
        let max_scroll = html.content_height.saturating_sub(html.logical_h);
        if delta >= 0 {
            html.scroll_y = html.scroll_y.saturating_add(delta as u32).min(max_scroll);
        } else {
            html.scroll_y = html.scroll_y.saturating_sub(delta.unsigned_abs());
        }
    }

    #[cfg(feature = "pixel-html")]
    pub fn html_scroll(&self) -> Option<HtmlScroll> {
        self.html
    }

    /// PDF keys: `F6` pixels/text, `g` page jump, `O` outline, and the text view while shown.
    fn pdf_key(&mut self, key: KeyEvent, height: usize, password: &str, dark: bool) -> bool {
        if let Some(digits) = &mut self.jump {
            match key.code {
                KeyCode::Char(c @ '0'..='9') => digits.push(c),
                KeyCode::Backspace => {
                    digits.pop();
                }
                KeyCode::Enter => {
                    if let Ok(page) = digits.parse::<usize>() {
                        self.go(page.saturating_sub(1));
                    }
                    self.jump = None;
                }
                KeyCode::Esc => self.jump = None,
                _ => {}
            }
            return true;
        }
        if let Some(selected) = &mut self.toc {
            match key.code {
                KeyCode::Up | KeyCode::Char('k') => *selected = selected.saturating_sub(1),
                KeyCode::Down | KeyCode::Char('j') => {
                    *selected = (*selected + 1).min(self.outline.len().saturating_sub(1))
                }
                KeyCode::Enter => {
                    if let Some(page) = self.outline.get(*selected).and_then(|i| i.page) {
                        self.go(page - 1);
                    }
                    self.toc = None;
                }
                KeyCode::Esc | KeyCode::Char('O') => self.toc = None,
                _ => {}
            }
            return true;
        }
        match key.code {
            KeyCode::F(6) if self.text.take().is_none() => match pdf_text(&self.source, password) {
                Ok((text, starts)) => {
                    let source = Source::new(None, text.into_bytes(), Some(FileKind::Text));
                    if let Ok(mut view) = TextView::new(source, dark) {
                        view.top = starts.get(self.state.index).copied().unwrap_or(0);
                        self.text = Some((Box::new(view), starts));
                    }
                }
                Err(err) => self.state.set_error(Some(format!("{err:#}"))),
            },
            KeyCode::F(6) => {}
            KeyCode::Char('g') => self.jump = Some(String::new()),
            KeyCode::Char('O') if !self.outline.is_empty() => self.toc = Some(0),
            _ => match &mut self.text {
                Some((view, _)) => view.key(key, height),
                None => return false,
            },
        }
        true
    }

    pub fn is_pdf(&self) -> bool {
        self.source.kind == FileKind::Pdf
    }

    /// Shows the 0-based `page` (clamped), in the text view too.
    fn go(&mut self, page: usize) {
        let (count, title) = (self.state.count, self.state.title.clone());
        self.state
            .set_current(page.min(count.saturating_sub(1)), count, title);
        if let Some((view, starts)) = &mut self.text {
            view.top = starts.get(self.state.index).copied().unwrap_or(view.top);
        }
    }
}

/// Computes the effective `(cols, rows, phys_w, phys_h)` matching `render_image_preview_modal`'s
/// inner image area, the Sixel safety row when `cell_px_exact` is false, and protocol ceilings.
#[cfg(feature = "pixel-html")]
pub(super) fn html_viewport(
    area: Rect,
    caps: TerminalGraphicsCaps,
    protocol: TerminalImageProtocol,
) -> Option<(u16, u16, u32, u32)> {
    let rect = ImagePreviewState::modal_rect(area);
    if rect.width < 4 || rect.height < 3 {
        return None;
    }
    let cols = rect.width.saturating_sub(2);
    let img_h = rect.height.saturating_sub(3);
    if cols == 0 || img_h == 0 {
        return None;
    }
    let rows = if protocol == TerminalImageProtocol::Sixel && !caps.cell_px_exact {
        img_h.saturating_sub(1).max(1)
    } else {
        img_h
    };
    let min_rows = if protocol == TerminalImageProtocol::Sixel {
        1
    } else {
        2
    };
    if cols < 4 || rows < min_rows {
        return None;
    }
    let cell_w = u32::from(caps.cell_px.0.max(1));
    let cell_h = u32::from(caps.cell_px.1.max(1));
    let raw_w = u32::from(cols) * cell_w;
    let raw_h = u32::from(rows) * cell_h;
    if protocol.is_pixel() {
        let base_h = if protocol == TerminalImageProtocol::Sixel {
            let safe_h = compute_sixel_safe_pixel_height(rows, caps.cell_px.1.max(1));
            if safe_h < 6 {
                return None;
            }
            safe_h.min(raw_h)
        } else {
            raw_h
        };
        let (phys_w, phys_h, occ_cols, occ_rows) = compute_pixel_fit_for_protocol(
            raw_w,
            base_h,
            FitBox::fixed(cols, rows),
            caps.cell_px,
            protocol,
        );
        if occ_cols > cols || occ_rows > rows {
            return None;
        }
        Some((cols, rows, phys_w, phys_h))
    } else {
        Some((
            cols,
            rows,
            raw_w.min(MAX_RENDER_PX_W),
            raw_h.min(MAX_RENDER_PX_H),
        ))
    }
}

/// The text of every page under a `── page N ──` header, and the line each page starts on.
fn pdf_text(source: &Source, password: &str) -> Result<(String, Vec<usize>)> {
    let doc = pdf::open_pdf(source.bytes.clone(), password)?;
    let (mut text, mut starts, mut lines) = (String::new(), Vec::new(), 0);
    for index in 0..doc.pages().len() {
        let page = sanitize_terminal_text(&pdf::extract_text(&doc, index)?).into_owned();
        let block = format!("── page {} ──\n{}\n\n", index + 1, page.trim_end());
        starts.push(lines);
        lines += block.matches('\n').count();
        text += &block;
    }
    Ok((text, starts))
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

    fn scroll(&mut self, rows: isize) {
        self.top = (self.top.saturating_add_signed(rows)).min(self.lines.len().saturating_sub(1));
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
