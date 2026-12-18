//! Pure-Rust, UI-agnostic file preview engine for `BiteFoundry/preview` and `StackBite`.
//!
//! Takes bytes in and returns text, cells or RGBA pixels. Depends on neither `crossterm`,
//! `ratatui`, `tokio` nor `rusqlite`, so hosts with patched terminal crates can embed it.

#![forbid(unsafe_code)]

pub mod code_data;
pub mod html_md;
pub mod image_svg;
pub mod io;
pub mod office;
pub mod pdf;

use std::borrow::Cow;
use std::io::Read as _;
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::{Arc, OnceLock};

use anyhow::{Result, bail};
use bitefoundry_html::{ContentKind, looks_like_svg_bytes, sniff_content_kind};
use bitefoundry_runtime::safe_text::sanitize_terminal_text;
use serde::Serialize;

/// Default rasterization density for PDF pages (SVG uses `dpi / 96`).
pub const DEFAULT_DPI: f32 = 150.0;
/// Largest accepted `--dpi`.
pub const MAX_DPI: f32 = 300.0;

/// Detected (or `--as`-forced) content kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FileKind {
    Pdf,
    Html,
    Markdown,
    Svg,
    Image,
    Csv,
    Tsv,
    Json,
    Code,
    Text,
    Office,
    Binary,
}

impl FileKind {
    pub const ALL: [FileKind; 12] = [
        Self::Pdf,
        Self::Html,
        Self::Markdown,
        Self::Svg,
        Self::Image,
        Self::Csv,
        Self::Tsv,
        Self::Json,
        Self::Code,
        Self::Text,
        Self::Office,
        Self::Binary,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pdf => "pdf",
            Self::Html => "html",
            Self::Markdown => "markdown",
            Self::Svg => "svg",
            Self::Image => "image",
            Self::Csv => "csv",
            Self::Tsv => "tsv",
            Self::Json => "json",
            Self::Code => "code",
            Self::Text => "text",
            Self::Office => "office",
            Self::Binary => "binary",
        }
    }

    /// Kinds rendered to pixels (`render`, halfblock/Kitty/Sixel/iTerm2 output).
    pub fn is_visual(self) -> bool {
        matches!(self, Self::Pdf | Self::Svg | Self::Image)
    }
}

impl std::fmt::Display for FileKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for FileKind {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let s = s.to_ascii_lowercase();
        let alias = match s.as_str() {
            "md" => "markdown",
            "htm" => "html",
            "png" | "jpeg" | "jpg" | "gif" | "webp" | "bmp" | "ico" | "tiff" => "image",
            "txt" | "plain" => "text",
            "yaml" | "yml" | "xml" | "toml" => "code",
            other => other,
        };
        Self::ALL
            .into_iter()
            .find(|k| k.as_str() == alias)
            .ok_or_else(|| {
                let names: Vec<_> = Self::ALL.iter().map(|k| k.as_str()).collect();
                format!("unknown kind '{s}' (expected one of: {})", names.join(", "))
            })
    }
}

/// Heading or bookmark entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OutlineItem {
    pub level: u8,
    pub title: String,
    /// 1-based target page of a PDF bookmark, when its destination resolves to one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub page: Option<usize>,
}

/// Summary returned by `preview info`.
#[derive(Debug, Clone, Serialize)]
pub struct FileInfo {
    pub kind: FileKind,
    pub bytes: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pages: Option<usize>,
    /// Pixels for images/SVG, points for the first PDF page.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
    /// PDF could not be opened because it needs a (different) password.
    pub locked: bool,
    /// PDF cannot be opened without a password.
    pub password_required: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subject: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub outline: Vec<OutlineItem>,
}

/// Text returned by [`Source::extract_text`].
#[derive(Debug, Clone, Serialize)]
pub struct ExtractedText {
    pub text: String,
    /// The text was cut at `max_chars`.
    pub truncated: bool,
}

/// Collect a character range across document fragments without storing the skipped prefix.
pub struct TextPage {
    skip: usize,
    remaining: usize,
    result: ExtractedText,
}

impl TextPage {
    pub fn new(offset: usize, max_chars: usize) -> Self {
        Self {
            skip: offset,
            remaining: max_chars,
            result: ExtractedText {
                text: String::new(),
                truncated: false,
            },
        }
    }

    /// Returns false on the first visible character beyond the requested range.
    pub fn push(&mut self, fragment: &str) -> bool {
        for ch in sanitize_terminal_text(fragment).chars() {
            if self.skip > 0 {
                self.skip -= 1;
            } else if self.remaining > 0 {
                self.result.text.push(ch);
                self.remaining -= 1;
            } else {
                self.result.truncated = true;
                return false;
            }
        }
        true
    }

    pub fn finish(self) -> ExtractedText {
        self.result
    }
}

