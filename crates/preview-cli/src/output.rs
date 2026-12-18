//! One-shot `cat`/`info`/`text`/`render` output to stdout.

#[cfg(feature = "tui")]
use std::borrow::Cow;
use std::io::{self, IsTerminal, Write};
use std::path::Path;

use anyhow::{Context as _, Result, bail};
use bitefoundry_media::{
    DEFAULT_PREVIEW_BG_RGB, FitBox, TerminalGraphicsCaps, TerminalImageProtocol, color_to_rgb,
    compute_halfblock_dims, detect_graphics_caps, encode_png_rgba_fast, halfblock_lines_to_ansi,
    render_ansi_stdout_with_caps, render_halfblocks_rgba, render_kitty_png_fitted,
    resolve_protocol_from_env_map,
};
use bitefoundry_runtime::safe_text::{sanitize_terminal_inline, sanitize_terminal_text};
#[cfg(feature = "tui")]
use bitefoundry_theme::{
    DEFAULT_OSC11_TIMEOUT, TerminalBrightness, TerminalColorTier, detect_terminal_tier,
    probe_terminal_brightness,
};
#[cfg(feature = "tui")]
use bitefoundry_tui_chrome::write_lines_ansi;
#[cfg(feature = "tui")]
use bitefoundry_tui_preview::HtmlTheme;
#[cfg(feature = "cdp")]
use preview_cdp::{CancelHandle, CapturedPage, HtmlInput, NetworkPolicy, capture_html_page};
#[cfg(feature = "cdp")]
use preview_core::image_svg::decode_raster;
use preview_core::{
    FileInfo, FileKind, RenderedPage, Source, code_data, html_md, io as pio, office,
};
use serde_json::{Value, json};

use crate::cli::{CatArgs, CatFormat, InfoArgs, Input, Protocol, RenderArgs, SourceOpts, TextArgs};

/// Background behind transparent pixels in halfblock output.
const BG: (u8, u8, u8) = DEFAULT_PREVIEW_BG_RGB;
const EMPTY: &str = "Empty file: nothing to preview.";
const OLE2: &str =
    "Office document in an OLE2 container (encrypted OOXML or legacy binary Office).";
#[cfg(not(feature = "office"))]
pub(crate) const OFFICE_REQUIRED: &str = "office files require the office feature";

/// Reads `path` (or stdin for `-`) within `--max-bytes` and sniffs its kind.
pub fn load_source(path: &Path, opts: &SourceOpts) -> Result<Source> {
    if path.as_os_str() == "-" {
        let bytes = pio::read_stdin_bounded(opts.max_bytes).context("cannot read stdin")?;
        return Ok(Source::new(opts.name.clone(), bytes, opts.kind));
    }
    let bytes = pio::read_regular_bounded(path, opts.max_bytes, false)
        .with_context(|| format!("cannot read {}", path.display()))?;
    let name = opts
        .name
        .clone()
        .or_else(|| path.file_name().map(|n| n.to_string_lossy().into_owned()));
    let mut source = Source::new(name, bytes, opts.kind);
    if let Ok(canonical) = std::fs::canonicalize(path) {
        if let Some(dir) = canonical.parent() {
            source = source.with_base_dir(dir.to_path_buf());
        }
        source = source.with_path(canonical);
    }
    Ok(source)
}

/// One 1024x768 CSS-pixel page of an HTML source through the local browser: a file is served
/// from its canonical path (so `--as html` works on any extension), stdin is loaded inline.
#[cfg(feature = "cdp")]
pub fn capture_html(
    source: &Source,
    page: usize,
    dpi: f32,
    max_bytes: u64,
    policy: NetworkPolicy,
    cancel: Option<&CancelHandle>,
) -> Result<CapturedPage> {
    let text = source.text();
    let input = match (&source.path, &source.base_dir) {
        (Some(path), Some(base_dir)) => HtmlInput::File {
            path,
            base_dir,
            entry_max_bytes: max_bytes,
        },
        _ => HtmlInput::Inline(&text),
    };
    capture_html_page(input, page, dpi, policy, cancel)
}

