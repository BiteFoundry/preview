//! Format, sniffing, budget and file-safety tests for preview-core.

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use flate2::Compression;
use flate2::write::GzEncoder;
use hayro_cmap::{CharacterCollection, CidFamily};
use hayro_font::FallbackFontQuery;
use image::ImageEncoder as _;
use preview_core::{FileKind, Source, code_data, html_md, io, office, pdf, sniff};
use unicode_width::UnicodeWidthStr as _;

const LOCKED: &str = "<< /Filter /Standard /V 1 /R 2 /O <abababababababababababababababababababababababababababababababab> /U <abababababababababababababababababababababababababababababababab> /P -4 >>";
const SVG_RED: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" width="40" height="20"><rect width="40" height="20" fill="red"/></svg>"#;

fn source(name: &str, bytes: impl Into<Vec<u8>>) -> Source {
    Source::new(Some(name.to_owned()), bytes.into(), None)
}

fn temp_dir() -> PathBuf {
    static N: AtomicUsize = AtomicUsize::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let n = N.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("preview-core-{}-{nanos}-{n}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn gzip(bytes: &[u8]) -> Vec<u8> {
    let mut encoder = GzEncoder::new(Vec::new(), Compression::fast());
    encoder.write_all(bytes).unwrap();
    encoder.finish().unwrap()
}

fn png(width: u32, height: u32, rgba: [u8; 4]) -> Vec<u8> {
    let image = image::RgbaImage::from_pixel(width, height, image::Rgba(rgba));
    let mut out = Vec::new();
    image::codecs::png::PngEncoder::new(&mut out)
        .write_image(&image, width, height, image::ExtendedColorType::Rgba8)
        .unwrap();
    out
}

fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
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
                out.push(ALPHABET[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// RGBA of the pixel at (x, y).
fn pixel(page: &preview_core::RenderedPage, x: u32, y: u32) -> [u8; 4] {
    let i = ((y * page.width + x) * 4) as usize;
    page.rgba[i..i + 4].try_into().unwrap()
}

/// A minimal PDF with one Helvetica text line per page and a correct xref table.
fn pdf(pages: &[&str], size: (u32, u32), encrypt: Option<&str>) -> Vec<u8> {
    let mut objects = pdf_objects(pages, size);
    let mut trailer = String::new();
    if let Some(dict) = encrypt {
        objects.push(dict.to_owned());
        trailer = format!(
            " /Encrypt {} 0 R /ID [<00112233445566778899aabbccddeeff><00112233445566778899aabbccddeeff>]",
            objects.len()
        );
    }
    assemble(&objects, &trailer)
}

/// Objects 1 (catalog), 2 (page tree), `3 + 2i` (page i), `4 + 2i` (its content) and the font.
fn pdf_objects(pages: &[&str], size: (u32, u32)) -> Vec<String> {
    let n = pages.len();
    let font = 3 + 2 * n;
    let kids: Vec<String> = (0..n).map(|i| format!("{} 0 R", 3 + 2 * i)).collect();
    let mut objects = vec![
        "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
        format!("<< /Type /Pages /Kids [{}] /Count {n} >>", kids.join(" ")),
    ];
    for (i, text) in pages.iter().enumerate() {
        let content = format!(
            "BT /F1 18 Tf 72 {} Td ({text}) Tj ET",
            size.1.saturating_sub(72)
        );
        objects.push(format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 {} {}] /Resources << /Font << /F1 {font} 0 R >> >> /Contents {} 0 R >>",
            size.0,
            size.1,
            4 + 2 * i
        ));
        objects.push(format!(
            "<< /Length {} >>\nstream\n{content}\nendstream",
            content.len()
        ));
    }
    objects.push("<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_owned());
    objects
}

/// Numbers `objects` from 1 (the first is the catalog) and writes the xref table and trailer.
fn assemble(objects: &[String], trailer: &str) -> Vec<u8> {
    let mut out = String::from("%PDF-1.4\n");
    let mut offsets = Vec::new();
    for (i, object) in objects.iter().enumerate() {
        offsets.push(out.len());
        out += &format!("{} 0 obj\n{object}\nendobj\n", i + 1);
    }
    let xref = out.len();
    out += &format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1);
    for offset in offsets {
        out += &format!("{offset:010} 00000 n \n");
    }
    out += &format!(
        "trailer\n<< /Size {} /Root 1 0 R{trailer} >>\nstartxref\n{xref}\n%%EOF\n",
        objects.len() + 1
    );
    out.into_bytes()
}

fn stream(data: &str) -> String {
    format!("<< /Length {} >>\nstream\n{data}\nendstream", data.len())
}

#[test]
fn html_content_wins_over_image_extensions() {
    let html = "<!doctype html><html><body><p>hi</p></body></html>";
    assert_eq!(source("x.ico", html).kind, FileKind::Html);
    assert_eq!(source("x.png", html).kind, FileKind::Html);
}

#[test]
fn ico_and_tiff_magic_win_over_extension() {
    assert_eq!(
        source("a.txt", [0, 0, 1, 0, 1, 0, 16, 16, 0, 0]).kind,
        FileKind::Image
    );
    assert_eq!(source("a.txt", *b"II*\0\x08\0\0\0").kind, FileKind::Image);
    assert_eq!(source("a.dat", *b"MM\0*\0\0\0\x08").kind, FileKind::Image);
}

#[test]
fn unnamed_svgz_is_svg_and_renders() {
    let svgz = Source::new(None, gzip(SVG_RED.as_bytes()), None);
    assert_eq!(svgz.kind, FileKind::Svg);
    let page = svgz.render(0, 96.0, "").unwrap();
    assert_eq!((page.width, page.height), (40, 20));
    assert_eq!(pixel(&page, 20, 10), [255, 0, 0, 255]);
}

#[test]
fn utf8_cut_at_sample_boundary_stays_text() {
    for boundary in [512, 4096] {
        let mut text = "a".repeat(boundary - 1);
        text.push_str("가나다 more text\n");
        let sample = &text.as_bytes()[..boundary];
        assert!(
            std::str::from_utf8(sample).is_err(),
            "sample must end inside a character"
        );
        assert_eq!(sniff(Some("notes.txt"), sample, true), FileKind::Text);
        assert_eq!(sniff(None, sample, true), FileKind::Text);
    }
}

#[test]
fn office_zip_needs_an_office_extension() {
    let zip = b"PK\x03\x04\x14\0\0\0\x08\0junkjunkjunk".to_vec();
    assert_eq!(source("report.docx", zip.clone()).kind, FileKind::Office);
    assert_eq!(source("sheet.xlsm", zip.clone()).kind, FileKind::Office);
    assert_eq!(source("archive.zip", zip).kind, FileKind::Binary);
}

#[test]
fn ole2_office_names_are_office_and_legacy_names_are_marked() {
    let ole2 = b"\xD0\xCF\x11\xE0\xA1\xB1\x1A\xE1\0\0\0\0junk\0\x01\x02".to_vec();
    for name in ["secret.docx", "secret.XLSX", "deck.pptm"] {
        assert_eq!(source(name, ole2.clone()).kind, FileKind::Office, "{name}");
        assert!(!office::is_legacy_office(name), "{name}");
    }
    for name in ["old.doc", "old.XLS", "old.ppt"] {
        assert_eq!(source(name, ole2.clone()).kind, FileKind::Office, "{name}");
        assert!(office::is_legacy_office(name), "{name}");
    }
    assert_eq!(source("thumbs.db", ole2.clone()).kind, FileKind::Binary);
    assert_eq!(
        source("old.doc", b"\0\x01\x02junk".to_vec()).kind,
        FileKind::Binary
    );
}

#[test]
fn svg_external_references_are_not_loaded() {
    let dir = temp_dir();
    let green = dir.join("green.png");
    std::fs::write(&green, png(4, 4, [0, 255, 0, 255])).unwrap();
    let absolute = green.display().to_string().replace('\\', "/");
    for href in [
        absolute.clone(),
        format!("file:///{absolute}"),
        "green.png".into(),
        "https://example.invalid/x.png".into(),
    ] {
        let svg = format!(
            r#"<svg xmlns="http://www.w3.org/2000/svg" width="10" height="10"><image href="{href}" width="10" height="10"/></svg>"#
        );
        let page = source("ext.svg", svg).render(0, 96.0, "").unwrap();
        assert_eq!(
            pixel(&page, 5, 5)[3],
            0,
            "external image {href} must not be drawn"
        );
    }
}

#[test]
fn embedded_png_is_rendered() {
    let data = base64(&png(4, 4, [0, 255, 0, 255]));
    let svg = format!(
        r#"<svg xmlns="http://www.w3.org/2000/svg" width="10" height="10"><image href="data:image/png;base64,{data}" width="10" height="10"/></svg>"#
    );
    let page = source("embedded.svg", svg).render(0, 96.0, "").unwrap();
    assert_eq!(pixel(&page, 5, 5), [0, 255, 0, 255]);
}

#[test]
fn embedded_svgz_is_not_rendered() {
    let data = base64(&gzip(SVG_RED.as_bytes()));
    let svg = format!(
        r#"<svg xmlns="http://www.w3.org/2000/svg" width="10" height="10"><image href="data:image/svg+xml;base64,{data}" width="10" height="10"/></svg>"#
    );
    let page = source("nested.svg", svg).render(0, 96.0, "").unwrap();
    assert_eq!(pixel(&page, 5, 5)[3], 0);
}

#[test]
fn svgz_bomb_is_rejected() {
    let mut svg =
        String::from(r#"<svg xmlns="http://www.w3.org/2000/svg" width="10" height="10"><!--"#);
    svg.push_str(&" ".repeat(40 * 1024 * 1024));
    svg.push_str("--></svg>");
    let bomb = source("bomb.svgz", gzip(svg.as_bytes()));
    assert_eq!(bomb.kind, FileKind::Svg);
    assert!(bomb.render(0, 96.0, "").is_err());
    assert!(bomb.info("").is_err());
}

#[test]
fn oversized_raster_is_rejected_before_decoding() {
    let wide = source("wide.png", png(16_385, 1, [0, 0, 0, 255]));
    assert_eq!(wide.kind, FileKind::Image);
    assert!(wide.render(0, 150.0, "").is_err());
    let ok = source("ok.png", png(3, 2, [1, 2, 3, 255]))
        .render(0, 150.0, "")
        .unwrap();
    assert_eq!((ok.width, ok.height, ok.rgba.len()), (3, 2, 24));
}

#[test]
fn sixteen_bit_raster_over_decoded_budget_is_rejected() {
    // 6144x6144 RGBA8 is 144 MiB (passes check_pixel_budget), RGBA16 is 288 MiB (> 256 MiB).
    assert!(preview_core::image_svg::check_pixel_budget(6144, 6144).is_ok());
    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&6144_u32.to_be_bytes());
    ihdr.extend_from_slice(&6144_u32.to_be_bytes());
    ihdr.extend_from_slice(&[16, 6, 0, 0, 0]);
    let mut data = b"\x89PNG\r\n\x1a\n".to_vec();
    fn push_chunk(out: &mut Vec<u8>, kind: &[u8; 4], payload: &[u8]) {
        let mut crc: u32 = 0xffff_ffff;
        for &b in kind.iter().chain(payload.iter()) {
            crc ^= u32::from(b);
            for _ in 0..8 {
                crc = if crc & 1 != 0 {
                    (crc >> 1) ^ 0xedb8_8320
                } else {
                    crc >> 1
                };
            }
        }
        out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        out.extend_from_slice(kind);
        out.extend_from_slice(payload);
        out.extend_from_slice(&(!crc).to_be_bytes());
    }
    push_chunk(&mut data, b"IHDR", &ihdr);
    push_chunk(
        &mut data,
        b"IDAT",
        &[
            0x08, 0x1d, 0x01, 0x00, 0x00, 0xff, 0xff, 0x00, 0x00, 0x00, 0x01,
        ],
    );
    push_chunk(&mut data, b"IEND", &[]);
    let err = source("deep.png", data).render(0, 150.0, "").unwrap_err();
    assert!(err.to_string().contains("pixel budget"), "{err:#}");
}

#[test]
fn oversized_pdf_pages_are_rejected() {
    let huge = source("huge.pdf", pdf(&["x"], (10_000, 10_000), None));
    assert!(huge.render(0, 150.0, "").is_err());
    let wide = source("wide.pdf", pdf(&["x"], (100_000, 100), None));
    assert!(wide.render(0, 72.0, "").is_err());
    assert!(
        source("a.pdf", pdf(&["x"], (612, 792), None))
            .render(0, 301.0, "")
            .is_err()
    );
}

#[test]
fn html_and_markdown_are_not_rendered_as_images() {
    let html = source("a.html", "<h1>Hi</h1>")
        .render(0, 96.0, "")
        .unwrap_err();
    assert_eq!(
        html.to_string(),
        "html pixel rendering requires the cdp feature"
    );
    let md = source("a.md", "# Hi\n").render(0, 96.0, "").unwrap_err();
    assert_eq!(
        md.to_string(),
        "markdown files are rendered as rich text and cannot be rendered as an image"
    );
}

#[test]
fn unc_paths_are_recognized_only_on_windows() {
    let unc = io::is_unc_path(Path::new(r"\\server\share\a.png"));
    assert_eq!(unc, cfg!(windows));
    assert_eq!(
        io::is_unc_path(Path::new(r"\\?\UNC\server\share\a.png")),
        cfg!(windows)
    );
    assert!(!io::is_unc_path(Path::new(r"C:\dir\a.png")));
    assert!(!io::is_unc_path(Path::new("dir/a.png")));
}

#[test]
fn korean_image_source_does_not_panic() {
    let html = source(
        "report.html",
        r#"<h1>보고서</h1><p>표</p><img src="보고서표.png" alt="표">"#,
    );
    assert_eq!(html.kind, FileKind::Html);
    let info = html.info("").unwrap();
    assert_eq!(info.outline[0].title, "보고서");
    let text = html.extract_text("", None, 80, usize::MAX).unwrap().text;
    assert!(text.contains("보고서"));
    for width in [0, 1, 3, 80] {
        let _ = html_md::render(
            FileKind::Html,
            &html.text(),
            width,
            &bitefoundry_html::HtmlTheme::no_color(),
        );
    }
}

#[test]
fn pdf_pages_text_and_budget() {
    let doc = source(
        "two.pdf",
        pdf(&["Hello World", "Second page"], (612, 792), None),
    );
    let info = doc.info("").unwrap();
    assert_eq!(
        (info.pages, info.locked, info.password_required),
        (Some(2), false, false)
    );
    let all = doc.extract_text("", None, 80, usize::MAX).unwrap();
    assert!(all.text.contains("Hello World") && all.text.contains("Second page"));
    let second = doc.extract_text("", Some((1, 1)), 80, usize::MAX).unwrap();
    assert_eq!(second.text.trim(), "Second page");
    let cut = doc.extract_text("", None, 80, 5).unwrap();
    assert_eq!((cut.text.as_str(), cut.truncated), ("Hello", true));
    let page = doc.render(1, 72.0, "").unwrap();
    assert_eq!((page.width, page.height), (612, 792));
}

#[test]
fn pdf_metadata_decodes_pdfdocencoding_and_utf16() {
    let mut objects = pdf_objects(&["x"], (612, 792));
    objects.push(
        r"<< /Title (Caf\351 \200 \222 \030) /Author <FEFFD55CAE00> /Subject (Plain) >>".to_owned(),
    );
    let trailer = format!(" /Info {} 0 R", objects.len());
    let info = source("meta.pdf", assemble(&objects, &trailer))
        .info("")
        .unwrap();
    assert_eq!(info.title.as_deref(), Some("Café • ™ ˘"));
    assert_eq!(info.author.as_deref(), Some("한글"));
    assert_eq!(info.subject.as_deref(), Some("Plain"));
    assert_eq!(pdf::decode_text_string(b"\x9f\xa0\x1f"), "\u{FFFD}€˜");
    assert_eq!(pdf::decode_text_string(b"\xfe\xff\xd8\x3d\xde\x00"), "😀");
}

#[test]
fn pdf_outline_follows_dest_and_goto_and_stops_on_cycles() {
    let mut objects = pdf_objects(&["one", "two", "three"], (612, 792));
    objects[0] = "<< /Type /Catalog /Pages 2 0 R /Outlines 10 0 R >>".to_owned();
    objects.extend(
        [
            "<< /Type /Outlines /First 11 0 R /Last 12 0 R >>",
            "<< /Title (Intro) /Parent 10 0 R /Next 12 0 R /First 13 0 R /Dest [5 0 R /XYZ 0 792 0] >>",
            "<< /Title <FEFFC7A5> /Parent 10 0 R /Next 11 0 R /Dest (named) >>",
            "<< /Title (Child) /Parent 11 0 R /Next 13 0 R /A << /S /GoTo /D [7 0 R /Fit] >> >>",
        ]
        .map(String::from),
    );
    let info = source("outline.pdf", assemble(&objects, ""))
        .info("")
        .unwrap();
    let items: Vec<_> = (info.outline.iter())
        .map(|item| (item.level, item.title.as_str(), item.page))
        .collect();
    assert_eq!(
        items,
        [
            (1, "Intro", Some(2)),
            (2, "Child", Some(3)),
            (1, "장", None)
        ]
    );
}

#[test]
fn non_embedded_cjk_font_resolves_installed_face_with_ttc_index() {
    let mut db = fontdb::Database::new();
    let mut add = |family: &str, index: u32| {
        db.push_face_info(fontdb::FaceInfo {
            id: fontdb::ID::dummy(),
            source: fontdb::Source::Binary(Arc::new(vec![index as u8; 8])),
            index,
            families: vec![(family.to_owned(), fontdb::Language::English_UnitedStates)],
            post_script_name: family.replace(' ', ""),
            style: fontdb::Style::Normal,
            weight: fontdb::Weight::NORMAL,
            stretch: fontdb::Stretch::Normal,
            monospaced: false,
        })
    };
    let japanese = add("Noto Sans CJK JP", 0);
    let korean = add("Noto Sans CJK KR", 1);
    let query = |family: CidFamily, ps: &str| FallbackFontQuery {
        post_script_name: Some(ps.to_owned()),
        character_collection: Some(CharacterCollection {
            family,
            supplement: 2,
        }),
        ..FallbackFontQuery::default()
    };
    let id = pdf::fallback_face(&db, &query(CidFamily::AdobeKorea1, "HYGoThic-Medium"));
    assert_eq!(id, Some(korean));
    let (data, index) = pdf::face_data(&db, korean).unwrap();
    assert_eq!((index, (*data).as_ref()), (1, &[1u8; 8][..]));
    let by_name = query(CidFamily::AdobeKorea1, "NotoSansCJKJP");
    assert_eq!(pdf::fallback_face(&db, &by_name), Some(japanese));
    assert_eq!(
        pdf::fallback_face(&db, &query(CidFamily::AdobeGB1, "SimSun")),
        None
    );
}

#[test]
fn pdf_text_spaces_korean_and_english_once_per_fill_stroke() {
    let content = "BT /F2 12 Tf 72 700 Td [<00010002> -300] TJ /F1 12 Tf (Hello) Tj \
                   /F2 12 Tf [-300 <00030004>] TJ ET BT 2 Tr /F1 12 Tf 72 680 Td (Bold) Tj ET";
    let cmap = "/CIDInit /ProcSet findresource begin 12 dict begin begincmap \
                /CMapName /Adobe-Identity-UCS def /CMapType 2 def \
                1 begincodespacerange <0000> <FFFF> endcodespacerange \
                4 beginbfchar <0001> <C548> <0002> <B155> <0003> <C138> <0004> <ACC4> endbfchar \
                endcmap CMapName currentdict /CMap defineresource pop end end";
    let objects = vec![
        "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_owned(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 5 0 R /F2 6 0 R >> >> /Contents 4 0 R >>".to_owned(),
        stream(content),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_owned(),
        "<< /Type /Font /Subtype /Type0 /BaseFont /HYGoThic-Medium /Encoding /Identity-H /DescendantFonts [7 0 R] /ToUnicode 9 0 R >>".to_owned(),
        "<< /Type /Font /Subtype /CIDFontType2 /BaseFont /HYGoThic-Medium /CIDSystemInfo << /Registry (Adobe) /Ordering (Korea1) /Supplement 2 >> /FontDescriptor 8 0 R /DW 1000 >>".to_owned(),
        "<< /Type /FontDescriptor /FontName /HYGoThic-Medium /Flags 4 /FontBBox [0 -200 1000 900] /ItalicAngle 0 /Ascent 900 /Descent -200 /CapHeight 700 /StemV 80 >>".to_owned(),
        stream(cmap),
    ];
    let doc = source("mixed.pdf", assemble(&objects, ""));
    let text = doc.extract_text("", None, 80, usize::MAX).unwrap().text;
    assert_eq!(text.trim(), "안녕 Hello 세계\nBold");
    assert_eq!(doc.render(0, 72.0, "").unwrap().width, 612);
}

#[test]
fn corrupt_pdf_is_an_error() {
    let corrupt = source("bad.pdf", b"%PDF-1.4\nnot really a pdf".to_vec());
    assert_eq!(corrupt.kind, FileKind::Pdf);
    let err = corrupt.info("").unwrap_err().to_string();
    assert!(err.contains("corrupt"), "{err}");
}

#[test]
fn encrypted_pdfs_map_to_specific_errors() {
    let locked = source("locked.pdf", pdf(&["Secret"], (612, 792), Some(LOCKED)));
    let info = locked.info("").unwrap();
    assert!(info.locked && info.password_required);
    let err = locked.render(0, 72.0, "").unwrap_err().to_string();
    assert!(
        err.contains("password-protected") && err.contains("--password-env"),
        "{err}"
    );
    let err = locked.render(0, 72.0, "wrong").unwrap_err().to_string();
    assert!(err.contains("password-protected"), "{err}");

    let invalid = source(
        "invalid.pdf",
        pdf(
            &["x"],
            (612, 792),
            Some("<< /Filter /Standard /V 1 /R 2 /P -4 >>"),
        ),
    );
    assert!(
        invalid
            .info("")
            .unwrap_err()
            .to_string()
            .contains("invalid encryption")
    );
    let unsupported = source(
        "pubsec.pdf",
        pdf(
            &["x"],
            (612, 792),
            Some("<< /Filter /Adobe.PubSec /V 4 /R 4 >>"),
        ),
    );
    assert!(
        unsupported
            .info("")
            .unwrap_err()
            .to_string()
            .contains("unsupported encryption")
    );
}

#[test]
fn control_chars_and_invalid_utf8_are_sanitized() {
    let raw = b"ok \x1b[2J\x1b]52;c;ZXZpbA==\x07 red \xc3\x28 end\n".to_vec();
    let text = Source::new(Some("a.txt".into()), raw.clone(), Some(FileKind::Text));
    let out = text.extract_text("", None, 80, usize::MAX).unwrap().text;
    assert!(!out.contains(['\x1b', '\x07']), "{out:?}");
    assert!(out.contains('\u{FFFD}') && out.contains("end"));
    let lines = code_data::source_lines(&text, true).unwrap();
    assert!(lines.iter().all(|l| !l.contains(['\x1b', '\x07'])));
    let cells = code_data::read_table(b"a\x1b[31m,b\n", b',').unwrap();
    assert!(!cells[0][0].contains('\x1b'));
}

#[test]
fn csv_table_is_aligned_by_display_width() {
    let lines = code_data::table_lines(
        &code_data::read_table("name,count\n홍길동,3\nbob,10,extra\n".as_bytes(), b',').unwrap(),
    );
    assert_eq!(lines.len(), 4);
    assert!(lines[1].contains('┼'));
    let first_bar = |line: &str| line.split('│').next().unwrap().width();
    assert_eq!(first_bar(&lines[0]), first_bar(&lines[2]));
    assert_eq!(first_bar(&lines[2]), first_bar(&lines[3]));
    assert!(lines[3].ends_with("extra"));
    let tsv = source("data.tsv", "x\ty\n1\t2\n");
    assert_eq!(tsv.kind, FileKind::Tsv);
    assert!(code_data::source_lines(&tsv, true).unwrap()[0].contains('│'));
}

#[test]
fn json_pretty_print_keeps_key_order() {
    let pretty = code_data::pretty_json(r#"{"b":1,"a":[1,{"c":null}],"s":"x\"}"}"#).unwrap();
    assert_eq!(
        pretty,
        "{\n  \"b\": 1,\n  \"a\": [\n    1,\n    {\n      \"c\": null\n    }\n  ],\n  \"s\": \"x\\\"}\"\n}"
    );
    assert!(code_data::pretty_json("{oops").is_err());
    assert_eq!(source("a.json", "{}").kind, FileKind::Json);
}

#[test]
fn toml_yaml_xml_are_code() {
    let toml = source("Cargo.toml", "[package]\nname = \"x\"\n");
    assert_eq!(toml.kind, FileKind::Code);
    assert_eq!(
        code_data::source_lines(&toml, true).unwrap(),
        ["[package]", "name = \"x\""]
    );
    assert_eq!(source("a.yaml", "a: 1\n").kind, FileKind::Code);
    assert!(code_data::Highlighter::new("yaml", true).is_some());
    assert!(code_data::Highlighter::new("xml", false).is_some());
    let mut json = code_data::Highlighter::new("json", true).unwrap();
    let lines = vec!["{\"a\": 1}".to_owned()];
    assert_eq!(json.highlight_until(&lines, 1).len(), 1);
}

#[test]
fn search_is_case_insensitive() {
    let lines = ["Alpha".to_owned(), "beta".to_owned(), "xALPHAx".to_owned()];
    assert_eq!(code_data::search_lines(&lines, "alpha"), [0, 2]);
}

#[test]
fn header_prefix_and_bounded_reads() {
    let dir = temp_dir();
    let path = dir.join("big.txt");
    std::fs::write(&path, vec![b'x'; 2000]).unwrap();
    assert_eq!(
        io::read_header_prefix(&path, 512, false).unwrap().len(),
        512
    );
    assert!(io::read_regular_bounded(&path, 1999, false).is_err());
    assert_eq!(
        io::read_regular_bounded(&path, 2000, false).unwrap().len(),
        2000
    );
    assert!(
        io::read_regular_bounded(&dir, 2000, false).is_err(),
        "directories are not regular files"
    );
}

#[test]
fn write_new_file_never_overwrites() {
    let dir = temp_dir();
    let path = dir.join("out.png");
    io::write_new_file(&path, b"one").unwrap();
    let err = io::write_new_file(&path, b"two").unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);
    assert_eq!(std::fs::read(&path).unwrap(), b"one");
}

#[cfg(windows)]
#[test]
fn windows_device_paths_are_rejected() {
    for path in [
        "NUL",
        "nul.txt",
        "COM1",
        "dir/CON.log",
        r"\\.\PhysicalDrive0",
        r"\\?\GLOBALROOT\Device\Null",
    ] {
        assert!(
            io::read_regular_bounded(path.as_ref(), 16, false).is_err(),
            "{path}"
        );
    }
}

#[cfg(windows)]
#[test]
fn windows_junction_is_rejected() {
    let dir = temp_dir();
    let (target, link) = (dir.join("target"), dir.join("link"));
    std::fs::create_dir(&target).unwrap();
    let status = std::process::Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(&link)
        .arg(&target)
        .stdout(std::process::Stdio::null())
        .status()
        .unwrap();
    assert!(status.success());
    assert!(io::read_regular_bounded(&link, 16, true).is_err());
    assert!(io::read_regular_bounded(&link, 16, false).is_err());
}

#[cfg(windows)]
#[test]
fn windows_symlink_is_rejected_without_follow() {
    let dir = temp_dir();
    let (target, link) = (dir.join("target.txt"), dir.join("link.txt"));
    std::fs::write(&target, b"data").unwrap();
    match std::os::windows::fs::symlink_file(&target, &link) {
        Err(err) if err.raw_os_error() == Some(1314) => return, // ERROR_PRIVILEGE_NOT_HELD
        result => result.unwrap(),
    }
    assert!(io::read_regular_bounded(&link, 16, true).is_err());
    assert_eq!(io::read_regular_bounded(&link, 16, false).unwrap(), b"data");
}

#[cfg(unix)]
#[test]
fn unix_symlink_is_rejected_without_follow() {
    let dir = temp_dir();
    let (target, link) = (dir.join("target.txt"), dir.join("link.txt"));
    std::fs::write(&target, b"data").unwrap();
    std::os::unix::fs::symlink(&target, &link).unwrap();
    assert!(io::read_regular_bounded(&link, 16, true).is_err());
    assert_eq!(io::read_regular_bounded(&link, 16, false).unwrap(), b"data");
}

#[test]
fn plain_dom_text_keeps_css_boundaries_tables_code_and_literal_bars() {
    let slides = r#"<html><style>.kpi b {display:block} .hidden {display:none}</style>
        <section class="kpi"><b>-1.56 MiB</b>Linux x64</section><span class="hidden">secret</span>
        <table><tr><th>OS</th><th>CPU</th></tr><tr><td>Linux</td><td>x64</td></tr></table>
        <pre>if a │ b
    indented</pre></html>"#;
    let report = r#"<html><style>.tag {display:inline-block} .hide {display:none}</style>
        <div>82,384 lines<span class="tag">experimental</span></div><p class="hide">secret</p></html>"#;
    for (name, raw, expected) in [
        ("02-slides.html", slides, "-1.56 MiB Linux x64"),
        ("02b-ccn-report.html", report, "82,384 lines experimental"),
    ] {
        let text = source(name, raw)
            .extract_text("", None, 4, usize::MAX)
            .unwrap()
            .text;
        assert!(
            text.split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .contains(expected),
            "{text:?}"
        );
        assert!(
            !text.contains("secret") && !text.contains("════") && !text.contains('▌'),
            "{text:?}"
        );
        if raw == slides {
            assert!(
                text.contains("OS\tCPU") && text.contains("Linux\tx64"),
                "{text:?}"
            );
            assert!(text.contains("if a │ b\n    indented"), "{text:?}");
        }
    }
    let md = source(
        "notes.md",
        "# Heading\n\n> Quote\n\n~~~\na │ b\n~~~\n\n|A|B|\n|-|-|\n|1|2|\n",
    );
    let text = md.extract_text("", None, 3, usize::MAX).unwrap().text;
    assert!(text.contains("a │ b") && text.contains("1\t2"), "{text:?}");
    assert!(
        !text.contains("════") && !text.contains("▌ ") && !text.contains("│ Quote"),
        "{text:?}"
    );
}

#[test]
fn text_page_offsets_follow_sanitized_unicode_across_fragments() {
    let mut page = preview_core::TextPage::new(1, 2);
    assert!(page.push("a\x1b[31m한"));
    assert!(!page.push("\u{202e}글x"));
    let got = page.finish();
    assert_eq!(got.text, "한글");
    assert!(got.truncated);
}

#[test]
fn ragged_csv_falls_back_without_padding_or_losing_fields() {
    let last = "끝".repeat(80);
    let raw = format!("a,b\n{}{}\n{}", "v,".repeat(4096), last, "x\n".repeat(2000));
    let lines = code_data::source_lines(&source("ragged.csv", raw), true).unwrap();
    assert_eq!(lines.len(), 2002);
    assert_eq!(lines[1].matches('v').count(), 4096);
    assert!(lines[1].ends_with(&last));
    assert_eq!(lines.last().unwrap(), "x");
}

#[test]
fn empty_and_ole2_sniffing_precede_extension_hints() {
    assert_eq!(sniff(Some("empty.pdf"), b"", false), FileKind::Text);
    assert!(office::is_ole2(b"\xd0\xcf\x11\xe0\xa1\xb1\x1a\xe1"));
    assert!(!office::is_ole2(b"PK\x03\x04"));
    assert_eq!(
        sniff(Some("short.docx"), b"PK\x03\x04", false),
        FileKind::Office
    );
}
