//! Offline, no-JS pixel CSS/layout/image rendering for HTML and Markdown via Blitz.

use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use anyhow::{Result, bail};
use anyrender::{AntiAliasing, PaintScene as _, render_to_buffer};
use anyrender_vello_cpu::VelloCpuImageRenderer;
use bitefoundry_html::markdown_to_html_document;
use bitefoundry_runtime::path_scope::{PathScope, check_unlinked};
use blitz_dom::{
    DocumentConfig, ElementData, NodeData, NodeId, Point, QualName, local_name, ns, util::Color,
};
use blitz_html::HtmlDocument;
use blitz_paint::paint_scene;
use blitz_traits::net::{Bytes, NetHandler, NetProvider, Request};
use blitz_traits::shell::{ColorScheme, Viewport};
use data_url::DataUrl;
use peniko::Fill;
use peniko::kurbo::Rect;
use roxmltree::{Document as XmlDocument, Error as XmlError, ParsingOptions};
use url::Url;

use crate::image_svg::{MAX_DECODED_RGBA_BYTES, check_pixel_budget, check_raster_rgba_bytes};
use crate::{FileKind, RenderedPage, Source, io};

/// Default CSS viewport width for paginated CLI/MCP HTML and Markdown renders.
pub const DEFAULT_HTML_WIDTH_PX: u32 = 1024;
/// Default CSS viewport height for paginated CLI/MCP HTML and Markdown renders.
pub const DEFAULT_HTML_HEIGHT_PX: u32 = 768;
/// Raw (encoded/compressed) per-asset byte limit.
pub const MAX_SUBRESOURCE_BYTES: u64 = 32 * 1024 * 1024;
/// Raw (encoded/compressed) cumulative subresource byte limit per document.
pub const MAX_TOTAL_SUBRESOURCE_BYTES: u64 = 128 * 1024 * 1024;
/// Cumulative decoded RGBA8 byte limit for cached raster images per document.
pub const MAX_TOTAL_DECODED_RASTER_BYTES: u64 = MAX_DECODED_RGBA_BYTES;

/// Maximum `resolve` passes to drain follow-up synchronous fetches (e.g. style images).
const MAX_RESOLVE_PASSES: usize = 16;

/// Physical render target and styling context for [`HtmlEngine`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HtmlViewport {
    /// Physical canvas width in pixels (matching `blitz_traits::shell::Viewport::new`).
    pub width: u32,
    /// Physical canvas height in pixels (matching `blitz_traits::shell::Viewport::new`).
    pub height: u32,
    pub scale: f32,
    pub dark: bool,
    pub bg: [u8; 3],
}

/// One rendered viewport slice of an HTML or Markdown document.
#[derive(Debug, Clone)]
pub struct HtmlPage {
    pub page: RenderedPage,
    /// Document height in CSS (logical) pixels: `max(layout.size.height, root.scroll_height()).ceil()`.
    pub content_height: u32,
    /// CSS vertical scroll offset actually applied to `set_viewport_scroll`.
    pub applied_scroll_y: u32,
}

/// Parsed, resolved HTML/Markdown document retained on a single thread across scrolls and resizes.
pub struct HtmlEngine {
    doc: HtmlDocument,
    net: Arc<LocalNet>,
    viewport: HtmlViewport,
    content_height: u32,
}

impl HtmlEngine {
    /// Parses `source`, strips disallowed inline SVG `data:`/`raw-text` payloads, and resolves it.
    pub fn open(source: &Source, viewport: HtmlViewport) -> Result<Self> {
        validate_viewport(viewport)?;
        let (scope, base_url) = match local_scope(source.base_dir.as_deref()) {
            Some((scope, url)) => (Some(scope), Some(url)),
            None => (None, None),
        };
        let net = Arc::new(LocalNet::new(scope));
        let raw = source.text();
        let owned_html;
        let html: &str = if source.kind == FileKind::Markdown {
            owned_html = markdown_html(source.name.as_deref(), &raw, viewport.dark);
            &owned_html
        } else {
            &raw
        };
        let mut doc = HtmlDocument::from_html(
            html,
            DocumentConfig {
                base_url,
                net_provider: Some(Arc::clone(&net) as Arc<dyn NetProvider>),
                viewport: Some(to_blitz_viewport(viewport)),
                html_parser_provider: None,
                ..Default::default()
            },
        );
        sanitize_inline_svgs(&mut doc);
        let mut engine = Self {
            doc,
            net,
            viewport,
            content_height: 0,
        };
        engine.resolve_until_idle()?;
        Ok(engine)
    }

    /// Document height in CSS (logical) pixels.
    pub fn content_height(&self) -> u32 {
        self.content_height
    }

    /// Renders `viewport` at CSS `scroll_y`. When `clamp` is true (TUI), `scroll_y` is clamped to
    /// the document's scrollable range and returned in [`HtmlPage::applied_scroll_y`].
    ///
    /// Callers must call [`HtmlEngine::open`] again when `viewport.dark` changes.
    pub fn render_at(
        &mut self,
        viewport: HtmlViewport,
        scroll_y: u32,
        clamp: bool,
    ) -> Result<HtmlPage> {
        validate_viewport(viewport)?;
        if viewport.width != self.viewport.width
            || viewport.height != self.viewport.height
            || viewport.scale.to_bits() != self.viewport.scale.to_bits()
        {
            self.doc.set_viewport(to_blitz_viewport(viewport));
            self.viewport = viewport;
            self.resolve_until_idle()?;
        } else {
            self.viewport.bg = viewport.bg;
        }
        let applied_scroll_y = if clamp {
            let logical_h = (f64::from(viewport.height) / f64::from(viewport.scale)).max(1.0);
            let max_scroll = (f64::from(self.content_height) - logical_h).max(0.0).ceil() as u32;
            scroll_y.min(max_scroll)
        } else {
            scroll_y
        };
        self.doc.set_viewport_scroll(Point {
            x: 0.0,
            y: f64::from(applied_scroll_y),
        });
        let [r, g, b] = viewport.bg;
        let bg = Color::from_rgb8(r, g, b);
        let rgba = render_to_buffer::<VelloCpuImageRenderer, _>(
            |scene| {
                scene.fill(
                    Fill::NonZero,
                    Default::default(),
                    bg,
                    Default::default(),
                    &Rect::new(
                        0.0,
                        0.0,
                        f64::from(viewport.width),
                        f64::from(viewport.height),
                    ),
                    AntiAliasing::Enabled,
                );
                paint_scene(
                    scene,
                    &mut self.doc,
                    f64::from(viewport.scale),
                    viewport.width,
                    viewport.height,
                    0,
                    0,
                );
            },
            viewport.width,
            viewport.height,
        );
        Ok(HtmlPage {
            page: RenderedPage {
                width: viewport.width,
                height: viewport.height,
                rgba,
            },
            content_height: self.content_height,
            applied_scroll_y,
        })
    }

