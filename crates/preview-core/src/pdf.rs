//! PDF open/inspect/render/text extraction on top of `hayro`.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use anyhow::{Context as _, Result, anyhow, bail};
use bitefoundry_runtime::safe_text::sanitize_terminal_inline;
pub use hayro::RenderCache;
use hayro::hayro_interpret::font::{Glyph, GlyphRun};
pub use hayro::hayro_interpret::hayro_syntax::Pdf;
use hayro::hayro_interpret::hayro_syntax::object::{
    Array, Dict, MaybeRef, Name, ObjectIdentifier, String as PdfString,
};
use hayro::hayro_interpret::hayro_syntax::{DecryptionError, LoadPdfError};
use hayro::hayro_interpret::{
    BlendMode, ClipPath, Context, Device, DrawMode, DrawProps, Image, ImageDrawProps,
    InterpreterCache, InterpreterSettings, SoftMask, interpret_page,
};
use hayro::kurbo::{Affine, BezPath, Rect};
use hayro::vello_cpu::color::palette::css::WHITE;
use hayro::{PixmapSettings, RenderSettings};
use hayro_cmap::CidFamily;
use hayro_font::{FallbackFontQuery, FontData, FontQuery, FontResolverFn};

use crate::image_svg::check_pixel_budget;
use crate::{OutlineItem, RenderedPage, shared_fontdb};

/// Page count, first-page size (points), lock state, document info and bookmarks.
#[derive(Debug, Clone, Default)]
pub struct PdfInfo {
    pub pages: Option<usize>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub locked: bool,
    pub password_required: bool,
    pub title: Option<String>,
    pub author: Option<String>,
    pub subject: Option<String>,
    pub outline: Vec<OutlineItem>,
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
    let meta = pdf.metadata();
    let field = |raw: &Option<Box<[u8]>>| {
        let text = sanitize_terminal_inline(&decode_text_string(raw.as_deref()?))
            .trim()
            .to_owned();
        (!text.is_empty()).then_some(text)
    };
    Ok(PdfInfo {
        pages: Some(pages.len()),
        width: size.map(|(w, _)| w.round() as u32),
        height: size.map(|(_, h)| h.round() as u32),
        locked: false,
        password_required,
        title: field(&meta.title),
        author: field(&meta.author),
        subject: field(&meta.subject),
        outline: outline(&pdf),
    })
}

/// Decodes a PDF text string: UTF-16BE after a `FE FF` BOM, PDFDocEncoding otherwise.
pub fn decode_text_string(raw: &[u8]) -> String {
    if let Some(utf16) = raw.strip_prefix(&[0xFE, 0xFF]) {
        let units = utf16
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_be_bytes(*c));
        return char::decode_utf16(units)
            .map(|c| c.unwrap_or(char::REPLACEMENT_CHARACTER))
            .collect();
    }
    raw.iter().map(|&b| pdf_doc_char(b)).collect()
}

/// PDFDocEncoding (ISO 32000-1 Annex D): Latin-1 except `0x18..=0x1F` and `0x7F..=0xA0`.
fn pdf_doc_char(b: u8) -> char {
    const LOW: [char; 8] = ['˘', 'ˇ', 'ˆ', '˙', '˝', '˛', '˚', '˜'];
    const HIGH: [char; 33] = [
        '\u{FFFD}', '•', '†', '‡', '…', '—', '–', 'ƒ', '⁄', '‹', '›', '−', '‰', '„', '“', '”', '‘',
        '’', '‚', '™', 'ﬁ', 'ﬂ', 'Ł', 'Œ', 'Š', 'Ÿ', 'Ž', 'ı', 'ł', 'œ', 'š', 'ž', '\u{FFFD}',
    ];
    match b {
        0x18..=0x1F => LOW[usize::from(b - 0x18)],
        0x7F..=0x9F => HIGH[usize::from(b - 0x7F)],
        0xA0 => '€',
        _ => char::from(b),
    }
}

/// Bookmarks in document order with their 1-based target page. A First/Next chain that loops back
/// to a visited item ends there.
pub fn outline(pdf: &Pdf) -> Vec<OutlineItem> {
    let xref = pdf.xref();
    let pages: HashMap<ObjectIdentifier, usize> = (pdf.pages().iter().enumerate())
        .filter_map(|(i, page)| Some((page.raw().obj_id()?, i + 1)))
        .collect();
    let Some(root) = xref
        .get::<Dict<'_>>(xref.root_id())
        .and_then(|catalog| catalog.get::<Dict<'_>>(b"Outlines"))
    else {
        return Vec::new();
    };
    let mut items = Vec::new();
    let mut visited = HashSet::new();
    let mut stack = vec![(root.get_ref(b"First"), 1u8)];
    while let Some((next, level)) = stack.pop() {
        let Some(id) = next.map(ObjectIdentifier::from) else {
            continue;
        };
        if !visited.insert(id) {
            continue;
        }
        let Some(node) = xref.get::<Dict<'_>>(id) else {
            continue;
        };
        let title = node
            .get::<PdfString<'_>>(b"Title")
            .map(|t| {
                sanitize_terminal_inline(&decode_text_string(t.as_bytes()))
                    .trim()
                    .to_owned()
            })
            .unwrap_or_default();
        let page = destination(&node).and_then(|id| pages.get(&id).copied());
        items.push(OutlineItem { level, title, page });
        stack.push((node.get_ref(b"Next"), level));
        stack.push((node.get_ref(b"First"), level.saturating_add(1)));
    }
    items
}