/// The selected page as PNG: HTML through the browser, everything else through preview-core.
fn page_png(
    source: &Source,
    page: u32,
    dpi: f32,
    max_bytes: u64,
    password: &str,
) -> Result<Vec<u8>> {
    #[cfg(feature = "cdp")]
    if source.kind == FileKind::Html {
        let policy = NetworkPolicy::PublicAndLocal;
        return Ok(capture_html(source, page_index(page), dpi, max_bytes, policy, None)?.png);
    }
    let _ = max_bytes;
    source.render(page_index(page), dpi, password)?.to_png()
}

/// The PDF password from `--password-env`, or `""`.
pub fn password(opts: &SourceOpts) -> Result<String> {
    match &opts.password_env {
        Some(var) => {
            std::env::var(var).with_context(|| format!("environment variable {var} is not set"))
        }
        None => Ok(String::new()),
    }
}

fn load(input: &Input) -> Result<(Source, String)> {
    Ok((
        load_source(&input.file, &input.source)?,
        password(&input.source)?,
    ))
}

pub(crate) struct OfficeInspect {
    pub format: &'static str,
    pub error: Option<String>,
}

pub(crate) fn office_metadata(source: &Source) -> OfficeInspect {
    let name = source.name.as_deref().unwrap_or_default();
    let legacy = office::legacy_format(name);
    let error = if legacy.is_some() {
        Some("legacy binary Office format (.doc/.xls/.ppt) has no extractable text".into())
    } else if office::is_ole2(&source.bytes) {
        Some(OLE2.into())
    } else {
        None
    };
    OfficeInspect {
        format: legacy
            .or_else(|| office::office_app(name))
            .unwrap_or("unknown"),
        error,
    }
}

pub(crate) fn info_value(source: &Source, info: &FileInfo, _max_bytes: u64) -> Result<Value> {
    let mut value = serde_json::to_value(info)?;
    if source.kind == FileKind::Office {
        #[cfg(feature = "office")]
        let details = crate::office_text::inspect_office(source, _max_bytes);
        #[cfg(not(feature = "office"))]
        let details = office_metadata(source);
        value["format"] = json!(details.format);
        if let Some(error) = details.error {
            value["error"] = json!(sanitize_terminal_inline(&error));
        }
    }
    Ok(value)
}

pub fn info(args: &InfoArgs) -> Result<()> {
    let (source, password) = load(&args.input)?;
    let info = source.info(&password)?;
    let mut out = io::stdout().lock();
    let value = info_value(&source, &info, args.input.source.max_bytes)?;
    if args.json {
        serde_json::to_writer_pretty(&mut out, &value)?;
        writeln!(out)?;
        return Ok(());
    }
    writeln!(out, "kind: {}", info.kind)?;
    if let Some(name) = &info.name {
        writeln!(out, "name: {}", sanitize_terminal_inline(name))?;
    }
    writeln!(out, "bytes: {}", info.bytes)?;
    if let Some(pages) = info.pages {
        writeln!(out, "pages: {pages}")?;
    }
    if let (Some(w), Some(h)) = (info.width, info.height) {
        writeln!(out, "size: {w}x{h}")?;
    }
    if info.kind == FileKind::Pdf {
        writeln!(out, "locked: {}", info.locked)?;
        writeln!(out, "password_required: {}", info.password_required)?;
    }
    for (label, value) in [
        ("title", &info.title),
        ("author", &info.author),
        ("subject", &info.subject),
    ] {
        if let Some(value) = value {
            writeln!(out, "{label}: {value}")?;
        }
    }
    if source.bytes.is_empty() {
        writeln!(out, "{EMPTY}")?;
    } else if let Some(error) = value["error"].as_str() {
        writeln!(out, "error: {error}")?;
    } else if info.kind == FileKind::Office
        && let Some(app) = info.name.as_deref().and_then(office::office_app)
    {
        writeln!(out, "app: {app}")?;
    }
    if !info.outline.is_empty() {
        writeln!(out, "outline:")?;
        for item in &info.outline {
            let indent = "  ".repeat(usize::from(item.level));
            match item.page {
                Some(page) => writeln!(out, "{indent}{} (p. {page})", item.title)?,
                None => writeln!(out, "{indent}{}", item.title)?,
            }
        }
    }
    Ok(())
}