    fn resolve_until_idle(&mut self) -> Result<()> {
        for _ in 0..MAX_RESOLVE_PASSES {
            let _ = self.net.take_delivered();
            self.doc.resolve(0.0);
            if self.net.delivered.load(Ordering::SeqCst) == 0
                && !self.doc.has_pending_critical_resources()
            {
                self.content_height = measure_content_height(&self.doc);
                return Ok(());
            }
        }
        bail!("HTML resource resolution did not settle")
    }
}

/// Renders one 0-based `1024x768` CSS px page of `source` at `dpi / 96` scale on a white canvas.
pub fn render_page(source: &Source, page: usize, dpi: f32) -> Result<RenderedPage> {
    let scale = dpi / 96.0;
    let width = (DEFAULT_HTML_WIDTH_PX as f32 * scale).round().max(1.0) as u32;
    let height = (DEFAULT_HTML_HEIGHT_PX as f32 * scale).round().max(1.0) as u32;
    let viewport = HtmlViewport {
        width,
        height,
        scale,
        dark: false,
        bg: [255, 255, 255],
    };
    let mut engine = HtmlEngine::open(source, viewport)?;
    let total_pages = engine
        .content_height()
        .div_ceil(DEFAULT_HTML_HEIGHT_PX)
        .max(1) as usize;
    if page >= total_pages {
        bail!("page {} out of range ({total_pages} page(s))", page + 1);
    }
    let scroll_y = u32::try_from(page)
        .unwrap_or(u32::MAX)
        .saturating_mul(DEFAULT_HTML_HEIGHT_PX);
    Ok(engine.render_at(viewport, scroll_y, false)?.page)
}

fn validate_viewport(viewport: HtmlViewport) -> Result<()> {
    check_pixel_budget(viewport.width, viewport.height)?;
    if !(viewport.scale.is_finite() && viewport.scale > 0.0) {
        bail!("HTML viewport scale must be finite and positive");
    }
    Ok(())
}

fn to_blitz_viewport(viewport: HtmlViewport) -> Viewport {
    let scheme = if viewport.dark {
        ColorScheme::Dark
    } else {
        ColorScheme::Light
    };
    Viewport::new(viewport.width, viewport.height, viewport.scale, scheme)
}

fn measure_content_height(doc: &HtmlDocument) -> u32 {
    doc.try_root_element().map_or(0, |root| {
        let h = root.final_layout().size.height.max(root.scroll_height());
        if h.is_finite() && h > 0.0 {
            h.ceil() as u32
        } else {
            0
        }
    })
}

fn is_unc_path(path: &Path) -> bool {
    #[cfg(windows)]
    {
        use std::path::Prefix;
        matches!(
            path.components().next(),
            Some(Component::Prefix(p))
                if matches!(p.kind(), Prefix::UNC(..) | Prefix::VerbatimUNC(..))
        )
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        false
    }
}

fn is_drive_only_file_url(url: &Url) -> bool {
    #[cfg(windows)]
    {
        url.path_segments()
            .is_none_or(|mut s| s.next().is_none() || s.next().is_none())
    }
    #[cfg(not(windows))]
    {
        let _ = url;
        false
    }
}

fn local_scope(base_dir: Option<&Path>) -> Option<(PathScope, String)> {
    let dir = base_dir?;
    if !dir.is_absolute()
        || dir.components().any(|c| matches!(c, Component::ParentDir))
        || io::reject_unsafe_windows_path(dir).is_err()
        || is_unc_path(dir)
    {
        return None;
    }
    let url = Url::from_directory_path(dir).ok()?;
    if url.host().is_some() || is_drive_only_file_url(&url) {
        return None;
    }
    // On Windows, `Url::from_directory_path` strips `\\?\` (`Prefix::VerbatimDisk`), so
    // round-tripping through `to_file_path` aligns `PathScope::raw_root()` with decoded requests.
    let url_root = url.to_file_path().ok()?;
    let scope = PathScope::new(&url_root, true).ok()?;
    scope.raw_root()?;
    Some((scope, url.to_string()))
}

/// Pure lexical check for a `file:` URL against `raw_root` (performs no filesystem calls).
fn lexical_local_file_path(url: &Url, raw_root: &Path) -> Option<PathBuf> {
    if url.scheme() != "file" || url.host().is_some() || is_drive_only_file_url(url) {
        return None;
    }
    let path = url.to_file_path().ok()?;
    if !path.is_absolute()
        || is_unc_path(&path)
        || io::reject_unsafe_windows_path(&path).is_err()
        || path.components().any(|c| matches!(c, Component::ParentDir))
        || !path.starts_with(raw_root)
    {
        return None;
    }
    Some(path)
}

struct LocalNet {
    scope: Option<PathScope>,
    raw_cap: u64,
    total_raw_cap: u64,
    total_rgba_cap: u64,
    raw_bytes: AtomicU64,
    decoded_raster_bytes: AtomicU64,
    delivered: AtomicUsize,
    #[cfg(test)]
    fetches: AtomicUsize,
}

impl LocalNet {
    fn new(scope: Option<PathScope>) -> Self {
        Self {
            scope,
            raw_cap: MAX_SUBRESOURCE_BYTES,
            total_raw_cap: MAX_TOTAL_SUBRESOURCE_BYTES,
            total_rgba_cap: MAX_TOTAL_DECODED_RASTER_BYTES,
            raw_bytes: AtomicU64::new(0),
            decoded_raster_bytes: AtomicU64::new(0),
            delivered: AtomicUsize::new(0),
            #[cfg(test)]
            fetches: AtomicUsize::new(0),
        }
    }

    fn take_delivered(&self) -> usize {
        self.delivered.swap(0, Ordering::SeqCst)
    }

    fn reject(&self, raw_url: String, handler: Box<dyn NetHandler>) {
        // Sending empty bytes clears `pending_critical_resources` (StylesheetHandler) and also
        // triggers `ImageHandler::parse` to fail so `pending_images` removes the URL.
        self.delivered.fetch_add(1, Ordering::SeqCst);
        handler.bytes(raw_url, Bytes::new());
    }