/// Straight (non-premultiplied) RGBA8 pixels, `width * height * 4` bytes.
#[derive(Debug, Clone)]
pub struct RenderedPage {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

impl RenderedPage {
    /// Encodes the pixels as PNG.
    pub fn to_png(&self) -> Result<Vec<u8>> {
        use image::ImageEncoder;
        let mut out = Vec::new();
        image::codecs::png::PngEncoder::new(&mut out).write_image(
            &self.rgba,
            self.width,
            self.height,
            image::ExtendedColorType::Rgba8,
        )?;
        Ok(out)
    }
}

/// An input document: its display name (format hint only), raw bytes, kind and optional base
/// directory used to resolve local HTML/Markdown sub-resources.
#[derive(Debug, Clone)]
pub struct Source {
    pub name: Option<String>,
    pub bytes: Arc<Vec<u8>>,
    pub kind: FileKind,
    pub base_dir: Option<PathBuf>,
    /// The canonical file this was read from (`None` for stdin); never derived from a display name.
    pub path: Option<PathBuf>,
}

impl Source {
    /// Sniffs the kind unless `kind` forces one.
    pub fn new(name: Option<String>, bytes: Vec<u8>, kind: Option<FileKind>) -> Self {
        let kind = kind.unwrap_or_else(|| sniff(name.as_deref(), &bytes, false));
        Self {
            name,
            bytes: Arc::new(bytes),
            kind,
            base_dir: None,
            path: None,
        }
    }

    /// Sets the directory used to resolve relative HTML/Markdown assets (must be an absolute local
    /// directory without `..` segments; invalid or UNC directories are ignored at render time).
    pub fn with_base_dir(mut self, dir: PathBuf) -> Self {
        self.base_dir = Some(dir);
        self
    }

    /// Records the canonical file path, used to serve HTML from its own location.
    pub fn with_path(mut self, path: PathBuf) -> Self {
        self.path = Some(path);
        self
    }

    /// Lossy UTF-8 text with any BOM removed.
    pub fn text(&self) -> Cow<'_, str> {
        let bytes = self
            .bytes
            .strip_prefix(b"\xEF\xBB\xBF")
            .unwrap_or(&self.bytes);
        String::from_utf8_lossy(bytes)
    }

    pub fn info(&self, password: &str) -> Result<FileInfo> {
        let mut info = FileInfo {
            kind: self.kind,
            bytes: self.bytes.len(),
            name: self.name.clone(),
            pages: None,
            width: None,
            height: None,
            locked: false,
            password_required: false,
            title: None,
            author: None,
            subject: None,
            outline: Vec::new(),
        };
        match self.kind {
            FileKind::Pdf => {
                let pdf = pdf::inspect(self.bytes.clone(), password)?;
                info.pages = pdf.pages;
                (info.width, info.height) = (pdf.width, pdf.height);
                info.locked = pdf.locked;
                info.password_required = pdf.password_required;
                (info.title, info.author, info.subject) = (pdf.title, pdf.author, pdf.subject);
                info.outline = pdf.outline;
            }
            FileKind::Image => {
                let (w, h) = image_svg::raster_dimensions(&self.bytes)?;
                (info.width, info.height) = (Some(w), Some(h));
            }
            FileKind::Svg => {
                let (w, h) = image_svg::svg_dimensions(&self.bytes)?;
                (info.width, info.height) = (Some(w), Some(h));
            }
            FileKind::Html | FileKind::Markdown => {
                info.outline = html_md::outline(self.kind, &self.text());
            }
            _ => {}
        }
        Ok(info)
    }

    /// Terminal-safe text of the document, cut at `max_chars` characters. `pages` is a 0-based
    /// inclusive PDF page range (all pages when `None`). DOM text is independent of display width.
    pub fn extract_text(
        &self,
        password: &str,
        pages: Option<(usize, usize)>,
        _width: u16,
        max_chars: usize,
    ) -> Result<ExtractedText> {
        self.extract_text_page(password, pages, 0, max_chars)
    }

    /// As [`Self::extract_text`], skipping `offset` sanitized characters.
    pub fn extract_text_page(
        &self,
        password: &str,
        pages: Option<(usize, usize)>,
        offset: usize,
        max_chars: usize,
    ) -> Result<ExtractedText> {
        let mut out = TextPage::new(offset, max_chars);
        match self.kind {
            FileKind::Pdf => {
                let pdf = pdf::open_pdf(self.bytes.clone(), password)?;
                let count = pdf.pages().len();
                let (first, last) = pages.unwrap_or((0, count.saturating_sub(1)));
                for index in first..=last {
                    if (index > first && !out.push("\n\n"))
                        || !out.push(&pdf::extract_text(&pdf, index)?)
                    {
                        break;
                    }
                }
            }
            _ => {
                out.push(&self.document_text()?);
            }
        }
        Ok(out.finish())
    }

