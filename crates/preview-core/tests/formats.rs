//! Format, sniffing, budget and file-safety tests for preview-core.

use std::io::Write as _;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

use flate2::Compression;
use flate2::write::GzEncoder;
use image::ImageEncoder as _;
use preview_core::{FileKind, Source, code_data, html_md, io, sniff};
use unicode_width::UnicodeWidthStr as _;

const LOCKED: &str = "<< /Filter /Standard /V 1 /R 2 /O <abababababababababababababababababababababababababababababababab> /U <abababababababababababababababababababababababababababababababab> /P -4 >>";
const SVG_RED: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" width="40" height="20"><rect width="40" height="20" fill="red"/></svg>"#;

fn source(name: &str, bytes: impl Into<Vec<u8>>) -> Source {
    Source::new(Some(name.to_owned()), bytes.into(), None)
}

fn temp_dir() -> PathBuf {
    static N: AtomicUsize = AtomicUsize::new(0);
    let n = N.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("preview-core-{}-{n}", std::process::id()));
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
    let mut trailer = format!("/Size {} /Root 1 0 R", objects.len() + 2);
    if let Some(dict) = encrypt {
        objects.push(dict.to_owned());
        trailer += &format!(
            " /Encrypt {} 0 R /ID [<00112233445566778899aabbccddeeff><00112233445566778899aabbccddeeff>]",
            objects.len()
        );
    }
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
    out += &format!("trailer\n<< {trailer} >>\nstartxref\n{xref}\n%%EOF\n");
    out.into_bytes()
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
