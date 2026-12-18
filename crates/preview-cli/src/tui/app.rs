//! Viewer state: tabs, directory browser, input handling and hot reload.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::Result;
use bitefoundry_media::{
    DEFAULT_PREVIEW_BG_RGB, RenderedTerminalImage, TerminalGraphicsCaps, TerminalImageProtocol,
    color_to_rgb, decode_and_render_for_protocol, encode_png_rgba_fast,
};
use bitefoundry_runtime::desktop::{open_external_url, open_local_file};
use bitefoundry_runtime::safe_text::sanitize_terminal_text;
use bitefoundry_runtime::safe_text::{is_openable_url, sanitize_terminal_inline};
use bitefoundry_runtime::watch::FileStamp;
use bitefoundry_theme::{
    ThemeCatalog, ThemePickerLayout, ThemePickerOutcome, ThemePickerState, ThemeTokens,
    midnight_dark, no_color, resolve_from_catalog,
};
use bitefoundry_tui_chrome::normalize_ime_key;
use bitefoundry_tui_mouse::{
    DragSelectionState, PaneDividerDrag, ScrollbarDrag, ScrollbarGeom, encode_osc52_with_tmux,
};
use bitefoundry_tui_preview::{
    HtmlPreviewLayout, HtmlPreviewOutcome, HtmlPreviewState, ImagePreviewOutcome,
    ImagePreviewState, SourceKind,
};
use crossterm::event::{
    Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use preview_core::code_data::{self, Highlighter};
use preview_core::{FileKind, OutlineItem, Source, io as pio, office, pdf};
use ratatui::layout::{Position, Rect};

#[cfg(feature = "cdp")]
use super::web::{self, Chrome, WebView};
use super::worker::Renderer;
use crate::cli::{SourceOpts, TuiArgs};
use crate::output;

pub struct App {
    pub input: (
        std::sync::mpsc::Sender<super::Input>,
        std::sync::mpsc::Receiver<super::Input>,
    ),
    #[cfg(feature = "cdp")]
    pub jobs: Vec<WebJob>,
    pub tabs: Vec<Tab>,
    pub active: usize,
    pub tree: Tree,
    pub show_tree: bool,
    pub tree_focus: bool,
    pub status: String,
    pub quit: bool,
    pub caps: TerminalGraphicsCaps,
    pub passthrough: bool,
    pub text_mode: bool,
    pub redraw: bool,
    pub tokens: ThemeTokens,
    theme_id: String,
    catalog: ThemeCatalog,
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
    /// OSC 52 sequence the event loop writes to the terminal.
    pub clipboard: Option<String>,
    pub selection: DragSelectionState,
    text_scrollbar: ScrollbarDrag,
    divider: PaneDividerDrag,
    pub tree_width: u16,
    /// `--mode pixel`: HTML tabs open as live pages.
    #[cfg(feature = "cdp")]
    prefer_web: bool,
}

/// Screen regions from the last frame, for mouse hit-testing.
#[derive(Default)]
pub struct Hits {
    pub tabs: Vec<(usize, Rect)>,
    pub outline: Option<(Rect, usize)>,
    pub tree: Rect,
    pub content: Rect,
    /// Text pane of a text view (without the line numbers) and its scrollbar.
    pub text: Rect,
    pub text_scrollbar: Option<ScrollbarGeom>,
    pub divider: Rect,
    pub html: HtmlPreviewLayout,
    pub picker: Option<ThemePickerLayout>,
}

#[cfg(feature = "cdp")]
pub struct WebJob {
    tab: u64,
    generation: u64,
    req: u64,
    stamp: Option<FileStamp>,
    reload: bool,
    cancel: preview_cdp::CancelHandle,
    worker: std::thread::JoinHandle<Result<Box<WebView>>>,
}

pub struct Tab {
    #[cfg(feature = "cdp")]
    manual_rich: bool,
    #[cfg(feature = "cdp")]
    failed: Option<FileStamp>,
    pub id: u64,
    /// Bumped on every reload, so pixel graphics of the old content are never reused.
    pub generation: u64,
    pub title: String,
    /// Canonical path; `None` for stdin.
    pub path: Option<PathBuf>,
    kind: Option<FileKind>,
    stamp: Option<FileStamp>,
    pub body: Body,
}

pub enum Body {
    Html(Box<HtmlPreviewState>),
    /// An HTML file as a live page in a local browser (`F6` from the rich view).
    #[cfg(feature = "cdp")]
    Web(Box<WebView>, Box<HtmlPreviewState>),
    Visual(Box<Visual>),
    Text(Box<TextView>),
    Office {
        /// The app `e` opens the file in: an Office Open XML file on disk only.
        app: Option<&'static str>,
        /// Shown when there is no view: why, and what to do instead.
        text: String,
        #[cfg(feature = "office")]
        view: Option<super::office::OfficeView>,
    },
    Message(String),
}

/// A PDF, SVG or raster image shown through [`ImagePreviewState`]; PDF pages are its gallery.
pub struct Visual {
    id: u64,
    source: Source,
    pub state: ImagePreviewState,
    png: Option<(super::worker::Key, Vec<u8>)>,
    pub rendered: Option<(String, RenderedTerminalImage)>,
    pub outline: Vec<OutlineItem>,
    /// Extracted text shown instead of pixels (`F6`), with the first line of each page.
    pub text: Option<(Box<TextView>, Vec<usize>)>,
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
    width: usize,
    starts: Vec<usize>,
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
            input: std::sync::mpsc::channel(),
            #[cfg(feature = "cdp")]
            jobs: vec![],
            tabs: Vec::new(),
            active: 0,
            tree: Tree::new(dir),
            show_tree: false,
            tree_focus: false,
            status: String::new(),
            quit: false,
            caps: TerminalGraphicsCaps::default(),
            passthrough: false,
            text_mode: args.text_ui || args.mode == crate::cli::Mode::Text,
            redraw: false,
            tokens: midnight_dark(),
            theme_id: "midnight-dark".into(),
            catalog: ThemeCatalog::default(),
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
            clipboard: None,
            selection: DragSelectionState::default(),
            text_scrollbar: ScrollbarDrag::new(),
            divider: PaneDividerDrag::new(),
            tree_width: 30,
            #[cfg(feature = "cdp")]
            prefer_web: args.mode == crate::cli::Mode::Pixel,
        })
    }

    /// Sets the themes offered by `Ctrl+T` and the starting theme.
    pub fn set_theme_catalog(&mut self, catalog: ThemeCatalog, id: &str) {
        self.tokens = resolve_from_catalog(&catalog, id).unwrap_or_else(|| {
            if id == "no-color" {
                no_color()
            } else {
                midnight_dark()
            }
        });
        (self.catalog, self.theme_id) = (catalog, id.to_owned());
    }

    pub fn set_graphics(&mut self, caps: TerminalGraphicsCaps, passthrough: bool, text_mode: bool) {
        (self.caps, self.passthrough, self.text_mode) = (caps, passthrough, text_mode);
        for tab in &mut self.tabs {
            if let Body::Visual(v) = &mut tab.body {
                v.state.protocol = caps.protocol;
            }
        }
        #[cfg(feature = "cdp")]
        self.auto_web();
    }

    pub fn open_stdin(&mut self, opts: &SourceOpts) -> Result<()> {
        let source = output::load_source(Path::new("-"), opts)?;
        self.open_piped(source, opts.kind);
        Ok(())
    }

    /// Opens piped input, which has no file behind it, in a tab.
    pub fn open_piped(&mut self, source: Source, kind: Option<FileKind>) {
        let title = source.name.clone().unwrap_or_else(|| "stdin".into());
        let body = self.body(source, false);
        self.push(Tab {
            id: 0,
            generation: 0,
            #[cfg(feature = "cdp")]
            manual_rich: false,
            #[cfg(feature = "cdp")]
            failed: None,
            title,
            path: None,
            kind,
            stamp: None,
            body,
        });
    }

    // Graphics are enabled after the initial tabs are built, so only tab zero auto-opens.
    pub fn open_initial(&mut self, paths: &[PathBuf], kind: Option<FileKind>) {
        for path in paths {
            self.open_path(path, kind);
        }
        self.active = 0;
        if paths.len() == 1
            && let Some(dir) = self
                .tabs
                .first()
                .and_then(|t| t.path.as_deref())
                .and_then(Path::parent)
        {
            self.tree = Tree::new(dir.to_owned());
        }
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
        let mut source = Source::new(name, bytes, kind).with_path(canonical.clone());
        if let Some(dir) = canonical.parent() {
            source = source.with_base_dir(dir.to_path_buf());
        }
        let body = self.body(source, true);
        self.push(Tab {
            id: 0,
            generation: 0,
            #[cfg(feature = "cdp")]
            manual_rich: false,
            #[cfg(feature = "cdp")]
            failed: None,
            title,
            path: Some(canonical),
            kind,
            stamp,
            body,
        });
        self.tree_focus = false;
        Ok(())
    }

    fn push(&mut self, mut tab: Tab) {
        self.next_id += 1;
        tab.id = self.next_id;
        self.tabs.push(tab);
        self.active = self.tabs.len() - 1;
        #[cfg(feature = "cdp")]
        self.auto_web();
    }

    fn body(&mut self, source: Source, is_file: bool) -> Body {
        if source.bytes.is_empty() {
            return Body::Message("Empty file: nothing to preview.".into());
        }
        let title = source.name.clone().unwrap_or_else(|| "stdin".into());
        match source.kind {
            FileKind::Html | FileKind::Markdown => {
                let raw = source.text().into_owned();
                let state = if source.kind == FileKind::Html {
                    HtmlPreviewState::new(source.name.clone(), raw)
                } else {
                    HtmlPreviewState::new_markdown(source.name.clone(), raw)
                };
                Body::Html(Box::new(
                    state.with_copy_hint(true).with_browser_hint(is_file),
                ))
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
                let mut v = Box::new(Visual {
                    id: self.next_id,
                    source,
                    state,
                    png: None,
                    rendered: None,
                    outline,
                    text: None,
                    jump: None,
                    toc: None,
                });
                if self.text_mode
                    && v.is_pdf()
                    && let Err(err) = v.extract(&self.password, !self.tokens.is_light)
                {
                    return Body::Message(format!("Cannot extract PDF text: {err:#}"));
                }
                Body::Visual(v)
            }
            FileKind::Office => {
                let size = source.bytes.len();
                let name = source.name.as_deref();
                let office = |app, text| Body::Office {
                    app,
                    text,
                    #[cfg(feature = "office")]
                    view: None,
                };
                if name.is_some_and(office::is_legacy_office) {
                    return office(None, office::LEGACY_OFFICE_MESSAGE.into());
                }
                let Some(format) = name.and_then(office::office_app) else {
                    return office(
                        None,
                        format!("Office document ({size} bytes) of unknown format."),
                    );
                };
                if office::is_ole2(&source.bytes) {
                    return office(None,"OLE2 container. This may be an encrypted Office document or a legacy file.".into());
                }
                let app = is_file.then_some(format);
                let action = match app {
                    Some(app) => {
                        format!("Press e or Enter to open it in the BiteFoundry {app} app.")
                    }
                    None => {
                        format!("Save it to a file to open it in the BiteFoundry {format} app.")
                    }
                };
                #[cfg(feature = "office")]
                let text =
                    match super::office::OfficeView::open(format, source.bytes, self.max_bytes) {
                        Ok(view) => {
                            let (text, view) = (String::new(), Some(view));
                            return Body::Office { app, text, view };
                        }
                        Err(err) => format!(
                            "Cannot preview this {format} file: {}\n\n{action}",
                            sanitize_terminal_text(&err)
                        ),
                    };
                #[cfg(not(feature = "office"))]
                let text = format!("Office document ({size} bytes).\n\n{action}");
                office(app, text)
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
            self.selection.clear();
            self.active = index;
            self.reload(index, false);
            #[cfg(feature = "cdp")]
            self.auto_web();
        }
    }

    /// Re-reads a file tab when its stamp changed (or always, when `force`). The view is replaced
    /// only when the file stamp is identical before and after the read.
    fn reload(&mut self, index: usize, force: bool) -> bool {
        let Some(tab) = self.tabs.get(index) else {
            return false;
        };
        #[cfg(feature = "cdp")]
        if force
            && tab.path.is_none()
            && let Body::Web(web, _) = &tab.body
        {
            return self.start_web(index, web.source.clone(), None, true);
        }
        #[cfg(feature = "cdp")]
        if force
            && tab.path.is_none()
            && tab.manual_rich
            && self.pending(tab).is_none()
            && matches!(tab.body, Body::Html(_))
        {
            self.toggle_web();
            return true;
        }
        let Some(path) = tab.path.clone() else {
            return false;
        };
        let before = FileStamp::capture(&path);
        if before.is_none() || (!force && before == tab.stamp) {
            return false;
        }
        #[cfg(feature = "cdp")]
        if (!force && tab.failed == before) || self.pending(tab).is_some_and(|j| j.stamp == before)
        {
            return false;
        }
        let bytes = match pio::read_regular_bounded(&path, self.max_bytes, false) {
            Ok(bytes) => bytes,
            Err(err) => {
                #[cfg(feature = "cdp")]
                {
                    if matches!(tab.body, Body::Web(..))
                        || self.pending(tab).is_some()
                        || tab.failed.is_some()
                    {
                        self.cancel_web(index);
                        let tab = &mut self.tabs[index];
                        tab.failed = before;
                        tab.manual_rich = true;
                        tab.take_web();
                    }
                }
                self.status = sanitize_terminal_inline(&format!("{err:#}")).into();
                return true;
            }
        };
        if FileStamp::capture(&path) != before {
            return false;
        }
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned());
        let mut source = Source::new(name, bytes, tab.kind);
        if let Some(dir) = path.parent() {
            source = source.with_base_dir(dir.to_path_buf());
        }
        let source = source.with_path(path);
        #[cfg(feature = "cdp")]
        if !source.bytes.is_empty()
            && source.kind == FileKind::Html
            && (matches!(tab.body, Body::Web(..))
                || self.pending(tab).is_some()
                || tab.failed.is_some())
        {
            return self.start_web(index, source, before, true);
        }
        #[cfg(feature = "cdp")]
        self.cancel_web(index);
        let mut body = self.body(source, true);
        let tab = &mut self.tabs[index];
        carry_position(&tab.body, &mut body, &self.password, !self.tokens.is_light);
        tab.body = body;
        #[cfg(feature = "cdp")]
        {
            tab.failed = None;
        }
        tab.stamp = before;
        tab.generation += 1;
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

    /// The cache-key prefix of the active HTML tab's inline graphics: `t{tab_id}:g{generation}:`.
    pub fn html_pixel_prefix(&self) -> Option<String> {
        let tab = self.tabs.get(self.active)?;
        matches!(tab.body, Body::Html(_)).then(|| format!("t{}:g{}:", tab.id, tab.generation))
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
            let renderer =
                (self.renderer).get_or_insert_with(|| Renderer::new(self.password.clone()));
            v.prepare(area, caps, bg, dpi, renderer);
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
        #[cfg(feature = "cdp")]
        if self.web_event(&event) {
            return;
        }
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
        self.selection.clear();
        let body = self.tabs.get_mut(self.active).map(|t| &mut t.body);
        let editing = match &body {
            Some(Body::Visual(v)) => v.jump.is_some() || v.toc.is_some(),
            Some(Body::Html(state)) => state.is_editing_input(),
            #[cfg(feature = "office")]
            Some(Body::Office {
                view: Some(view), ..
            }) => view.typing().is_some(),
            _ => false,
        };
        if editing && !self.tree_focus {
            return self.content_key(key);
        }
        if let Some(view) = body.and_then(Body::text_view)
            && view.search.typing
            && !self.tree_focus
        {
            return view.search_key(key);
        }
        let key = normalize_ime_key(key);
        let (ctrl, alt) = (
            key.modifiers.contains(KeyModifiers::CONTROL),
            key.modifiers.contains(KeyModifiers::ALT),
        );
        match key.code {
            KeyCode::Char('c' | 'q') if ctrl => self.quit = true,
            KeyCode::Char('q') if !ctrl && !alt => self.quit = true,
            KeyCode::Char('w') if ctrl => self.close_tab(),
            KeyCode::Char('t') if ctrl => {
                self.picker = Some(ThemePickerState::new(self.catalog.clone(), &self.theme_id));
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
            #[cfg(feature = "cdp")]
            KeyCode::Char('r') if ctrl => {
                self.reload(self.active, true);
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
        self.selection.clear();
        #[cfg(feature = "cdp")]
        self.cancel_web(self.active);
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
            #[cfg(feature = "cdp")]
            Body::Html(_) if key.code == KeyCode::F(6) => self.toggle_web(),
            Body::Html(state) => {
                let outcome = state.handle_key(key);
                self.on_html(outcome, path.as_deref());
            }
            Body::Visual(v) => {
                let dark = !self.tokens.is_light;
                if text_mode && v.is_pdf() && key.code == KeyCode::F(6) {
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
            #[cfg(feature = "office")]
            Body::Office {
                app,
                view: Some(view),
                ..
            } => match *app {
                Some(app) if key.code == KeyCode::Char('e') && view.typing().is_none() => {
                    self.office_handoff(app, path);
                }
                _ => view.key(key),
            },
            Body::Office { app: Some(app), .. }
                if matches!(key.code, KeyCode::Char('e') | KeyCode::Enter) =>
            {
                let app = *app;
                self.office_handoff(app, path);
            }
            Body::Office { .. } | Body::Message(_) => {}
            #[cfg(feature = "cdp")]
            Body::Web(..) => {}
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
            HtmlPreviewOutcome::CopyRaw => {
                if let Some(Body::Html(state)) = self.tabs.get(self.active).map(|t| &t.body) {
                    let raw = state.raw_html().to_owned();
                    self.copy(&raw);
                }
            }
            HtmlPreviewOutcome::Close => self.close_tab(),
            _ => {}
        }
    }

    fn on_image(&mut self, outcome: ImagePreviewOutcome, path: Option<&Path>) {
        match outcome {
            ImagePreviewOutcome::OpenExternal => self.open_local(path),
            ImagePreviewOutcome::Close => self.close_tab(),
            _ => {}
        }
    }

    /// Queues `text` for the terminal clipboard (OSC 52, wrapped for tmux).
    fn copy(&mut self, text: &str) {
        let tmux = std::env::var_os("TMUX").is_some_and(|v| !v.is_empty());
        self.clipboard = Some(encode_osc52_with_tmux(text, tmux));
        self.status = format!("copied {} characters", text.chars().count());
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
            MouseEventKind::Drag(MouseButton::Left) => return self.mouse_drag(pos),
            MouseEventKind::Up(MouseButton::Left) => return self.mouse_up(pos),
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
                    if let ThemePickerOutcome::Cancelled { revert_to } = picker.cancel() {
                        self.set_theme(&revert_to, true);
                    }
                }
                None => {}
            }
            return;
        }
        if let Some(&(i, _)) = self.hits.tabs.iter().find(|(_, r)| r.contains(pos)) {
            return self.activate(i);
        }
        if scroll == 0 && self.hits.divider.contains(pos) {
            return self.divider.start(0, pos.x, self.hits.tree.width);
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
        if let Body::Visual(v) = &mut tab.body
            && let Some(selected) = v.toc
        {
            if scroll != 0 {
                v.toc = Some(
                    selected
                        .saturating_add_signed(scroll)
                        .min(v.outline.len().saturating_sub(1)),
                );
            } else if let Some((rect, top)) = self.hits.outline
                && rect.contains(pos)
            {
                if let Some(page) = v
                    .outline
                    .get(top + usize::from(pos.y - rect.y))
                    .and_then(|i| i.page)
                {
                    v.go(page - 1);
                }
                v.toc = None;
            }
            return;
        }
        if let Some(view) = tab.body.text_view() {
            let bar = self.hits.text_scrollbar.filter(|g| g.track.contains(pos));
            match bar {
                _ if scroll != 0 => view.scroll(scroll),
                Some(geom) => {
                    if let Some(top) = self.text_scrollbar.handle_click(0, geom, pos.y) {
                        view.top = top;
                    }
                }
                None => self.selection.on_down_at(self.hits.text, pos, view.top),
            }
            return;
        }
        match &mut tab.body {
            // Links activate on release, so a drag selects text instead.
            Body::Html(state) => {
                let outcome = if scroll != 0 {
                    state.handle_scroll(scroll as i32)
                } else if self.hits.html.scrollbar.contains(pos) {
                    state.handle_mouse_click(pos.x, pos.y, &self.hits.html)
                } else {
                    let scroll_y = usize::from(state.scroll_y());
                    self.selection
                        .on_down_at(self.hits.html.viewport, pos, scroll_y);
                    HtmlPreviewOutcome::Continue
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
                if self.text_mode {
                    v.state.protocol = TerminalImageProtocol::Halfblock;
                }
                self.on_image(outcome, path.as_deref());
            }
            #[cfg(feature = "office")]
            Body::Office {
                view: Some(view), ..
            } => view.mouse(pos, scroll),
            Body::Text(_) | Body::Office { .. } | Body::Message(_) => {}
            #[cfg(feature = "cdp")]
            Body::Web(..) => {}
        }
    }

    fn mouse_drag(&mut self, pos: Position) {
        if self.divider.is_dragging() {
            let max = self.hits.content.right() / 2;
            if let Some(width) = self.divider.update(pos.x, 12, max)
                && !self.web_live()
            {
                self.tree_width = width;
            }
            return;
        }
        let Some(tab) = self.tabs.get_mut(self.active) else {
            return;
        };
        #[cfg(feature = "office")]
        if let Body::Office {
            view: Some(view), ..
        } = &mut tab.body
        {
            return view.drag(pos.x);
        }
        if let Body::Html(state) = &mut tab.body {
            if state.scrollbar_drag.is_dragging() {
                state.handle_scrollbar_drag(pos.y);
            } else {
                self.selection
                    .on_drag_at(pos, usize::from(state.scroll_y()));
            }
        } else if let Some(view) = tab.body.text_view() {
            match self.text_scrollbar.update(pos.y) {
                Some(top) => view.top = top,
                None => {
                    self.selection.on_drag_at(pos, view.top);
                }
            }
        }
    }

    /// Ends a drag: copies a text selection, or clicks the HTML view when the pointer never
    /// moved far enough to start one.
    fn mouse_up(&mut self, pos: Position) {
        if let Some(width) = self.divider.end() {
            self.tree_width = width;
            return;
        }
        if self.text_scrollbar.end().is_some() {
            return;
        }
        let clicked = self.selection.is_pending();
        let Some(tab) = self.tabs.get_mut(self.active) else {
            return;
        };
        let path = tab.path.clone();
        let scroll = match &mut tab.body {
            Body::Html(state) if state.scrollbar_drag.is_dragging() => {
                return state.handle_scrollbar_release();
            }
            Body::Html(state) => usize::from(state.scroll_y()),
            #[cfg(feature = "office")]
            Body::Office {
                view: Some(view), ..
            } => return view.release(),
            body => match body.text_view() {
                Some(view) => view.top,
                None => return,
            },
        };
        if self.selection.on_up_at(pos, scroll) {
            if let Some(text) = self.selection.selected_text() {
                self.copy(&text);
            }
        } else if clicked && let Body::Html(state) = &mut tab.body {
            let outcome = state.handle_mouse_click(pos.x, pos.y, &self.hits.html);
            self.on_html(outcome, path.as_deref());
        }
    }
}

/// Live pages (`Body::Web`).
impl App {
    /// F6 can show an HTML tab as a live page: built with cdp, on a pixel terminal.
    pub fn web_available(&self) -> bool {
        cfg!(feature = "cdp") && !self.text_mode && self.caps.protocol.is_pixel()
    }

    /// A live page is on screen, so the event loop polls it for frames.
    pub fn web_live(&self) -> bool {
        #[cfg(feature = "cdp")]
        if self.picker.is_none()
            && let Some(Body::Web(..)) = self.tabs.get(self.active).map(|t| &t.body)
        {
            return true;
        }
        false
    }

    /// Pauses hidden live pages and collects the visible one's newest frame and errors; true when
    /// the screen needs a redraw.
    #[cfg(feature = "cdp")]
    pub fn poll_web(&mut self) -> bool {
        let mut dirty = false;
        for (i, tab) in self.tabs.iter_mut().enumerate() {
            let Body::Web(web, _) = &mut tab.body else {
                continue;
            };
            let hidden = i != self.active || self.picker.is_some();
            if hidden || self.tree_focus {
                web.release();
            }
            web.set_paused(hidden);
            if !web.paused() {
                let (fresh, error) = web.poll();
                if let Some(err) = error {
                    self.status = sanitize_terminal_inline(&err).into();
                    dirty = true;
                }
                dirty |= fresh;
            }
        }
        dirty
    }

    /// The live page on screen, unless a popup covers it.
    #[cfg(feature = "cdp")]
    pub fn active_web(&mut self) -> Option<&mut WebView> {
        match &mut self.tabs.get_mut(self.active)?.body {
            Body::Web(web, _) if self.picker.is_none() => Some(web),
            _ => None,
        }
    }

    /// With `--mode pixel`, the active HTML tab opens as a live page.
    #[cfg(feature = "cdp")]
    fn auto_web(&mut self) {
        let rich_html = (self.tabs.get(self.active)).is_some_and(|t| {
            !t.manual_rich
                && t.failed.is_none()
                && self.pending(t).is_none()
                && matches!(&t.body, Body::Html(state) if is_html(state))
        });
        if self.prefer_web && self.web_available() && rich_html {
            self.toggle_web();
        }
    }

    #[cfg(feature = "cdp")]
    fn pending(&self, tab: &Tab) -> Option<&WebJob> {
        self.jobs
            .iter()
            .find(|j| j.tab == tab.id && j.generation == tab.generation && !j.cancel.is_cancelled())
    }

    #[cfg(feature = "cdp")]
    fn cancel_web(&mut self, index: usize) -> bool {
        let tab = &self.tabs[index];
        let Some(job) = self.pending(tab) else {
            return false;
        };
        job.cancel.cancel();
        let stamp = job.stamp;
        let tab = &mut self.tabs[index];
        tab.failed = stamp;
        tab.manual_rich = true;
        self.status.clear();
        true
    }

    #[cfg(feature = "cdp")]
    pub fn stop_web(&mut self) {
        for j in &self.jobs {
            j.cancel.cancel();
        }
        for j in self.jobs.drain(..) {
            let _ = j.worker.join();
        }
    }

    #[cfg(feature = "cdp")]
    fn start_web(
        &mut self,
        index: usize,
        source: Source,
        stamp: Option<FileStamp>,
        reload: bool,
    ) -> bool {
        if self
            .pending(&self.tabs[index])
            .is_some_and(|j| j.stamp == stamp)
        {
            return false;
        }
        self.cancel_web(index);
        self.next_id += 1;
        let (req, limit, tx) = (self.next_id, self.max_bytes, self.input.0.clone());
        let tab = &mut self.tabs[index];
        let live = tab.take_web();
        let cancel = live
            .as_ref()
            .map(|web| web.cancel.clone())
            .unwrap_or_default();
        let handle = cancel.clone();
        let worker = std::thread::spawn(move || {
            let result = if let Some(mut web) = live {
                web.session.reload_entry().map(|()| {
                    web.source = source;
                    web.reset_frame();
                    web
                })
            } else {
                WebView::open(source, limit, handle).map(Box::new)
            };
            let _ = tx.send(super::Input::Ready(req));
            result
        });
        self.jobs.push(WebJob {
            tab: tab.id,
            generation: tab.generation,
            req,
            cancel,
            stamp,
            reload,
            worker,
        });
        self.status = "Loading web page…  Esc cancel".into();
        true
    }

    #[cfg(feature = "cdp")]
    pub fn finish_web(&mut self, req: u64) -> bool {
        let Some(i) = self.jobs.iter().position(|j| j.req == req) else {
            return false;
        };
        let job = self.jobs.swap_remove(i);
        let result = job.worker.join().expect("web worker panicked");
        let Some(index) = self
            .tabs
            .iter()
            .position(|t| t.id == job.tab && t.generation == job.generation)
        else {
            return false;
        };
        if job.cancel.is_cancelled() {
            return false;
        }
        let visible = index == self.active;
        let message = match result {
            Ok(web) => {
                if job.reload {
                    let mut new = self.body(web.source.clone(), web.source.path.is_some());
                    let tab = &mut self.tabs[index];
                    carry_position(&tab.body, &mut new, &self.password, !self.tokens.is_light);
                    tab.body = new;
                    tab.stamp = job.stamp;
                    tab.generation += 1;
                }
                let tab = &mut self.tabs[index];
                tab.failed = None;
                tab.manual_rich = false;
                if let Body::Html(rich) =
                    std::mem::replace(&mut tab.body, Body::Message(String::new()))
                {
                    tab.body = Body::Web(web, rich);
                }
                String::new()
            }
            Err(err) => {
                self.tabs[index].failed = job.stamp;
                self.tabs[index].manual_rich = true;
                sanitize_terminal_inline(&format!("{err:#}")).into_owned()
            }
        };
        if visible {
            self.status = message;
        }
        visible
    }

    #[cfg(feature = "cdp")]
    fn toggle_web(&mut self) {
        let index = self.active;
        if self.cancel_web(index) {
            return;
        }
        let available = self.web_available();
        let tab = &mut self.tabs[index];
        if let Some(mut web) = tab.take_web() {
            tab.manual_rich = true;
            if let Err(err) = web.session.shutdown() {
                self.status = sanitize_terminal_inline(&format!("{err:#}")).into();
            }
            return;
        }
        let Body::Html(state) = &tab.body else { return };
        if !is_html(state) {
            return;
        }
        if !available {
            self.status = "the live page needs a Kitty, Sixel or iTerm2 terminal".into();
            return;
        }
        let mut source = Source::new(
            Some(tab.title.clone()),
            state.raw_html().as_bytes().to_vec(),
            Some(FileKind::Html),
        );
        if let Some(path) = &tab.path {
            source = source.with_path(path.clone());
            source.base_dir = path.parent().map(Path::to_path_buf);
        }
        let stamp = tab.stamp;
        self.start_web(index, source, stamp, false);
    }

    /// Sends input to the visible live page; false when the viewer handles it as usual (popup
    /// open, file browser focused, pointer outside the page).
    #[cfg(feature = "cdp")]
    fn web_event(&mut self, event: &Event) -> bool {
        if self.picker.is_none()
            && let Event::Key(key) = event
            && key.kind != KeyEventKind::Release
            && key.code == KeyCode::Esc
            && self.active < self.tabs.len()
            && self.cancel_web(self.active)
        {
            return true;
        }
        if matches!(event, Event::FocusLost)
            && let Some(web) = self.active_web()
        {
            web.release();
        }

        let (tree_focus, dividing) = (self.tree_focus, self.divider.is_dragging());
        let Some(web) = self.active_web() else {
            return false;
        };
        match event {
            Event::Key(key) if !tree_focus => {
                if key.kind != KeyEventKind::Release {
                    match web::chrome_key(*key) {
                        Some(action) => self.web_chrome(action),
                        None => web.key(*key),
                    }
                }
                true
            }
            Event::Paste(text) if !tree_focus => {
                web.paste(text);
                true
            }
            Event::Mouse(mouse)
                if (matches!(mouse.kind, MouseEventKind::Up(_)) && web.captured())
                    || (!dividing
                        && web
                            .canvas_rect()
                            .contains(Position::new(mouse.column, mouse.row))) =>
            {
                web.mouse(*mouse);
                if matches!(mouse.kind, MouseEventKind::Down(_)) {
                    self.tree_focus = false;
                }
                true
            }
            _ => false,
        }
    }

    #[cfg(feature = "cdp")]
    fn web_chrome(&mut self, action: Chrome) {
        self.status.clear();
        match action {
            Chrome::RichView => self.toggle_web(),
            Chrome::Quit => self.quit = true,
            Chrome::CloseTab => self.close_tab(),
            Chrome::NextTab => self.cycle_tab(1),
            Chrome::PrevTab => self.cycle_tab(self.tabs.len().saturating_sub(1)),
            Chrome::Tab(i) => self.activate(i),
            Chrome::OpenFiles => (self.show_tree, self.tree_focus) = (true, true),
            Chrome::ToggleFiles => {
                self.show_tree = !self.show_tree;
                self.tree_focus = self.show_tree;
            }
            Chrome::Theme => {
                self.picker = Some(ThemePickerState::new(self.catalog.clone(), &self.theme_id));
            }
            // stdin has no file to re-read: the page reloads its own text.
            Chrome::Reload => {
                self.reload(self.active, true);
            }
            Chrome::Browser => {
                let path = self.tabs.get(self.active).and_then(|t| t.path.clone());
                if path.is_some() {
                    self.open_local(path.as_deref());
                }
            }
        }
    }
}

/// Whether a rich view shows HTML (not Markdown).
pub fn is_html(state: &HtmlPreviewState) -> bool {
    state.session.source_kind() == SourceKind::Html
}

#[cfg(feature = "cdp")]
impl Tab {
    fn take_web(&mut self) -> Option<Box<WebView>> {
        if !matches!(self.body, Body::Web(..)) {
            return None;
        }
        let Body::Web(mut web, rich) =
            std::mem::replace(&mut self.body, Body::Message(String::new()))
        else {
            unreachable!()
        };
        web.release();
        self.body = Body::Html(rich);
        Some(web)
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
fn carry_position(old: &Body, new: &mut Body, password: &str, dark: bool) {
    match (old, new) {
        (Body::Text(o), Body::Text(n)) => n.restore(o),
        #[cfg(feature = "office")]
        (Body::Office { view: Some(o), .. }, Body::Office { view: Some(n), .. }) => n.restore(o),
        (Body::Html(o), Body::Html(n)) => {
            n.set_mode(o.mode());
            n.set_search_query(o.search_query());
            n.set_scroll_y(o.scroll_y());
        }
        (Body::Visual(o), Body::Visual(n)) => {
            let (count, title) = (n.state.count, n.state.title.clone());
            n.state
                .set_current(o.state.index.min(count.saturating_sub(1)), count, title);
            n.state.fit_mode = o.state.fit_mode;
            if let Some((old, _)) = &o.text
                && n.is_pdf()
            {
                if n.text.is_none()
                    && let Err(err) = n.extract(password, dark)
                {
                    n.state
                        .set_error(Some(format!("Cannot extract PDF text: {err:#}")));
                }
                if let Some((view, _)) = &mut n.text {
                    view.restore(old);
                }
            }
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
    /// Fits the current page to `area` once the worker has rendered it. PDF pages render at
    /// `dpi` scaled by the zoom.
    fn prepare(
        &mut self,
        area: Rect,
        caps: TerminalGraphicsCaps,
        bg: (u8, u8, u8),
        dpi: f32,
        renderer: &mut Renderer,
    ) {
        if self.text.is_some() {
            return;
        }
        let page = self.state.index;
        let dpi = match self.source.kind {
            FileKind::Pdf => dpi * f32::from(self.state.zoom_pct) / 100.0,
            _ => dpi,
        };
        let wanted = (self.id, page, dpi.to_bits());
        if self.png.as_ref().is_none_or(|(k, _)| *k != wanted) {
            self.rendered = None;
            let png = match renderer.page(&self.source, wanted, self.state.count) {
                None => return self.state.set_loading(true),
                Some(Ok(r)) => {
                    encode_png_rgba_fast(&r.rgba, r.width, r.height).map_err(|e| format!("{e:#}"))
                }
                Some(Err(err)) => Err(err),
            };
            self.state.set_loading(false);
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
            "preview:{}:{page}:{}:{}x{}:{}:{:?}:{:?}:{}",
            self.id,
            self.state.zoom_pct,
            area.width,
            area.height,
            caps.protocol.label(),
            bg,
            caps.cell_px,
            caps.cell_px_exact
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

    fn extract(&mut self, password: &str, dark: bool) -> Result<()> {
        let (text, starts) = pdf_text(&self.source, password)?;
        let source = Source::new(None, text.into_bytes(), Some(FileKind::Text));
        let mut view = TextView::new(source, dark)?;
        view.top = starts.get(self.state.index).copied().unwrap_or(0);
        self.text = Some((Box::new(view), starts));
        Ok(())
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
            KeyCode::F(6) => {
                if self.text.take().is_none()
                    && let Err(err) = self.extract(password, dark)
                {
                    self.state
                        .set_error(Some(format!("Cannot extract PDF text: {err:#}")));
                }
            }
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
        if let Some((view, starts)) = &mut self.text
            && let Some(&line) = starts.get(self.state.index)
        {
            view.top = view.start(line);
        }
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
            width: 0,
            starts: vec![],
            pretty: true,
            search: Search::default(),
        };
        view.rehighlight(dark);
        Ok(view)
    }

    pub fn is_json(&self) -> bool {
        self.source.kind == FileKind::Json
    }

    fn restore(&mut self, old: &Self) {
        if !old.pretty && self.is_json() {
            self.key(KeyCode::Char('p').into(), 1);
        }
        self.left = old.left;
        self.wrap = old.wrap;
        self.reflow(old.width);
        let (line, offset) = old.position();
        self.top = (self.start(line) + offset).min(self.start(line + 1).saturating_sub(1));
        self.search.query.clone_from(&old.search.query);
        self.search.hits = code_data::search_lines(&self.lines, &self.search.query);
        self.search.current = old
            .search
            .current
            .min(self.search.hits.len().saturating_sub(1));
    }

    // Prefix sums map logical lines (including PDF headers) to display rows.
    pub fn total(&self) -> usize {
        self.starts.last().copied().unwrap_or(self.lines.len())
    }
    fn start(&self, line: usize) -> usize {
        self.starts
            .get(line)
            .copied()
            .unwrap_or(line.min(self.lines.len()))
    }
    pub fn position(&self) -> (usize, usize) {
        if self.starts.is_empty() {
            return (self.top, 0);
        }
        let line = self
            .starts
            .partition_point(|&r| r <= self.top)
            .saturating_sub(1);
        (line, self.top - self.start(line))
    }
    pub fn reflow(&mut self, width: usize) {
        if self.width == width && self.wrap != self.starts.is_empty() {
            return;
        }
        let (line, offset) = self.position();
        self.width = width;
        self.starts.clear();
        if self.wrap {
            self.starts.push(0);
            for s in &self.lines {
                self.starts
                    .push(self.total() + super::view::row_count(s, width.max(1)));
            }
        }
        self.top = (self.start(line) + offset).min(self.start(line + 1).saturating_sub(1));
    }

    fn show_match(&mut self, line: usize) {
        self.top = self.start(line);
        if self.wrap {
            let text = self.lines[line].to_lowercase();
            if let Some((i, c)) = text.match_indices(&self.search.query.to_lowercase()).next() {
                let end = i + c.chars().next().map_or(0, char::len_utf8);
                self.top += super::view::row_count(&text[..end], self.width.max(1)) - 1;
                self.top = self.top.min(self.start(line + 1) - 1);
            }
        }
    }

    fn rehighlight(&mut self, dark: bool) {
        self.dark = dark;
        self.highlighter = (!self.extension.is_empty())
            .then(|| Highlighter::new(&self.extension, dark))
            .flatten();
    }

    fn key(&mut self, key: KeyEvent, height: usize) {
        let last = self.total().saturating_sub(1);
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
                self.reflow(self.width);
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
                    self.starts.clear();
                    self.reflow(self.width);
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
                    .position(|&l| self.start(l) >= self.top)
                    .unwrap_or(0);
                if let Some(&line) = self.search.hits.get(self.search.current) {
                    self.show_match(line);
                }
            }
            _ => {}
        }
    }

    fn scroll(&mut self, rows: isize) {
        self.top = (self.top.saturating_add_signed(rows)).min(self.total().saturating_sub(1));
    }

    fn jump(&mut self, step: isize) {
        let n = self.search.hits.len();
        if n == 0 {
            return;
        }
        self.search.current = (self.search.current as isize + step).rem_euclid(n as isize) as usize;
        self.show_match(self.search.hits[self.search.current]);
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

#[cfg(all(test, feature = "cdp"))]
mod web_tests {
    use super::*;
    use crate::cli::Cli;
    use clap::Parser;

    #[test]
    fn cancelled_and_stale_web_jobs_cannot_commit_or_retry_a_failed_stamp() {
        let mut app = App::new(&Cli::try_parse_from(["preview"]).unwrap().tui).unwrap();
        app.open_piped(
            Source::new(None, b"<p>old".to_vec(), Some(FileKind::Html)),
            None,
        );
        let stamp = Some(FileStamp {
            len: 12,
            modified: None,
        });
        let job = |req, generation| WebJob {
            tab: app.tabs[0].id,
            generation,
            req,
            stamp,
            reload: true,
            cancel: Default::default(),
            worker: std::thread::spawn(|| anyhow::bail!("failed load")),
        };
        app.jobs = vec![job(42, 0), job(43, 1)];
        assert!(!app.finish_web(43));
        assert!(!app.finish_web(99));
        let source = Source::new(None, b"new".to_vec(), Some(FileKind::Html));
        assert!(!app.start_web(0, source, stamp, true));
        app.handle_event(Event::Key(KeyCode::Esc.into()));
        assert!(app.jobs[0].cancel.is_cancelled());
        assert!(!app.finish_web(42));
        assert_eq!(app.tabs[0].generation, 0);
        let tab = app.tabs[0].id;
        app.jobs.push(WebJob {
            tab,
            generation: 0,
            req: 44,
            stamp,
            reload: true,
            cancel: Default::default(),
            worker: std::thread::spawn(|| anyhow::bail!("failed load")),
        });
        assert!(app.finish_web(44));
        assert_eq!(app.tabs[0].failed, stamp);
        assert_eq!(app.tabs[0].stamp, None);
        assert!(matches!(&app.tabs[0].body,Body::Html(state) if state.raw_html()=="<p>old"));
        assert!(app.status.contains("failed load"));
    }
}