    /// Untrusted text of a non-paginated document, before terminal sanitization.
    pub fn document_text(&self) -> Result<Cow<'_, str>> {
        match self.kind {
            FileKind::Html | FileKind::Markdown => {
                Ok(html_md::rendered_text(self.kind, &self.text(), 0).into())
            }
            FileKind::Pdf => bail!("use page extraction for PDF files"),
            FileKind::Image | FileKind::Svg | FileKind::Office | FileKind::Binary => {
                bail!("{} files have no extractable text", self.kind)
            }
            _ => Ok(self.text()),
        }
    }

    /// Renders one 0-based page (PDF) or the whole image (SVG/raster) to straight RGBA8.
    pub fn render(&self, page: usize, dpi: f32, password: &str) -> Result<RenderedPage> {
        if !(dpi.is_finite() && dpi > 0.0 && dpi <= MAX_DPI) {
            bail!("--dpi must be a number in (0, {MAX_DPI}]");
        }
        match self.kind {
            FileKind::Pdf => {
                let pdf = pdf::open_pdf(self.bytes.clone(), password)?;
                let cache = hayro::RenderCache::new();
                pdf::render_page(&pdf, &cache, page, dpi)
            }
            FileKind::Svg => image_svg::render_svg(&self.bytes, dpi / 96.0),
            FileKind::Image => image_svg::decode_raster(&self.bytes),
            FileKind::Markdown => {
                bail!("markdown files are rendered as rich text and cannot be rendered as an image")
            }
            FileKind::Html => bail!("html pixel rendering requires the cdp feature"),
            other => bail!("{other} files cannot be rendered as an image"),
        }
    }
}

/// Classifies content from its bytes first and its name second. Set `is_truncated_sample`
/// when `bytes` is only a prefix of the file (for example a 512-byte directory-listing sniff).
pub fn sniff(name: Option<&str>, bytes: &[u8], is_truncated_sample: bool) -> FileKind {
    if bytes.is_empty() {
        return FileKind::Text;
    }
    if office::is_office(name, bytes) {
        return FileKind::Office;
    }
    if bytes.starts_with(b"\x00\x00\x01\x00")
        || bytes.starts_with(b"II*\x00")
        || bytes.starts_with(b"MM\x00*")
    {
        return FileKind::Image;
    }
    if bytes.starts_with(&[0x1f, 0x8b]) {
        let mut head = Vec::new();
        let _ = flate2::read::GzDecoder::new(bytes)
            .take(512)
            .read_to_end(&mut head);
        if looks_like_svg_bytes(&head) {
            return FileKind::Svg;
        }
    }
    match sniff_content_kind(None, name, Some(bytes)) {
        ContentKind::Pdf => FileKind::Pdf,
        ContentKind::Html => FileKind::Html,
        ContentKind::Markdown => FileKind::Markdown,
        ContentKind::Svg => FileKind::Svg,
        ContentKind::RasterImage => FileKind::Image,
        ContentKind::PlainText => text_kind(name),
        ContentKind::Binary => {
            let ext = extension(name);
            if matches!(ext.as_str(), "ico" | "tif" | "tiff") {
                FileKind::Image
            } else if is_cut_utf8(bytes, is_truncated_sample) {
                text_kind(name)
            } else {
                FileKind::Binary
            }
        }
    }
}

/// A UTF-8 sample that is valid except for a multibyte character cut at its end.
fn is_cut_utf8(bytes: &[u8], is_truncated_sample: bool) -> bool {
    let sample = &bytes[..bytes.len().min(4096)];
    !sample.contains(&0)
        && (is_truncated_sample || bytes.len() >= 4096)
        && matches!(std::str::from_utf8(sample), Err(e) if e.error_len().is_none())
}

fn extension(name: Option<&str>) -> String {
    name.and_then(|n| n.rsplit_once('.'))
        .map(|(_, ext)| ext.to_ascii_lowercase())
        .unwrap_or_default()
}

fn text_kind(name: Option<&str>) -> FileKind {
    match extension(name).as_str() {
        "csv" => FileKind::Csv,
        "tsv" | "tab" => FileKind::Tsv,
        "json" | "jsonl" | "geojson" => FileKind::Json,
        "" | "txt" | "text" | "log" => FileKind::Text,
        _ => FileKind::Code,
    }
}

/// System font database loaded once and shared by the PDF and SVG renderers.
pub fn shared_fontdb() -> Arc<fontdb::Database> {
    static DB: OnceLock<Arc<fontdb::Database>> = OnceLock::new();
    DB.get_or_init(|| {
        let mut db = fontdb::Database::new();
        db.load_system_fonts();
        Arc::new(db)
    })
    .clone()
}
