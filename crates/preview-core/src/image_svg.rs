//! Raster image decoding and SVG/SVGZ rasterization with pixel budgets.

use std::borrow::Cow;
use std::io::{Cursor, Read};
use std::sync::Arc;

use anyhow::{Context as _, Result, bail};
use image::{DynamicImage, ImageDecoder, ImageReader};
use resvg::tiny_skia::{Pixmap, Transform};
use resvg::usvg::{ImageHrefResolver, ImageKind, Options, Tree};

use crate::RenderedPage;

/// Largest accepted width or height of any decoded or rendered buffer.
pub const MAX_IMAGE_DIM: u32 = 16_384;
/// Largest accepted RGBA8 buffer (256 MiB).
pub const MAX_DECODED_RGBA_BYTES: u64 = 256 * 1024 * 1024;
/// Largest accepted SVG source after gzip decompression (32 MiB).
pub const MAX_SVG_BYTES: u64 = 32 * 1024 * 1024;

/// Fails unless a `width` x `height` RGBA8 buffer fits [`MAX_IMAGE_DIM`] and
/// [`MAX_DECODED_RGBA_BYTES`].
pub fn check_pixel_budget(width: u32, height: u32) -> Result<()> {
    if width == 0 || height == 0 {
        bail!("image has no pixels ({width}x{height})");
    }
    if width > MAX_IMAGE_DIM || height > MAX_IMAGE_DIM {
        bail!("image {width}x{height} exceeds the {MAX_IMAGE_DIM}px dimension limit");
    }
    let bytes = u64::from(width)
        .checked_mul(u64::from(height))
        .and_then(|px| px.checked_mul(4));
    if bytes.is_none_or(|b| b > MAX_DECODED_RGBA_BYTES) {
        bail!("image {width}x{height} exceeds the {MAX_DECODED_RGBA_BYTES}-byte pixel budget");
    }
    Ok(())
}

/// Width and height of a PNG/JPEG/GIF/WebP/BMP/ICO/TIFF image without decoding pixels.
pub fn raster_dimensions(bytes: &[u8]) -> Result<(u32, u32)> {
    Ok(ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()?
        .into_dimensions()?)
}

/// Checks a raster decoder's dimensions and output buffer size against [`MAX_IMAGE_DIM`] and
/// [`MAX_DECODED_RGBA_BYTES`].
fn check_decoder_budget(width: u32, height: u32, total_bytes: u64) -> Result<()> {
    check_pixel_budget(width, height)?;
    if total_bytes > MAX_DECODED_RGBA_BYTES {
        bail!("image {width}x{height} exceeds the {MAX_DECODED_RGBA_BYTES}-byte pixel budget");
    }
    Ok(())
}

/// Checks a candidate raster payload's header and returns its RGBA8 size (`width * height * 4`).
///
/// Returns `Ok(None)` when `bytes` does not decode as a recognized raster header so non-image
/// assets sharing short magic prefixes (such as `BM` or `P1` in CSS/HTML) are not rejected here.
#[cfg(feature = "pixel-html")]
pub(crate) fn check_raster_rgba_bytes(bytes: &[u8]) -> Result<Option<u64>> {
    let Ok(reader) = ImageReader::new(Cursor::new(bytes)).with_guessed_format() else {
        return Ok(None);
    };
    if reader.format().is_none() {
        return Ok(None);
    }
    let Ok(decoder) = reader.into_decoder() else {
        return Ok(None);
    };
    let (width, height) = decoder.dimensions();
    check_decoder_budget(width, height, decoder.total_bytes())?;
    Ok(Some(u64::from(width) * u64::from(height) * 4))
}

/// Decodes a raster image to straight RGBA8 after checking its header against the budget.
pub fn decode_raster(bytes: &[u8]) -> Result<RenderedPage> {
    let decoder = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()?
        .into_decoder()
        .context("unsupported or corrupt image")?;
    let (width, height) = decoder.dimensions();
    check_decoder_budget(width, height, decoder.total_bytes())?;
    let rgba = DynamicImage::from_decoder(decoder)?.into_rgba8();
    Ok(RenderedPage {
        width,
        height,
        rgba: rgba.into_raw(),
    })
}