/// The page object an outline item's explicit `/Dest` or `/A /GoTo` destination points at.
fn destination(node: &Dict<'_>) -> Option<ObjectIdentifier> {
    let dest = node.get::<Array<'_>>(b"Dest").or_else(|| {
        let action = node.get::<Dict<'_>>(b"A")?;
        let goto = action.get::<Name<'_>>(b"S")?.as_str() == "GoTo";
        goto.then(|| action.get::<Array<'_>>(b"D"))?
    })?;
    match dest.raw_iter().next()? {
        MaybeRef::Ref(page) => Some(page.into()),
        MaybeRef::NotRef(_) => None,
    }
}

/// Installed families tried for a non-embedded font of each Adobe CJK character collection.
fn cjk_families(family: &CidFamily) -> &'static [&'static str] {
    match family {
        CidFamily::AdobeKorea1 => &[
            "Malgun Gothic",
            "Apple SD Gothic Neo",
            "Noto Sans CJK KR",
            "NanumGothic",
            "UnDotum",
        ],
        CidFamily::AdobeJapan1 => &["Yu Gothic", "Meiryo", "Hiragino Sans", "Noto Sans CJK JP"],
        CidFamily::AdobeGB1 => &["Microsoft YaHei", "PingFang SC", "Noto Sans CJK SC"],
        CidFamily::AdobeCNS1 => &["Microsoft JhengHei", "PingFang TC", "Noto Sans CJK TC"],
        _ => &[],
    }
}

/// The installed face for a non-embedded font: by family or font name, then by PostScript name,
/// then the OS CJK families of its character collection.
pub fn fallback_face(db: &fontdb::Database, query: &FallbackFontQuery) -> Option<fontdb::ID> {
    let weight = if query.is_bold {
        700
    } else {
        query.font_weight.clamp(100, 900) as u16
    };
    let style = if query.is_italic {
        fontdb::Style::Italic
    } else {
        fontdb::Style::Normal
    };
    let find = |name: &str| {
        db.query(&fontdb::Query {
            families: &[fontdb::Family::Name(name)],
            weight: fontdb::Weight(weight),
            stretch: fontdb::Stretch::Normal,
            style,
        })
    };
    [&query.font_family, &query.font_name]
        .into_iter()
        .flatten()
        .find_map(|name| find(name))
        .or_else(|| {
            let ps = query.post_script_name.as_deref()?;
            db.faces()
                .find(|face| face.post_script_name == ps)
                .map(|face| face.id)
        })
        .or_else(|| {
            let collection = query.character_collection.as_ref()?;
            cjk_families(&collection.family)
                .iter()
                .find_map(|name| find(name))
        })
}

/// The bytes and collection (TTC) index of a database face.
pub fn face_data(db: &fontdb::Database, id: fontdb::ID) -> Option<(FontData, u32)> {
    let (source, index) = db.face_source(id)?;
    let data: FontData = match source {
        fontdb::Source::Binary(data) | fontdb::Source::SharedFile(_, data) => data,
        fontdb::Source::File(path) => Arc::new(std::fs::read(path).ok()?),
    };
    Some((data, index))
}

/// hayro's resolver with non-embedded fonts mapped to installed faces. Standard-14 queries and
/// fonts with no installed match keep hayro's bundled fonts.
pub fn font_resolver() -> FontResolverFn {
    static RESOLVER: OnceLock<FontResolverFn> = OnceLock::new();
    RESOLVER
        .get_or_init(|| {
            let default_resolver = InterpreterSettings::default().font_resolver;
            let loaded: Mutex<HashMap<fontdb::ID, (FontData, u32)>> = Mutex::default();
            Arc::new(move |query: &FontQuery| {
                if let FontQuery::Fallback(fallback) = query {
                    let db = shared_fontdb();
                    if let Some(id) = fallback_face(&db, fallback) {
                        let mut loaded = loaded.lock().unwrap_or_else(PoisonError::into_inner);
                        if let Some(face) = loaded.get(&id).cloned().or_else(|| face_data(&db, id))
                        {
                            loaded.insert(id, face.clone());
                            return Some(face);
                        }
                    }
                }
                default_resolver(query)
            })
        })
        .clone()
}

fn settings() -> InterpreterSettings {
    InterpreterSettings {
        font_resolver: font_resolver(),
        ..InterpreterSettings::default()
    }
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
        &settings(),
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
        settings(),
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
    /// Glyph count and first glyph position of the previous run.
    last_run: Option<(usize, Option<Affine>)>,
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
        // Fill-and-stroke text (`2 Tr`) arrives as two identical runs.
        let glyphs = run.glyphs();
        let key = (glyphs.len(), glyphs.first().map(|g| g.transform()));
        if self.last_run.replace(key) == Some(key) {
            return;
        }
        for glyph in glyphs {
            let Some(text) = glyph.as_unicode() else {
                continue;
            };
            let c = glyph.transform().as_coeffs();
            let (x, y) = (c[4], c[5]);
            // Glyph space is 1000 units per em, so `unit` is one glyph unit in user space: a
            // baseline shift over half an em is a new line, a gap over 0.15 em a word break.
            let unit = c[0].hypot(c[1]);
            let advance = match &**glyph {
                Glyph::Outline(g) => g.advance_width(),
                Glyph::Type3(g) => g.advance_width(),
            }
            .unwrap_or(500.0);
            if self.last_y.is_some_and(|py| (y - py).abs() > unit * 500.0) {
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
