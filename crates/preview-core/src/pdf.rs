//! PDF open/inspect/render/text extraction on top of `hayro`.

use std::sync::Arc;

use anyhow::{Context as _, Result, anyhow, bail};
use hayro::hayro_interpret::font::{Glyph, GlyphRun};
use hayro::hayro_interpret::hayro_syntax::{DecryptionError, LoadPdfError, Pdf};
use hayro::hayro_interpret::{
    BlendMode, ClipPath, Context, Device, DrawMode, DrawProps, Image, ImageDrawProps,
    InterpreterCache, InterpreterSettings, SoftMask, interpret_page,
};
use hayro::kurbo::{Affine, BezPath, Rect};
use hayro::vello_cpu::color::palette::css::WHITE;
use hayro::{PixmapSettings, RenderCache, RenderSettings};

use crate::RenderedPage;
use crate::image_svg::check_pixel_budget;

/// Page count, first-page size (points) and lock state.
#[derive(Debug, Clone, Default)]
pub struct PdfInfo {
    pub pages: Option<usize>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub locked: bool,
    pub password_required: bool,
}

fn load_error(err: LoadPdfError) -> anyhow::Error {
    match err {
        LoadPdfError::Decryption(DecryptionError::PasswordProtected) => anyhow!(
            "PDF is password-protected: pass --password-env VAR with the password in that variable"
        ),
        LoadPdfError::Decryption(DecryptionError::InvalidEncryption) => {
            anyhow!("PDF has invalid encryption data")
        }
        LoadPdfError::Decryption(DecryptionError::UnsupportedAlgorithm) => {
            anyhow!("PDF uses an unsupported encryption algorithm")
        }
        LoadPdfError::Invalid => anyhow!("invalid or corrupt PDF"),
    }
}

/// Opens a PDF, decrypting with `password` (`""` for none).
pub fn open_pdf(bytes: Arc<Vec<u8>>, password: &str) -> Result<Pdf> {
    Pdf::new_with_password(bytes, password).map_err(load_error)
}

/// Like [`open_pdf`] but reports a password-protected file as locked instead of failing.
pub fn inspect(bytes: Arc<Vec<u8>>, password: &str) -> Result<PdfInfo> {
    let pdf = match Pdf::new_with_password(bytes.clone(), password) {
        Ok(pdf) => pdf,
        Err(LoadPdfError::Decryption(DecryptionError::PasswordProtected)) => {
            return Ok(PdfInfo {
                locked: true,
                password_required: true,
                ..PdfInfo::default()
            });
        }
        Err(err) => return Err(load_error(err)),
    };
    let password_required = !password.is_empty()
        && matches!(
            Pdf::new_with_password(bytes, ""),
            Err(LoadPdfError::Decryption(DecryptionError::PasswordProtected))
        );
    let pages = pdf.pages();
    let size = pages.first().map(|p| p.render_dimensions());
    Ok(PdfInfo {
        pages: Some(pages.len()),
        width: size.map(|(w, _)| w.round() as u32),
        height: size.map(|(_, h)| h.round() as u32),
        locked: false,
        password_required,
    })
}

/// Renders the 0-based `index` page at `dpi` over white. `cache` may be reused across pages.
pub fn render_page<'a>(
    pdf: &'a Pdf,
    cache: &RenderCache<'a>,
    index: usize,
    dpi: f32,
) -> Result<RenderedPage> {
    let pages = pdf.pages();
    let page = pages
        .get(index)
        .with_context(|| page_range_error(index, pages.len()))?;
    let scale = dpi / 72.0;
    let (w, h) = page.render_dimensions();
    let (pw, ph) = ((w * scale).ceil(), (h * scale).ceil());
    if !(pw.is_finite() && ph.is_finite()) || pw > f32::from(u16::MAX) || ph > f32::from(u16::MAX) {
        bail!("page {} is too large to render at {dpi} dpi", index + 1);
    }
    check_pixel_budget(pw as u32, ph as u32)?;
    let pixmap = hayro::render(
        page,
        cache,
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
        // Over opaque white every pixel has alpha 255, so premultiplied equals straight RGBA.
        rgba: pixmap.data_as_u8_slice().to_vec(),
    })
}

fn page_range_error(index: usize, count: usize) -> String {
    format!("page {} out of range (1..={count})", index + 1)
}

/// Extracts the text of the 0-based `index` page in content-stream order.
pub fn extract_text(pdf: &Pdf, index: usize) -> Result<String> {
    let pages = pdf.pages();
    let page = pages
        .get(index)
        .with_context(|| page_range_error(index, pages.len()))?;
    let cache = InterpreterCache::new();
    let (w, h) = page.render_dimensions();
    let mut ctx = Context::new(
        Affine::IDENTITY,
        Rect::new(0.0, 0.0, f64::from(w), f64::from(h)),
        &cache,
        page.xref(),
        InterpreterSettings::default(),
    );
    let mut device = TextDevice::default();
    interpret_page(page, &mut ctx, &mut device);
    Ok(device.out)
}

#[derive(Default)]
struct TextDevice {
    out: String,
    last_y: Option<f64>,
    /// Where the previous glyph's advance ended, in user space.
    end_x: Option<f64>,
}

impl Device<'_> for TextDevice {
    fn draw_path(&mut self, _: &BezPath, _: DrawProps<'_>, _: &DrawMode) {}
    fn push_clip_path(&mut self, _: &ClipPath) {}
    fn push_transparency_group(
        &mut self,
        _: f32,
        _: Option<SoftMask<'_>>,
        _: BlendMode,
        _: bool,
        _: bool,
    ) {
    }
    fn draw_image(&mut self, _: Image<'_, '_>, _: ImageDrawProps<'_>) {}
    fn pop_clip(&mut self) {}
    fn pop_transparency_group(&mut self) {}

    fn draw_glyph_run(&mut self, run: &GlyphRun<'_, '_>, _: DrawProps<'_>, _: &DrawMode) {
        for glyph in run.glyphs() {
            let Some(text) = glyph.as_unicode() else {
                continue;
            };
            let c = glyph.transform().as_coeffs();
            let (x, y) = (c[4], c[5]);
            // Glyph space is 1000 units per em; a gap over 0.15 em between glyphs is a word break.
            let unit = c[0].hypot(c[1]);
            let advance = match &**glyph {
                Glyph::Outline(g) => g.advance_width().unwrap_or(500.0),
                Glyph::Type3(_) => 500.0,
            };
            if self.last_y.is_some_and(|py| (y - py).abs() > 2.0) {
                if !self.out.ends_with('\n') {
                    self.out.push('\n');
                }
            } else if self.end_x.is_some_and(|end| x - end > unit * 150.0)
                && !self.out.ends_with([' ', '\n'])
            {
                self.out.push(' ');
            }
            match text {
                hayro_cmap::BfString::Char(ch) => self.out.push(ch),
                hayro_cmap::BfString::String(s) => self.out.push_str(&s),
            }
            (self.end_x, self.last_y) = (Some(x + f64::from(advance) * unit), Some(y));
        }
    }
}