    fn load_bytes(&self, url: &Url, raw_url: &str, remaining_raw: u64) -> Option<Vec<u8>> {
        match url.scheme() {
            "file" => {
                let scope = self.scope.as_ref()?;
                let raw_root = scope.raw_root()?;
                let path = lexical_local_file_path(url, raw_root)?;
                check_unlinked(&path, Some(raw_root)).ok()?;
                let resolved = scope.resolve(&path, true).ok()?;
                io::read_regular_bounded(&resolved, remaining_raw, true).ok()
            }
            "data" => decode_data_url_bounded(raw_url, remaining_raw),
            _ => None,
        }
    }
}

impl NetProvider for LocalNet {
    fn fetch(&self, _doc_id: usize, request: Request, handler: Box<dyn NetHandler>) {
        #[cfg(test)]
        self.fetches.fetch_add(1, Ordering::SeqCst);
        let raw_url = request.url.to_string();
        let used_raw = self.raw_bytes.load(Ordering::SeqCst);
        let remaining_raw = self
            .total_raw_cap
            .saturating_sub(used_raw)
            .min(self.raw_cap);
        if remaining_raw == 0 {
            return self.reject(raw_url, handler);
        }
        let Some(bytes) = self.load_bytes(&request.url, &raw_url, remaining_raw) else {
            return self.reject(raw_url, handler);
        };
        if bytes.starts_with(&[0x1f, 0x8b]) || bytes.starts_with(b"wOFF") {
            return self.reject(raw_url, handler);
        }
        let Ok(rgba) = check_raster_rgba_bytes(&bytes) else {
            return self.reject(raw_url, handler);
        };
        if let Some(n) = rgba {
            let used_rgba = self.decoded_raster_bytes.load(Ordering::SeqCst);
            if used_rgba
                .checked_add(n)
                .is_none_or(|sum| sum > self.total_rgba_cap)
            {
                return self.reject(raw_url, handler);
            }
        } else if let Ok(text) = std::str::from_utf8(&bytes)
            && !svg_xml_is_safe(text)
        {
            return self.reject(raw_url, handler);
        }
        // Deduct before invoking `handler.bytes` so synchronous `@import`/`@font-face` fetches see
        // the updated remaining budget.
        self.raw_bytes
            .fetch_add(bytes.len() as u64, Ordering::SeqCst);
        if let Some(n) = rgba {
            self.decoded_raster_bytes.fetch_add(n, Ordering::SeqCst);
        }
        self.delivered.fetch_add(1, Ordering::SeqCst);
        handler.bytes(raw_url, Bytes::from(bytes));
    }
}

fn decode_data_url_bounded(raw_url: &str, max_bytes: u64) -> Option<Vec<u8>> {
    let parsed = DataUrl::process(raw_url).ok()?;
    let mut out = Vec::new();
    parsed
        .decode(|chunk| {
            let next = (out.len() as u64).checked_add(chunk.len() as u64);
            if next.is_none_or(|n| n > max_bytes) {
                return Err(());
            }
            out.extend_from_slice(chunk);
            Ok(())
        })
        .ok()?;
    Some(out)
}

fn matches_svg_image_tag(name: &str) -> bool {
    name.eq_ignore_ascii_case("image") || name.eq_ignore_ascii_case("feimage")
}

fn is_html_raw_text(el: &ElementData) -> bool {
    el.name.ns == ns!(html)
        && matches!(
            el.name.local.as_ref(),
            "style" | "script" | "xmp" | "iframe" | "noembed" | "noframes" | "plaintext"
        )
}

fn inside_svg(doc: &HtmlDocument, mut id: NodeId) -> bool {
    while let Some(parent) = doc.get_node(id).and_then(|n| n.parent) {
        if doc
            .get_node(parent)
            .and_then(|n| n.element_data())
            .is_some_and(|el| el.name.local == local_name!("svg"))
        {
            return true;
        }
        id = parent;
    }
    false
}

fn escape_xml_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(ch),
        }
    }
    out
}

/// Removes `data:` `href`/`xlink:href` on `<image>`/`<feImage>` inside `<svg>`, escapes HTML
/// raw-text nodes that `svg_source()` writes verbatim, and drops children of any `<svg>` whose
/// serialized XML still fails [`svg_xml_is_safe`].
fn sanitize_inline_svgs(doc: &mut HtmlDocument) {
    let mut strip_attrs: Vec<(NodeId, QualName)> = Vec::new();
    let mut escape_texts: Vec<(NodeId, String)> = Vec::new();
    let mut svg_ids: Vec<NodeId> = Vec::new();

    for (id, node) in doc.tree().iter() {
        if let Some(el) = node.element_data() {
            if el.name.local == local_name!("svg") {
                svg_ids.push(id);
            }
            if inside_svg(doc, id) && matches_svg_image_tag(el.name.local.as_ref()) {
                for attr in el.attrs() {
                    if attr.name.local == local_name!("href")
                        && DataUrl::process(&attr.value).is_ok()
                    {
                        strip_attrs.push((id, attr.name.clone()));
                    }
                }
            }
        } else if let NodeData::Text(text) = &node.data
            && inside_svg(doc, id)
            && text.content.contains(['&', '<', '>'])
            && node
                .parent
                .and_then(|p| doc.get_node(p))
                .and_then(|p| p.element_data())
                .is_some_and(is_html_raw_text)
        {
            escape_texts.push((id, escape_xml_text(&text.content)));
        }
    }

    if !strip_attrs.is_empty() || !escape_texts.is_empty() {
        let mut mutr = doc.mutate();
        for (id, name) in strip_attrs {
            mutr.clear_attribute(id, name);
        }
        for (id, escaped) in escape_texts {
            mutr.set_node_text(id, &escaped);
        }
    }

    let mut drop_children: Vec<NodeId> = Vec::new();
    for svg_id in svg_ids {
        if let Some(node) = doc.get_node(svg_id)
            && !svg_xml_is_safe(&node.svg_source())
        {
            drop_children.extend(node.children.iter().copied());
        }
    }
    if !drop_children.is_empty() {
        let mut mutr = doc.mutate();
        for child in drop_children {
            mutr.remove_node(child);
        }
    }
}