/// SVG source bytes, gunzipping SVGZ up to [`MAX_SVG_BYTES`].
fn svg_source(bytes: &[u8]) -> Result<Cow<'_, [u8]>> {
    if !bytes.starts_with(&[0x1f, 0x8b]) {
        if bytes.len() as u64 > MAX_SVG_BYTES {
            bail!("SVG exceeds {MAX_SVG_BYTES} bytes");
        }
        return Ok(Cow::Borrowed(bytes));
    }
    let mut out = Vec::new();
    flate2::read::GzDecoder::new(bytes)
        .take(MAX_SVG_BYTES + 1)
        .read_to_end(&mut out)
        .context("corrupt SVGZ")?;
    if out.len() as u64 > MAX_SVG_BYTES {
        bail!("SVGZ expands beyond {MAX_SVG_BYTES} bytes");
    }
    Ok(Cow::Owned(out))
}

/// Embedded `data:` images only: external hrefs never resolve, rasters must fit the pixel budget,
/// nested SVG must be uncompressed and of a sane size.
fn resolve_data(mime: &str, data: Arc<Vec<u8>>, opts: &Options) -> Option<ImageKind> {
    if data.len() as u64 > MAX_SVG_BYTES || data.starts_with(&[0x1f, 0x8b]) {
        return None;
    }
    if mime != "image/svg+xml" {
        let (w, h) = raster_dimensions(&data).ok()?;
        check_pixel_budget(w, h).ok()?;
    }
    let kind = (ImageHrefResolver::default_data_resolver())(mime, data, opts)?;
    if let ImageKind::SVG(tree) = &kind {
        let size = tree.size();
        check_pixel_budget(size.width().ceil() as u32, size.height().ceil() as u32).ok()?;
    }
    Some(kind)
}

fn parse_svg(bytes: &[u8]) -> Result<Tree> {
    let source = svg_source(bytes)?;
    let options = Options {
        resources_dir: None,
        fontdb: crate::shared_fontdb(),
        image_href_resolver: ImageHrefResolver {
            resolve_data: Box::new(resolve_data),
            resolve_string: Box::new(|_, _| None),
        },
        ..Options::default()
    };
    Tree::from_data_nested(&source, &options).context("invalid SVG")
}

/// Intrinsic SVG size in CSS pixels.
pub fn svg_dimensions(bytes: &[u8]) -> Result<(u32, u32)> {
    let size = parse_svg(bytes)?.size();
    Ok((size.width().ceil() as u32, size.height().ceil() as u32))
}

/// Rasterizes SVG/SVGZ at `scale` x its intrinsic size to straight RGBA8.
pub fn render_svg(bytes: &[u8], scale: f32) -> Result<RenderedPage> {
    let tree = parse_svg(bytes)?;
    let size = tree.size();
    let (w, h) = (
        (size.width() * scale).ceil(),
        (size.height() * scale).ceil(),
    );
    if !(w.is_finite() && h.is_finite()) || w > MAX_IMAGE_DIM as f32 || h > MAX_IMAGE_DIM as f32 {
        bail!("SVG {w}x{h} exceeds the {MAX_IMAGE_DIM}px dimension limit");
    }
    let (width, height) = (w as u32, h as u32);
    check_pixel_budget(width, height)?;
    let mut pixmap = Pixmap::new(width, height).context("cannot allocate SVG canvas")?;
    resvg::render(
        &tree,
        Transform::from_scale(scale, scale),
        &mut pixmap.as_mut(),
    );
    let rgba = pixmap
        .pixels()
        .iter()
        .flat_map(|p| {
            let c = p.demultiply();
            [c.red(), c.green(), c.blue(), c.alpha()]
        })
        .collect();
    Ok(RenderedPage {
        width,
        height,
        rgba,
    })
}