pub fn text(args: &TextArgs) -> Result<()> {
    let (source, password) = load(&args.input)?;
    let pages = args.pages.map(|r| (r.first, r.last));
    let extracted = match source.kind {
        #[cfg(feature = "office")]
        FileKind::Office => crate::office_text::extract_office_text(
            &source,
            args.input.source.max_bytes,
            args.max_chars,
        )?,
        #[cfg(not(feature = "office"))]
        FileKind::Office => bail!(OFFICE_REQUIRED),
        _ => source.extract_text(&password, pages, 100, args.max_chars)?,
    };
    let mut out = io::stdout().lock();
    if args.json {
        serde_json::to_writer_pretty(&mut out, &extracted)?;
    } else {
        out.write_all(extracted.text.trim_end().as_bytes())?;
    }
    writeln!(out)?;
    Ok(())
}

pub fn render(args: &RenderArgs) -> Result<()> {
    let (source, password) = load(&args.input)?;
    let max_bytes = args.input.source.max_bytes;
    let png = page_png(&source, args.page, args.dpi, max_bytes, &password)?;
    match &args.out {
        Some(path) => pio::write_new_file(path, &png)
            .with_context(|| format!("cannot create {}", path.display()))?,
        None => {
            let mut out = io::stdout().lock();
            if out.is_terminal() {
                bail!("refusing to write PNG to a terminal: redirect stdout or pass --out NEW.png");
            }
            out.write_all(&png)?;
            out.flush()?;
        }
    }
    Ok(())
}