/// Returns `false` when `text` is an SVG with a custom `<!ENTITY` declaration (or malformed DTD
/// subset) or an `<image>`/`<feImage>` `href`/`xlink:href` carrying a `data:` URL.
fn svg_xml_is_safe(text: &str) -> bool {
    let no_dtd = ParsingOptions {
        allow_dtd: false,
        ..Default::default()
    };
    match XmlDocument::parse_with_options(text, no_dtd) {
        Ok(xml) => !svg_has_data_href(&xml),
        Err(XmlError::DtdDetected) => {
            if doctype_has_entity_or_invalid(text) {
                return false;
            }
            let with_dtd = ParsingOptions {
                allow_dtd: true,
                ..Default::default()
            };
            match XmlDocument::parse_with_options(text, with_dtd) {
                Ok(xml) => !svg_has_data_href(&xml),
                Err(_) => true,
            }
        }
        Err(_) => true,
    }
}

fn svg_has_data_href(doc: &XmlDocument<'_>) -> bool {
    doc.descendants().any(|n| {
        n.is_element()
            && n.tag_name().name().eq_ignore_ascii_case("svg")
            && n.descendants().any(|child| {
                child.is_element()
                    && matches_svg_image_tag(child.tag_name().name())
                    && child
                        .attributes()
                        .any(|a| a.name() == "href" && DataUrl::process(a.value()).is_ok())
            })
    })
}

/// Scans the XML prolog and `<!DOCTYPE ...>` internal subset without expanding entities.
/// Returns `true` if a `<!ENTITY` declaration appears or the DTD cannot be scanned cleanly.
fn doctype_has_entity_or_invalid(text: &str) -> bool {
    let mut b = text.strip_prefix('\u{feff}').unwrap_or(text).as_bytes();
    let skip_ws = |s: &mut &[u8]| {
        while let Some(&c) = s.first() {
            if matches!(c, b' ' | b'\t' | b'\r' | b'\n') {
                *s = &s[1..];
            } else {
                break;
            }
        }
    };
    let skip_until = |s: &mut &[u8], needle: &[u8]| -> bool {
        if let Some(pos) = s.windows(needle.len()).position(|w| w == needle) {
            *s = &s[pos + needle.len()..];
            true
        } else {
            false
        }
    };
    let skip_quoted = |s: &mut &[u8]| -> bool {
        let Some(&quote) = s.first().filter(|&&c| c == b'"' || c == b'\'') else {
            return false;
        };
        *s = &s[1..];
        let Some(end) = s.iter().position(|&c| c == quote) else {
            *s = &[];
            return false;
        };
        *s = &s[end + 1..];
        true
    };

    loop {
        skip_ws(&mut b);
        if b.starts_with(b"<?") {
            if !skip_until(&mut b, b"?>") {
                return true;
            }
        } else if b.starts_with(b"<!--") {
            if !skip_until(&mut b, b"-->") {
                return true;
            }
        } else if b.starts_with(b"<!DOCTYPE") {
            b = &b[b"<!DOCTYPE".len()..];
            break;
        } else {
            return true;
        }
    }

    // Scan `<!DOCTYPE ...` header until `>` (no subset) or `[` (internal subset).
    loop {
        match b.first().copied() {
            None => return true,
            Some(b'>') => return false,
            Some(b'[') => {
                b = &b[1..];
                break;
            }
            Some(b'"' | b'\'') => {
                if !skip_quoted(&mut b) {
                    return true;
                }
            }
            Some(_) => b = &b[1..],
        }
    }

    // Scan internal subset `[...]` until `]`.
    loop {
        skip_ws(&mut b);
        if b.is_empty() {
            return true;
        }
        if b.starts_with(b"]") {
            return false;
        }
        if b.starts_with(b"<!ENTITY") {
            return true;
        }
        if b.starts_with(b"<!--") {
            if !skip_until(&mut b, b"-->") {
                return true;
            }
        } else if b.starts_with(b"<?") {
            if !skip_until(&mut b, b"?>") {
                return true;
            }
        } else if b.starts_with(b"<!") {
            b = &b[2..];
            loop {
                match b.first().copied() {
                    None => return true,
                    Some(b'>') => {
                        b = &b[1..];
                        break;
                    }
                    Some(b'"' | b'\'') => {
                        if !skip_quoted(&mut b) {
                            return true;
                        }
                    }
                    Some(_) => b = &b[1..],
                }
            }
        } else {
            return true;
        }
    }
}

fn markdown_html(title: Option<&str>, raw_md: &str, dark: bool) -> String {
    let css = if dark { MD_DARK_CSS } else { MD_LIGHT_CSS };
    markdown_to_html_document(title, raw_md).replacen("</head>", &format!("{css}</head>"), 1)
}

