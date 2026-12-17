//! Pure-Rust, UI-agnostic file preview engine for `BiteFoundry/preview` and `StackBite`.
//!
//! Intentionally depends on neither `crossterm`, `ratatui`, `tokio`, nor `rusqlite` so host
//! workspaces with patched terminal crates can embed it directly or invoke the `preview` CLI.

#![forbid(unsafe_code)]

use std::sync::Arc;

use anyhow::{Context, Result, bail};
use bitefoundry_html::{ContentKind, DomDocument, HtmlTheme, render_dom, sniff_content_kind};
use hayro::hayro_interpret::font::GlyphRun;
use hayro::hayro_interpret::hayro_syntax::LoadPdfError;
use hayro::hayro_interpret::hayro_syntax::Pdf;
use hayro::hayro_interpret::{
    BlendMode, ClipPath, Context as InterpretContext, Device, DrawMode, DrawProps, Image,
    ImageDrawProps, InterpreterCache, InterpreterSettings, SoftMask, interpret_page,
};
use hayro::kurbo::{Affine, BezPath, Rect};
use hayro::vello_cpu::color::palette::css::WHITE;
use hayro::{PixmapSettings, RenderCache, RenderSettings};
use serde::Serialize;

pub const DEFAULT_DPI: f32 = 150.0;
pub const MAX_DPI: f32 = 300.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FileKind {
    Pdf,
    Html,
    Markdown,
    Svg,
    Image,
    Text,
    Binary,
}

#[derive(Debug, Clone, Serialize)]
pub struct FileInfo {
    pub kind: FileKind,
    pub bytes: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pages: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub encrypted: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
}

#[derive(Debug, Clone)]
pub struct RenderedPage {
    pub width: u32,
    pub height: u32,
    /// Straight RGBA8 pixels over opaque white background (`width * height * 4`).
    pub rgba: Vec<u8>,
}

pub fn sniff(name: Option<&str>, bytes: &[u8]) -> FileKind {
    match sniff_content_kind(None, name, Some(bytes)) {
        ContentKind::Pdf => FileKind::Pdf,
        ContentKind::Html => FileKind::Html,
        ContentKind::Markdown => FileKind::Markdown,
        ContentKind::Svg => FileKind::Svg,
        ContentKind::RasterImage => FileKind::Image,
        ContentKind::PlainText => FileKind::Text,
        ContentKind::Binary => FileKind::Binary,
    }
}

pub fn open_pdf(bytes: Vec<u8>, password: &str) -> Result<Pdf> {
    match Pdf::new_with_password(Arc::new(bytes), password) {
        Ok(pdf) => Ok(pdf),
        Err(LoadPdfError::Decryption(e)) => bail!("encrypted PDF ({e:?})"),
        Err(LoadPdfError::Invalid) => bail!("invalid or corrupt PDF"),
    }
}

pub fn inspect_pdf(bytes: Vec<u8>, password: &str) -> Result<FileInfo> {
    let len = bytes.len();
    match Pdf::new_with_password(Arc::new(bytes), password) {
        Ok(pdf) => {
            let pages = pdf.pages();
            let (w, h) = pages
                .first()
                .map(|p| {
                    let (pw, ph) = p.render_dimensions();
                    (Some(pw.round() as u32), Some(ph.round() as u32))
                })
                .unwrap_or((None, None));
            Ok(FileInfo {
                kind: FileKind::Pdf,
                bytes: len,
                pages: Some(pages.len()),
                encrypted: Some(false),
                width: w,
                height: h,
            })
        }
        Err(LoadPdfError::Decryption(_)) => Ok(FileInfo {
            kind: FileKind::Pdf,
            bytes: len,
            pages: None,
            encrypted: Some(true),
            width: None,
            height: None,
        }),
        Err(LoadPdfError::Invalid) => bail!("invalid or corrupt PDF"),
    }
}