pub fn cat(args: &CatArgs) -> Result<()> {
    let (source, password) = load(&args.input)?;
    let tty = io::stdout().is_terminal();
    let (term_cols, term_rows) = crossterm::terminal::size()
        .ok()
        .filter(|_| tty)
        .map_or((80, 24), |(c, r)| (c, r.saturating_sub(1)));
    let cols = args.width.unwrap_or(term_cols).max(1);
    let rows = args.height.unwrap_or(term_rows).max(1);
    let format = match args.format {
        CatFormat::Auto if source.kind.is_visual() && (tty || args.protocol != Protocol::Auto) => {
            CatFormat::Image
        }
        CatFormat::Auto if source.kind.is_visual() => CatFormat::Halfblock,
        CatFormat::Auto => CatFormat::Text,
        other => other,
    };
    let max_bytes = args.input.source.max_bytes;
    let page = || match source.kind {
        #[cfg(feature = "cdp")]
        FileKind::Html => decode_raster(&page_png(
            &source, args.page, args.dpi, max_bytes, &password,
        )?),
        _ => source.render(page_index(args.page), args.dpi, &password),
    };
    let mut out = io::stdout().lock();
    match format {
        #[cfg(feature = "tui")]
        CatFormat::Text if matches!(source.kind, FileKind::Html | FileKind::Markdown) => {
            let tier = detect_terminal_tier();
            let light = tty
                && tier != TerminalColorTier::NoColor
                && io::stdin().is_terminal()
                && probe_terminal_brightness(DEFAULT_OSC11_TIMEOUT)
                    == Some(TerminalBrightness::Light);
            let theme = if light {
                HtmlTheme::light()
            } else {
                HtmlTheme::dark()
            };
            write_rich_text(&mut out, &source, cols, tty, tier, &theme)?;
        }
        CatFormat::Text => {
            let text = text_view(&source, &password, args.page, cols)?;
            out.write_all(
                sanitize_terminal_text(&text)
                    .trim_end_matches('\n')
                    .as_bytes(),
            )?;
            writeln!(out)?;
        }
        CatFormat::Halfblock => {
            let page = page()?;
            let (c, r) = halfblock_size(&page, cols, rows);
            let lines = render_halfblocks_rgba(&page.rgba, page.width, page.height, c, r, BG)?;
            out.write_all(halfblock_lines_to_ansi(&lines, c, r).as_bytes())?;
        }
        CatFormat::HalfblockJson => {
            let page = page()?;
            let (c, r) = halfblock_size(&page, cols, rows);
            let lines = render_halfblocks_rgba(&page.rgba, page.width, page.height, c, r, BG)?;
            let rgb = |color: Option<_>| {
                let (r, g, b) = color.map_or(BG, |c| color_to_rgb(c, BG));
                [r, g, b]
            };
            let lines: Vec<Vec<_>> = lines
                .iter()
                .map(|line| {
                    line.spans
                        .iter()
                        .flat_map(|span| {
                            let (fg, bg) = (rgb(span.style.fg), rgb(span.style.bg));
                            span.content.chars().map(
                                move |ch| json!({ "fg": fg, "bg": bg, "text": ch.to_string() }),
                            )
                        })
                        .collect()
                })
                .collect();
            serde_json::to_writer(&mut out, &json!({ "cols": c, "rows": r, "lines": lines }))?;
            writeln!(out)?;
        }
        CatFormat::Image => {
            let png = match source.kind {
                FileKind::Html => page_png(&source, args.page, args.dpi, max_bytes, &password)?,
                _ => {
                    let page = page()?;
                    encode_png_rgba_fast(&page.rgba, page.width, page.height)?
                }
            };
            let pref = args.protocol.preference();
            let mut caps = detect_graphics_caps(pref);
            if args.protocol != Protocol::Auto {
                caps.protocol = resolve_protocol_from_env_map(pref, &Default::default());
            }
            let image = if caps.protocol == TerminalImageProtocol::Kitty {
                render_kitty_png_fitted(&png, args.width, args.height, caps.cell_px)?
            } else {
                render_ansi_stdout_with_caps(&png, cols, rows, caps)?
            };
            out.write_all(image.as_bytes())?;
        }
        CatFormat::Auto => unreachable!("auto is resolved above"),
    }
    out.flush()?;
    Ok(())
}

fn page_index(page: u32) -> usize {
    page.saturating_sub(1) as usize
}

/// Halfblock grid size (cells) that fits `page` into `cols` x `rows`.
fn halfblock_size(page: &RenderedPage, cols: u16, rows: u16) -> (u16, u16) {
    let cell_px = TerminalGraphicsCaps::default().cell_px;
    let fit = FitBox::fixed(cols, rows);
    let (c, subrows) = compute_halfblock_dims(page.width, page.height, fit, cell_px);
    (c as u16, (subrows / 2).max(1) as u16)
}

/// HTML/Markdown for `cat --format text`: styled ANSI on a color terminal, else plain text.
#[cfg(feature = "tui")]
fn write_rich_text(
    out: &mut impl Write,
    source: &Source,
    width: u16,
    tty: bool,
    tier: TerminalColorTier,
    theme: &HtmlTheme,
) -> Result<()> {
    let tier = if tty {
        tier
    } else {
        TerminalColorTier::NoColor
    };
    let theme = (tier != TerminalColorTier::NoColor).then_some(theme);
    let mut lines = html_md::render_for_cat(source.kind, &source.text(), width, theme).lines;
    if lines.is_empty() {
        writeln!(out)?;
        return Ok(());
    }
    for span in lines.iter_mut().flat_map(|line| line.spans.iter_mut()) {
        span.content = Cow::Owned(sanitize_terminal_inline(&span.content).into_owned());
    }
    write_lines_ansi(out, &lines, tier)?;
    Ok(())
}