const MD_DARK_CSS: &str = r#"<style>
:root { color-scheme: dark; }
html, body { background: transparent; color: #e2e6f3; margin: 0 auto; padding: 28px 40px; max-width: 860px; font-family: "Malgun Gothic", "Apple SD Gothic Neo", "Noto Sans CJK KR", "Segoe UI", system-ui, -apple-system, sans-serif; font-size: 15px; line-height: 1.65; }
h1, h2, h3, h4, h5, h6 { color: #f8fafc; margin-top: 1.4em; margin-bottom: 0.5em; line-height: 1.3; }
h1 { font-size: 28px; border-bottom: 1px solid #2e354d; padding-bottom: 8px; margin-top: 0; }
h2 { font-size: 21px; border-bottom: 1px solid #252b40; padding-bottom: 4px; }
a, a:visited { color: #7dd3fc; }
code { font-family: "Cascadia Mono", Consolas, ui-monospace, monospace; background: rgba(148, 163, 184, 0.16); color: #bae6fd; padding: 2px 6px; border-radius: 4px; font-size: 13px; }
pre { background: rgba(15, 23, 42, 0.55); border: 1px solid #2e354d; border-radius: 8px; padding: 14px 18px; overflow-x: auto; color: #e2e8f0; }
pre code { background: transparent; color: inherit; padding: 0; }
blockquote { margin: 16px 0; padding: 10px 16px; border-left: 4px solid #60a5fa; background: rgba(59, 130, 246, 0.12); color: #cbd5e1; border-radius: 0 6px 6px 0; }
table { border-collapse: collapse; width: 100%; margin: 16px 0; }
th, td { border: 1px solid #2e354d; padding: 8px 12px; text-align: left; color: #e2e6f3; }
th { background: rgba(148, 163, 184, 0.14); color: #f8fafc; font-weight: 600; }
hr { border: 0; border-top: 1px solid #2e354d; margin: 20px 0; }
.frontmatter { background: rgba(148, 163, 184, 0.10); border: 1px solid #2e354d; border-radius: 6px; padding: 10px 16px; margin-bottom: 18px; color: #cbd5e1; }
.frontmatter dt { color: #f1f5f9; font-weight: 600; }
.frontmatter dd { color: #cbd5e1; margin: 0; }
img { max-width: 100%; height: auto; }
</style>"#;

const MD_LIGHT_CSS: &str = r#"<style>
:root { color-scheme: light; }
html, body { background: transparent; color: #1f2328; margin: 0 auto; padding: 28px 40px; max-width: 860px; font-family: "Malgun Gothic", "Apple SD Gothic Neo", "Noto Sans CJK KR", "Segoe UI", system-ui, -apple-system, sans-serif; font-size: 15px; line-height: 1.65; }
h1, h2, h3, h4, h5, h6 { color: #0f172a; margin-top: 1.4em; margin-bottom: 0.5em; line-height: 1.3; }
h1 { font-size: 28px; border-bottom: 1px solid #d0d7de; padding-bottom: 8px; margin-top: 0; }
h2 { font-size: 21px; border-bottom: 1px solid #e2e8f0; padding-bottom: 4px; }
a, a:visited { color: #0969da; }
code { font-family: "Cascadia Mono", Consolas, ui-monospace, monospace; background: rgba(175, 184, 193, 0.25); color: #1f2328; padding: 2px 6px; border-radius: 4px; font-size: 13px; }
pre { background: #f6f8fa; border: 1px solid #d0d7de; border-radius: 8px; padding: 14px 18px; overflow-x: auto; color: #1f2328; }
pre code { background: transparent; color: inherit; padding: 0; }
blockquote { margin: 16px 0; padding: 10px 16px; border-left: 4px solid #0969da; background: #f6f8fa; color: #57606a; border-radius: 0 6px 6px 0; }
table { border-collapse: collapse; width: 100%; margin: 16px 0; }
th, td { border: 1px solid #d0d7de; padding: 8px 12px; text-align: left; color: #1f2328; }
th { background: #f6f8fa; color: #0f172a; font-weight: 600; }
hr { border: 0; border-top: 1px solid #d0d7de; margin: 20px 0; }
.frontmatter { background: #f6f8fa; border: 1px solid #d0d7de; border-radius: 6px; padding: 10px 16px; margin-bottom: 18px; color: #57606a; }
.frontmatter dt { color: #0f172a; font-weight: 600; }
.frontmatter dd { color: #57606a; margin: 0; }
img { max-width: 100%; height: auto; }
</style>"#;

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use blitz_traits::net::Bytes;
    use image::ImageEncoder as _;

    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        static N: AtomicUsize = AtomicUsize::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("preview-html-px-{}-{tag}-{n}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn png_bytes(width: u32, height: u32, rgba: [u8; 4]) -> Vec<u8> {
        let img = image::RgbaImage::from_pixel(width, height, image::Rgba(rgba));
        let mut out = Vec::new();
        image::codecs::png::PngEncoder::new(&mut out)
            .write_image(&img, width, height, image::ExtendedColorType::Rgba8)
            .unwrap();
        out
    }

    /// Minimal valid PNG containing only signature + IHDR + IEND (no pixel decompression payload).
    fn png_header(width: u32, height: u32, bit_depth: u8, color_type: u8) -> Vec<u8> {
        let mut ihdr = Vec::with_capacity(13);
        ihdr.extend_from_slice(&width.to_be_bytes());
        ihdr.extend_from_slice(&height.to_be_bytes());
        ihdr.extend_from_slice(&[bit_depth, color_type, 0, 0, 0]);
        let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
        fn push_chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
            let mut crc: u32 = 0xffff_ffff;
            for &b in kind.iter().chain(data.iter()) {
                crc ^= u32::from(b);
                for _ in 0..8 {
                    crc = if crc & 1 != 0 {
                        (crc >> 1) ^ 0xedb8_8320
                    } else {
                        crc >> 1
                    };
                }
            }
            out.extend_from_slice(&(data.len() as u32).to_be_bytes());
            out.extend_from_slice(kind);
            out.extend_from_slice(data);
            out.extend_from_slice(&(!crc).to_be_bytes());
        }
        push_chunk(&mut out, b"IHDR", &ihdr);
        push_chunk(
            &mut out,
            b"IDAT",
            &[
                0x08, 0x1d, 0x01, 0x00, 0x00, 0xff, 0xff, 0x00, 0x00, 0x00, 0x01,
            ],
        );
        push_chunk(&mut out, b"IEND", &[]);
        out
    }

    fn b64(bytes: &[u8]) -> String {
        const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::new();
        for chunk in bytes.chunks(3) {
            let b = [
                chunk[0],
                *chunk.get(1).unwrap_or(&0),
                *chunk.get(2).unwrap_or(&0),
            ];
            let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
            for i in 0..4 {
                if i <= chunk.len() {
                    out.push(A[(n >> (18 - 6 * i) & 63) as usize] as char);
                } else {
                    out.push('=');
                }
            }
        }
        out
    }

    fn px(page: &RenderedPage, x: u32, y: u32) -> [u8; 4] {
        let i = ((y * page.width + x) * 4) as usize;
        page.rgba[i..i + 4].try_into().unwrap()
    }

    fn vp(width: u32, height: u32, dark: bool, bg: [u8; 3]) -> HtmlViewport {
        HtmlViewport {
            width,
            height,
            scale: 1.0,
            dark,
            bg,
        }
    }

    struct CaptureHandler(Arc<Mutex<Option<Vec<u8>>>>);
    impl NetHandler for CaptureHandler {
        fn bytes(self: Box<Self>, _url: String, bytes: Bytes) {
            *self.0.lock().unwrap() = Some(bytes.to_vec());
        }
    }

    fn fetch_once(net: &LocalNet, url: &str) -> Vec<u8> {
        let slot = Arc::new(Mutex::new(None));
        net.fetch(
            1,
            Request::get(Url::parse(url).unwrap()),
            Box::new(CaptureHandler(Arc::clone(&slot))),
        );
        slot.lock().unwrap().take().expect("handler invoked")
    }

    #[test]
    fn lexical_url_and_scope_reject_unc_nonlocal_and_drive_only() {
        let dir = temp_dir("scope");
        let (scope, base) = local_scope(Some(&dir)).unwrap();
        let root = scope.raw_root().unwrap();

        assert!(local_scope(Some(Path::new("relative/dir"))).is_none());
        assert!(local_scope(Some(&dir.join("..").join("x"))).is_none());

        let evil = Url::parse("file://evil.example/share/x.png").unwrap();
        assert!(lexical_local_file_path(&evil, root).is_none());

        #[cfg(windows)]
        {
            assert!(local_scope(Some(Path::new(r"\\server\share"))).is_none());
            assert!(local_scope(Some(Path::new(r"\\?\UNC\server\share"))).is_none());
            for drive_only in ["file:///C:", "file:///C%3A"] {
                let u = Url::parse(drive_only).unwrap();
                assert!(lexical_local_file_path(&u, root).is_none(), "{drive_only}");
            }
        }

        // `url` strips `localhost` to empty host: inside root is allowed, outside is rejected.
        let inside_url = format!("{base}a.png").replace("file:///", "file://localhost/");
        let inside = Url::parse(&inside_url).unwrap();
        assert!(lexical_local_file_path(&inside, root).is_some());

        let parent = dir.parent().unwrap();
        let outside_base = Url::from_directory_path(parent).unwrap();
        let outside_url =
            format!("{outside_base}secret.png").replace("file:///", "file://localhost/");
        let outside = Url::parse(&outside_url).unwrap();
        assert!(lexical_local_file_path(&outside, root).is_none());

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn loads_local_css_image_and_data_urls_and_blocks_escapes() {
        let outer = temp_dir("assets");
        let dir = outer.join("site");
        std::fs::create_dir_all(dir.join("subdir")).unwrap();
        std::fs::write(dir.join("ok.png"), png_bytes(16, 16, [0, 200, 0, 255])).unwrap();
        std::fs::write(
            outer.join("secret.png"),
            png_bytes(16, 16, [255, 0, 0, 255]),
        )
        .unwrap();
        // CSS starting with `BM` must not be mistaken for a BMP header.
        std::fs::write(
            dir.join("style.css"),
            b"BM{x:1}\nbody{margin:0;background:#102030;}",
        )
        .unwrap();

        let blue_b64_unpadded = b64(&png_bytes(16, 16, [0, 0, 220, 255]))
            .trim_end_matches('=')
            .to_owned();
        let outside_file = Url::from_file_path(outer.join("secret.png")).unwrap();
        let html = format!(
            concat!(
                r#"<!doctype html><html><head>"#,
                r#"<link rel="stylesheet" href="style.css">"#,
                r#"<link rel="stylesheet" href="data:text/css,%23bar%7Bwidth%3A10px%3Bheight%3A10px%3Bbackground%3A%23ffff00%7D">"#,
                r#"<link rel="stylesheet" href="https://example.com/blocked.css">"#,
                r#"</head><body>"#,
                r#"<div id="bar"></div>"#,
                r#"<img src="ok.png" style="display:block">"#,
                r#"<img src="data:image/png;base64,{blue_b64_unpadded}" style="display:block">"#,
                r#"<img src="../secret.png" width="16" height="16" style="display:block">"#,
                r#"<img src="{outside_file}" width="16" height="16" style="display:block">"#,
                r#"<img src="subdir/" width="16" height="16" style="display:block">"#,
                r#"<img src="https://example.com/x.png" width="16" height="16" style="display:block">"#,
                r#"</body></html>"#,
            ),
            blue_b64_unpadded = blue_b64_unpadded,
            outside_file = outside_file
        );
        let canon = std::fs::canonicalize(&dir).unwrap();
        let src =
            Source::new(Some("index.html".into()), html.into_bytes(), None).with_base_dir(canon);
        let mut engine = HtmlEngine::open(&src, vp(64, 128, false, [255, 255, 255])).unwrap();
        let rendered = engine
            .render_at(vp(64, 128, false, [255, 255, 255]), 0, true)
            .unwrap();
        // Background from style.css
        assert_eq!(px(&rendered.page, 50, 50), [0x10, 0x20, 0x30, 255]);
        // Yellow bar from percent-encoded data:text/css
        assert_eq!(px(&rendered.page, 4, 4), [255, 255, 0, 255]);
        // Local ok.png
        assert_eq!(px(&rendered.page, 4, 16), [0, 200, 0, 255]);
        // Unpadded base64 data:image/png
        assert_eq!(px(&rendered.page, 4, 32), [0, 0, 220, 255]);
        // Blocked images leave background untouched (never red).
        for y in [48, 64, 80, 96] {
            assert_eq!(px(&rendered.page, 4, y), [0x10, 0x20, 0x30, 255], "y={y}");
        }

        // stdin (`base_dir: None`) must not read `file://` URLs.
        let stdin_src = Source::new(
            Some("in.html".into()),
            format!(
                r#"<body style="margin:0;background:#111"><img src="{}" width="16" height="16"></body>"#,
                Url::from_file_path(dir.join("ok.png")).unwrap()
            )
            .into_bytes(),
            None,
        );
        let mut stdin_eng = HtmlEngine::open(&stdin_src, vp(32, 32, false, [0, 0, 0])).unwrap();
        let stdin_page = stdin_eng
            .render_at(vp(32, 32, false, [0, 0, 0]), 0, true)
            .unwrap();
        assert_eq!(px(&stdin_page.page, 4, 4), [0x11, 0x11, 0x11, 255]);

        std::fs::remove_dir_all(&outer).unwrap();
    }

    #[test]
    fn junction_asset_is_blocked() {
        #[cfg(windows)]
        {
            let outer = temp_dir("junc");
            let (inside, outside) = (outer.join("in"), outer.join("out"));
            std::fs::create_dir_all(&inside).unwrap();
            std::fs::create_dir_all(&outside).unwrap();
            std::fs::write(outside.join("r.png"), png_bytes(8, 8, [255, 0, 0, 255])).unwrap();
            let status = std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(inside.join("link"))
                .arg(&outside)
                .stdout(std::process::Stdio::null())
                .status()
                .unwrap();
            assert!(status.success());
            let (scope, base) = local_scope(Some(&inside)).unwrap();
            let net = LocalNet::new(Some(scope));
            assert!(fetch_once(&net, &format!("{base}link/r.png")).is_empty());
            std::fs::remove_dir_all(&outer).unwrap();
        }
    }

    #[test]
    fn rejected_image_clears_pending_and_explicit_woff_converges() {
        let html = concat!(
            r#"<!doctype html><html><head>"#,
            r#"<style>"#,
            r#"@font-face{font-family:F1;src:url("https://example.com/a.woff") format("woff");}"#,
            r#"@font-face{font-family:F2;src:url("https://example.com/b.woff2") format("woff2");}"#,
            r#"</style></head><body><img id="pic" src="https://example.com/blocked.png"></body></html>"#,
        );
        let src = Source::new(Some("p.html".into()), html.as_bytes().to_vec(), None);
        let mut engine = HtmlEngine::open(&src, vp(64, 64, false, [255, 255, 255])).unwrap();
        assert!(!engine.doc.has_pending_critical_resources());
        let before = engine.net.fetches.load(Ordering::SeqCst);
        let img_id = engine.doc.get_element_by_id("pic").unwrap();
        let src_attr = QualName::new(None, ns!(), local_name!("src"));
        engine
            .doc
            .mutate()
            .set_attribute(img_id, src_attr, "https://example.com/blocked.png");
        engine.resolve_until_idle().unwrap();
        let after = engine.net.fetches.load(Ordering::SeqCst);
        assert!(
            after > before,
            "re-setting blocked URL must trigger a new fetch (before={before}, after={after})"
        );
    }

    #[test]
    fn inline_and_external_svg_data_hrefs_raw_text_and_entities_are_blocked() {
        let red_data = format!(
            "data:image/png;base64,{}",
            b64(&png_bytes(10, 10, [255, 0, 0, 255]))
        );
        let svgz_magic_data = format!("data:image/svg+xml;base64,{}", b64(b"\x1f\x8b\x08\x00"));
        let dir = temp_dir("svg");
        std::fs::write(
            dir.join("nested.svg"),
            format!(
                r#"<svg xmlns="http://www.w3.org/2000/svg" width="10" height="10"><image href="{svgz_magic_data}" width="10" height="10"/></svg>"#
            ),
        )
        .unwrap();
        std::fs::write(
            dir.join("entity.svg"),
            format!(
                r#"<!DOCTYPE svg [<!ENTITY d "{red_data}">]><svg xmlns="http://www.w3.org/2000/svg" width="10" height="10"><image href="&d;" width="10" height="10"/></svg>"#
            ),
        )
        .unwrap();
        std::fs::write(
            dir.join("doctype-ok.svg"),
            r#"<!DOCTYPE svg PUBLIC "-//W3C//DTD SVG 1.1//EN" "http://www.w3.org/Graphics/SVG/1.1/DTD/svg11.dtd"><svg xmlns="http://www.w3.org/2000/svg" width="10" height="10"><rect width="10" height="10" fill="&#x23;00ff00"/></svg>"#,
        )
        .unwrap();
        let mut bom_svg = b"\xef\xbb\xbf".to_vec();
        bom_svg.extend_from_slice(
            br##"<svg xmlns="http://www.w3.org/2000/svg" width="10" height="10"><rect width="10" height="10" fill="#00ff00"/></svg>"##,
        );
        std::fs::write(dir.join("bom-ok.svg"), bom_svg).unwrap();

        let (scope, base) = local_scope(Some(&dir)).unwrap();
        let net = LocalNet::new(Some(scope));
        assert!(fetch_once(&net, &format!("{base}nested.svg")).is_empty());
        assert!(fetch_once(&net, &format!("{base}entity.svg")).is_empty());
        assert!(!fetch_once(&net, &format!("{base}doctype-ok.svg")).is_empty());
        assert!(!fetch_once(&net, &format!("{base}bom-ok.svg")).is_empty());
        assert!(!doctype_has_entity_or_invalid(
            r#"<!DOCTYPE svg PUBLIC "<!ENTITY" "x"><svg/>"#
        ));
        assert!(doctype_has_entity_or_invalid(
            r#"<!DOCTYPE svg [<!ELEMENT a EMPTY>"#
        ));

        let entity_inline = red_data.replacen("data:", "&#100;ata:", 1);
        let html = format!(
            concat!(
                r#"<!doctype html><body style="margin:0;background:#000">"#,
                r#"<svg id="s1" width="10" height="10" xmlns="http://www.w3.org/2000/svg"><image href="{red_data}" width="10" height="10"/></svg>"#,
                r#"<svg id="s2" width="10" height="10" xmlns="http://www.w3.org/2000/svg"><image href="{entity_inline}" width="10" height="10"/></svg>"#,
                r#"<svg id="s3" width="10" height="10" xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink"><defs><filter id="f"><feImage xlink:href="{red_data}"/></filter></defs><rect width="10" height="10" filter="url(#f)"/></svg>"#,
                r##"<svg id="s4" width="10" height="10" xmlns="http://www.w3.org/2000/svg"><foreignObject><style><image id="x" href="{red_data}" width="10" height="10"/></style></foreignObject><use href="#x"/></svg>"##,
                r#"<svg id="ok" width="10" height="10" xmlns="http://www.w3.org/2000/svg"><style>rect{{fill:#10b981}}</style><rect width="10" height="10"/></svg>"#,
                r#"<iframe srcdoc='<svg xmlns="http://www.w3.org/2000/svg"><image href="{red_data}"/></svg>'></iframe>"#,
                r#"</body>"#,
            ),
            red_data = red_data,
            entity_inline = entity_inline
        );
        let src = Source::new(Some("svg.html".into()), html.into_bytes(), None);
        let mut engine = HtmlEngine::open(&src, vp(64, 32, false, [0, 0, 0])).unwrap();
        for id in ["s1", "s2", "s3", "s4"] {
            let xml = engine.doc.get_element_by_id(id).unwrap();
            let serialized = engine.doc.get_node(xml).unwrap().svg_source();
            assert!(svg_xml_is_safe(&serialized), "{id}: {serialized}");
        }
        let page = engine
            .render_at(vp(64, 32, false, [0, 0, 0]), 0, true)
            .unwrap()
            .page;
        let has_red = page
            .rgba
            .as_chunks::<4>()
            .0
            .iter()
            .any(|c| c[0] > 200 && c[1] < 30 && c[2] < 30);
        assert!(!has_red, "blocked SVG data: image rendered red pixels");
        let has_green = page
            .rgba
            .as_chunks::<4>()
            .0
            .iter()
            .any(|c| c[0] < 40 && c[1] > 150 && c[2] > 100);
        assert!(has_green, "SVG-namespace <style> rect must still render");

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn budgets_woff1_gzip_and_streaming_data_url() {
        let dir = temp_dir("budget");
        // Each 4096x4096 RGBA8 is 64 MiB; 4 fit in 256 MiB, the 5th is rejected.
        let hdr_64m = png_header(4096, 4096, 8, 6);
        for i in 0..5 {
            std::fs::write(dir.join(format!("p{i}.png")), &hdr_64m).unwrap();
        }
        std::fs::write(dir.join("wide.png"), png_header(16_385, 1, 8, 6)).unwrap();
        std::fs::write(dir.join("bomb.svgz"), b"\x1f\x8b\x08\x00hello").unwrap();
        std::fs::write(dir.join("f.woff"), b"wOFF\x00\x01\x00\x00").unwrap();
        std::fs::write(dir.join("f.woff2"), b"wOF2\x00\x01\x00\x00").unwrap();
        std::fs::write(dir.join("f.ttf"), b"\x00\x01\x00\x00\x00\x01").unwrap();

        let (scope, base) = local_scope(Some(&dir)).unwrap();
        let net = LocalNet::new(Some(scope));
        for i in 0..4 {
            assert!(
                !fetch_once(&net, &format!("{base}p{i}.png")).is_empty(),
                "p{i}"
            );
        }
        assert!(fetch_once(&net, &format!("{base}p4.png")).is_empty());
        assert!(fetch_once(&net, &format!("{base}wide.png")).is_empty());
        assert!(fetch_once(&net, &format!("{base}bomb.svgz")).is_empty());
        assert!(fetch_once(&net, &format!("{base}f.woff")).is_empty());
        assert!(!fetch_once(&net, &format!("{base}f.woff2")).is_empty());
        assert!(!fetch_once(&net, &format!("{base}f.ttf")).is_empty());

        // Percent-encoded URL longer than 2 * max_bytes still succeeds if decoded fits.
        let pct = format!("data:text/plain,{}", "%41".repeat(20));
        assert!(pct.len() > 2 * 20);
        assert_eq!(decode_data_url_bounded(&pct, 20).unwrap().len(), 20);
        assert!(decode_data_url_bounded(&pct, 19).is_none());

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn overflow_height_scroll_clamp_pagination_reuse_and_alpha() {
        let html = r#"<!doctype html><html style="height:100%"><body style="margin:0"><div style="height:2000px;background:linear-gradient(#222,#888)"></div></body></html>"#;
        let src = Source::new(Some("tall.html".into()), html.as_bytes().to_vec(), None);
        let mut engine = HtmlEngine::open(&src, vp(100, 200, false, [255, 255, 255])).unwrap();
        assert!(
            engine.content_height() >= 2000,
            "{}",
            engine.content_height()
        );
        let clamped = engine
            .render_at(vp(100, 200, false, [255, 255, 255]), 9999, true)
            .unwrap();
        assert_eq!(clamped.applied_scroll_y, engine.content_height() - 200);
        // Same engine reuse across resize and zoom.
        let zoomed = engine
            .render_at(
                HtmlViewport {
                    width: 200,
                    height: 200,
                    scale: 2.0,
                    dark: false,
                    bg: [255, 255, 255],
                },
                9999,
                true,
            )
            .unwrap();
        assert_eq!(zoomed.applied_scroll_y, zoomed.content_height - 100);

        let p1 = render_page(&src, 0, 96.0).unwrap();
        let p2 = render_page(&src, 1, 96.0).unwrap();
        assert_eq!(
            (p1.width, p1.height),
            (DEFAULT_HTML_WIDTH_PX, DEFAULT_HTML_HEIGHT_PX)
        );
        assert_ne!(px(&p1, 10, 10), px(&p2, 10, 10));
        assert!(render_page(&src, 99, 96.0).is_err());

        // Empty HTML does not panic and paints opaque bg.
        let empty = Source::new(Some("empty.html".into()), Vec::new(), None);
        let mut e = HtmlEngine::open(&empty, vp(20, 20, true, [12, 34, 56])).unwrap();
        let ep = e
            .render_at(vp(20, 20, true, [12, 34, 56]), 0, true)
            .unwrap()
            .page;
        assert_eq!(px(&ep, 0, 0), [12, 34, 56, 255]);

        // Opaque bg + translucent/blend/mask/SVG keeps alpha = 255 everywhere.
        let alpha_html = r#"<!doctype html><body style="margin:0"><div style="width:30px;height:30px;background:rgba(255,0,0,0.5);mix-blend-mode:multiply"></div><svg width="20" height="20" xmlns="http://www.w3.org/2000/svg"><circle cx="10" cy="10" r="8" fill="rgba(0,0,255,0.4)"/></svg></body>"#;
        let asrc = Source::new(Some("a.html".into()), alpha_html.as_bytes().to_vec(), None);
        let mut aeng = HtmlEngine::open(&asrc, vp(40, 40, false, [240, 240, 240])).unwrap();
        let ap = aeng
            .render_at(vp(40, 40, false, [240, 240, 240]), 0, true)
            .unwrap()
            .page;
        assert!(ap.rgba.as_chunks::<4>().0.iter().all(|c| c[3] == 255));
    }

    #[test]
    fn markdown_frontmatter_head_tag_and_same_polarity_bg_change() {
        let md = "---\ntitle: 테스트\n---\n\n# 한 줄\n\n리터럴 </head> 텍스트\n";
        let built = markdown_html(Some("doc.md"), md, true);
        assert_eq!(built.matches("</head>").count(), 2);
        assert!(
            built
                .find("<style>\n:root { color-scheme: dark; }")
                .unwrap()
                < built.find("</head>").unwrap()
        );

        let src = Source::new(Some("doc.md".into()), md.as_bytes().to_vec(), None);
        let bg1 = [0x13, 0x16, 0x1f];
        let bg2 = [0x22, 0x18, 0x33];
        let mut engine = HtmlEngine::open(&src, vp(300, 240, true, bg1)).unwrap();
        let p1 = engine
            .render_at(vp(300, 240, true, bg1), 0, true)
            .unwrap()
            .page;
        let p2 = engine
            .render_at(vp(300, 240, true, bg2), 0, true)
            .unwrap()
            .page;
        let p3 = engine
            .render_at(vp(300, 240, true, bg1), 0, true)
            .unwrap()
            .page;
        assert_eq!(px(&p1, 299, 239), [bg1[0], bg1[1], bg1[2], 255]);
        assert_eq!(px(&p2, 299, 239), [bg2[0], bg2[1], bg2[2], 255]);
        assert_eq!(px(&p3, 299, 239), [bg1[0], bg1[1], bg1[2], 255]);
    }
}