pub fn render_pdf_page(pdf: &Pdf, page_index: usize, dpi: f32) -> Result<RenderedPage> {
    let pages = pdf.pages();
    let page = pages
        .get(page_index)
        .with_context(|| format!("page {} out of range (1..={})", page_index + 1, pages.len()))?;
    let scale = dpi.clamp(18.0, MAX_DPI) / 72.0;
    let cache = RenderCache::new();
    let pixmap = hayro::render(
        page,
        &cache,
        &InterpreterSettings::default(),
        &RenderSettings::default(),
        &PixmapSettings {
            x_scale: scale,
            y_scale: scale,
            bg_color: WHITE,
        },
    );
    Ok(RenderedPage {
        width: u32::from(pixmap.width()),
        height: u32::from(pixmap.height()),
        // Over opaque WHITE, premultiplied RGBA8 has alpha == 255 everywhere and equals straight RGBA8.
        rgba: pixmap.data_as_u8_slice().to_vec(),
    })
}

pub fn extract_pdf_page_text(pdf: &Pdf, page_index: usize) -> Result<String> {
    let pages = pdf.pages();
    let page = pages
        .get(page_index)
        .with_context(|| format!("page {} out of range (1..={})", page_index + 1, pages.len()))?;
    let cache = InterpreterCache::new();
    let (w, h) = page.render_dimensions();
    let target = Rect::new(0.0, 0.0, f64::from(w), f64::from(h));
    let mut ctx = InterpretContext::new(
        Affine::IDENTITY,
        target,
        &cache,
        page.xref(),
        InterpreterSettings::default(),
    );
    let mut dev = TextDevice::default();
    interpret_page(page, &mut ctx, &mut dev);
    Ok(dev.out)
}

#[derive(Default)]
struct TextDevice {
    out: String,
    last_y: Option<f64>,
    last_x_end: Option<f64>,
}

impl Device<'_> for TextDevice {
    fn draw_path(&mut self, _: &BezPath, _: DrawProps<'_>, _: &DrawMode) {}
    fn push_clip_path(&mut self, _: &ClipPath) {}
    fn push_transparency_group(&mut self, _: f32, _: Option<SoftMask<'_>>, _: BlendMode, _: bool, _: bool) {}
    fn draw_image(&mut self, _: Image<'_, '_>, _: ImageDrawProps<'_>) {}
    fn pop_clip(&mut self) {}
    fn pop_transparency_group(&mut self) {}

    fn draw_glyph_run(&mut self, run: &GlyphRun<'_, '_>, _: DrawProps<'_>, _: &DrawMode) {
        for g in run.glyphs() {
            let Some(u) = g.as_unicode() else {
                continue;
            };
            let coeffs = g.transform().as_coeffs();
            let (x, y) = (coeffs[4], coeffs[5]);
            if let Some(py) = self.last_y
                && (y - py).abs() > 2.0
                && !self.out.ends_with('\n')
            {
                self.out.push('\n');
            } else if let Some(px) = self.last_x_end
                && x - px > coeffs[0].abs().max(6.0) * 1.15
                && !self.out.ends_with([' ', '\n'])
            {
                self.out.push(' ');
            }
            match u {
                hayro_cmap::BfString::Char(c) => self.out.push(c),
                hayro_cmap::BfString::String(s) => self.out.push_str(&s),
            }
            self.last_y = Some(y);
            self.last_x_end = Some(x);
        }
    }
}

pub fn render_html_lines(html: &str, width: u16) -> usize {
    let doc = DomDocument::parse(html);
    let rendered = render_dom(&doc, width, &HtmlTheme::dark(), None, None, false);
    rendered.lines.len()
}

pub fn encode_png(page: &RenderedPage) -> Result<Vec<u8>> {
    use image::{ImageEncoder, codecs::png::PngEncoder};
    let mut out = Vec::new();
    PngEncoder::new(&mut out).write_image(&page.rgba, page.width, page.height, image::ExtendedColorType::Rgba8)?;
    Ok(out)
}