/// The document as text for `cat --format text`.
fn text_view(source: &Source, password: &str, page: u32, width: u16) -> Result<String> {
    Ok(match source.kind {
        _ if source.bytes.is_empty() => EMPTY.to_owned(),
        FileKind::Pdf => {
            let index = page_index(page);
            source
                .extract_text(password, Some((index, index)), width, usize::MAX)?
                .text
        }
        FileKind::Html | FileKind::Markdown => {
            html_md::render_for_cat(source.kind, &source.text(), width, None)
                .lines
                .iter()
                .map(|line| line.to_string())
                .collect::<Vec<_>>()
                .join("\n")
        }
        FileKind::Image => bail!("images have no text form; use --format image or halfblock"),
        FileKind::Binary => bail!("binary file: nothing to print as text"),
        FileKind::Office => {
            let name = source.name.as_deref();
            let size = source.bytes.len();
            match name.and_then(office::office_app) {
                _ if name.is_some_and(office::is_legacy_office) => {
                    office::LEGACY_OFFICE_MESSAGE.to_owned()
                }
                Some(_) if office::is_ole2(&source.bytes) => OLE2.to_owned(),
                Some(app) => {
                    format!(
                        "Office document ({size} bytes): open it with the BiteFoundry {app} app."
                    )
                }
                None => format!("Office document ({size} bytes) of unknown format."),
            }
        }
        _ => code_data::source_lines(source, true)?.join("\n"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn office_text_names_no_app_for_legacy_or_unnamed_documents() {
        let ole2 = b"\xD0\xCF\x11\xE0\xA1\xB1\x1A\xE1\0junk".to_vec();
        for name in ["old.doc", "old.xls", "old.ppt"] {
            let source = Source::new(Some(name.into()), ole2.clone(), None);
            let text = text_view(&source, "", 1, 80).unwrap();
            assert_eq!(text, office::LEGACY_OFFICE_MESSAGE, "{name}");
        }
        let stdin = Source::new(None, ole2, Some(FileKind::Office));
        let text = text_view(&stdin, "", 1, 80).unwrap();
        assert!(
            text.starts_with("Office document") && !text.contains("docx"),
            "{text}"
        );
    }

    #[cfg(feature = "tui")]
    fn rich(kind: FileKind, raw: &str, tty: bool, tier: TerminalColorTier) -> String {
        let source = Source::new(None, raw.as_bytes().to_vec(), Some(kind));
        let mut out = Vec::new();
        write_rich_text(&mut out, &source, 80, tty, tier, &HtmlTheme::dark()).unwrap();
        String::from_utf8(out).unwrap()
    }

    #[cfg(feature = "tui")]
    #[test]
    fn rich_cat_styles_text_but_never_passes_embedded_escapes() {
        let evil = "clip \x1b]52;c;YQ==\x07 and \x1b[31mred";
        for (kind, raw) in [
            (FileKind::Markdown, format!("# Title\n\n{evil}\n")),
            (FileKind::Html, format!("<h1>Title</h1><p>{evil}</p>")),
        ] {
            let ansi = rich(kind, &raw, true, TerminalColorTier::TrueColor);
            assert!(
                ansi.contains("Title") && ansi.contains("\x1b[0m"),
                "{ansi:?}"
            );
            assert!(
                !ansi.contains("\x1b]52") && !ansi.contains("\x1b[31m"),
                "{ansi:?}"
            );
            for (tty, tier) in [
                (true, TerminalColorTier::NoColor),
                (false, TerminalColorTier::TrueColor),
            ] {
                let plain = rich(kind, &raw, tty, tier);
                assert!(
                    plain.contains("Title") && !plain.contains('\x1b'),
                    "{plain:?}"
                );
            }
        }
    }
}
