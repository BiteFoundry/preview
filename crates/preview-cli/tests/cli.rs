//! End-to-end tests of the `preview` binary through stdin (`-`).

use std::io::Write as _;
use std::process::{Command, Output, Stdio};

use serde_json::Value;

const SVG_RED: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" width="40" height="20"><rect width="40" height="20" fill="red"/></svg>"#;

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

fn preview(args: &[&str], stdin: &[u8]) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_preview"))
        .args(args)
        .env_remove("PREVIEW_TEST_UNSET")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let data = stdin.to_vec();
    let writer = std::thread::spawn(move || {
        let _ = input.write_all(&data);
    });
    let output = child.wait_with_output().unwrap();
    writer.join().unwrap();
    output
}

fn stdout(output: &Output) -> String {
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout.clone()).unwrap()
}

#[test]
fn info_json_from_stdin() {
    let info: Value =
        serde_json::from_str(&stdout(&preview(&["info", "-", "--json"], &two_pages()))).unwrap();
    assert_eq!(info["kind"], "pdf");
    assert_eq!(info["pages"], 2);
    assert_eq!(info["locked"], false);
    assert_eq!(info["password_required"], false);
}

#[test]
fn info_reports_locked_pdf() {
    let locked = pdf(
        &["x"],
        (612, 792),
        Some(
            "<< /Filter /Standard /V 1 /R 2 /O <abababababababababababababababababababababababababababababababab> /U <abababababababababababababababababababababababababababababababab> /P -4 >>",
        ),
    );
    let info: Value =
        serde_json::from_str(&stdout(&preview(&["info", "-", "--json"], &locked))).unwrap();
    assert_eq!(
        (
            info["locked"].as_bool(),
            info["password_required"].as_bool()
        ),
        (Some(true), Some(true))
    );
    let render = preview(&["render", "-"], &locked);
    assert_eq!(render.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&render.stderr).contains("password-protected"));
}

#[test]
fn text_selects_one_based_pages() {
    let text = stdout(&preview(&["text", "-", "--pages", "2"], &two_pages()));
    assert!(
        text.contains("Second page") && !text.contains("Hello"),
        "{text}"
    );
    let json: Value = serde_json::from_str(&stdout(&preview(
        &["text", "-", "--max-chars", "5", "--json"],
        &two_pages(),
    )))
    .unwrap();
    assert_eq!(
        (json["text"].as_str(), json["truncated"].as_bool()),
        (Some("Hello"), Some(true))
    );
}

#[test]
fn cat_halfblock_json_from_stdin() {
    let out = stdout(&preview(
        &[
            "cat",
            "-",
            "--format",
            "halfblock-json",
            "--width",
            "4",
            "--height",
            "2",
        ],
        SVG_RED.as_bytes(),
    ));
    let grid: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(
        (grid["cols"].as_u64(), grid["rows"].as_u64()),
        (Some(4), Some(1))
    );
    let cell = &grid["lines"][0][0];
    assert_eq!(cell["text"], "▀");
    assert_eq!(cell["fg"], serde_json::json!([255, 0, 0]));
}

#[test]
fn render_png_to_stdout() {
    let output = preview(&["render", "-", "--dpi", "30", "--page", "2"], &two_pages());
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.stdout.starts_with(b"\x89PNG\r\n\x1a\n"));
}

#[test]
fn render_out_never_overwrites() {
    let path = std::env::temp_dir().join(format!("preview-cli-{}.png", std::process::id()));
    std::fs::write(&path, b"keep").unwrap();
    let output = preview(
        &["render", "-", "--out", path.to_str().unwrap()],
        SVG_RED.as_bytes(),
    );
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(std::fs::read(&path).unwrap(), b"keep");
    std::fs::remove_file(&path).unwrap();
}

#[test]
fn usage_errors_exit_2() {
    for args in [
        &["render", "-", "--page", "0"][..],
        &["text", "-", "--pages", "3-1"],
        &["text", "-", "--pages", "0-2"],
        &["info", "-", "--password", "secret"],
    ] {
        assert_eq!(preview(args, b"").status.code(), Some(2), "{args:?}");
    }
}

#[test]
fn other_failures_exit_1() {
    let unset = preview(
        &["info", "-", "--password-env", "PREVIEW_TEST_UNSET"],
        &two_pages(),
    );
    assert_eq!(unset.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&unset.stderr).contains("PREVIEW_TEST_UNSET"));
    let too_big = preview(&["info", "-", "--max-bytes", "10"], &two_pages());
    assert_eq!(too_big.status.code(), Some(1));
    assert_eq!(
        preview(&["cat", "-"], b"\0\x01\x02\x03binary\0\0")
            .status
            .code(),
        Some(1)
    );
}

#[test]
fn cat_strips_terminal_control_sequences() {
    let raw = b"hello \x1b[2J\x1b]52;c;ZXZpbA==\x07 world \xc3\x28\n";
    let out = stdout(&preview(&["cat", "-", "--as", "text"], raw));
    assert!(!out.contains(['\x1b', '\x07']), "{out:?}");
    assert!(out.contains("hello") && out.contains("world"));
}

#[test]
fn cat_renders_data_formats() {
    let csv = stdout(&preview(
        &["cat", "-", "--name", "data.csv"],
        "a,b\n홍길동,2\n".as_bytes(),
    ));
    assert!(csv.contains("┼") && csv.contains("홍길동 │ 2"), "{csv}");
    let json = stdout(&preview(&["cat", "-", "--as", "json"], br#"{"z":1,"a":2}"#));
    assert_eq!(json.trim_end(), "{\n  \"z\": 1,\n  \"a\": 2\n}");
    let toml = stdout(&preview(
        &["cat", "-", "--name", "Cargo.toml"],
        b"[package]\nname = \"x\"\n",
    ));
    assert_eq!(toml.trim_end(), "[package]\nname = \"x\"");
    let md = stdout(&preview(
        &["cat", "-", "--as", "markdown"],
        "# 제목\n\n<img src=\"보고서표.png\">\n".as_bytes(),
    ));
    assert!(md.contains("제목") && md.contains('🖼'), "{md}");
}

#[cfg(feature = "pixel-html")]
#[test]
fn render_and_cat_halfblock_json_for_html_and_markdown() {
    let out = preview(
        &["render", "-", "--as", "html", "--dpi", "96"],
        b"<h1>Hi</h1>",
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.stdout.starts_with(b"\x89PNG\r\n\x1a\n"));

    let oob = preview(
        &["render", "-", "--as", "html", "--dpi", "96", "--page", "99"],
        b"<h1>Hi</h1>",
    );
    assert_eq!(oob.status.code(), Some(1));

    let path = std::env::temp_dir().join(format!("preview-cli-html-{}.png", std::process::id()));
    std::fs::write(&path, b"keep").unwrap();
    let exists = preview(
        &[
            "render",
            "-",
            "--as",
            "html",
            "--dpi",
            "96",
            "--out",
            path.to_str().unwrap(),
        ],
        b"<h1>Hi</h1>",
    );
    assert_eq!(exists.status.code(), Some(1));
    assert_eq!(std::fs::read(&path).unwrap(), b"keep");
    std::fs::remove_file(&path).unwrap();

    let grid_out = stdout(&preview(
        &[
            "cat",
            "-",
            "--as",
            "markdown",
            "--format",
            "halfblock-json",
            "--width",
            "10",
            "--height",
            "4",
            "--dpi",
            "48",
        ],
        b"# Hello\n",
    ));
    let grid: Value = serde_json::from_str(&grid_out).unwrap();
    assert!(grid["cols"].as_u64().unwrap() > 0 && grid["rows"].as_u64().unwrap() > 0);
}

fn two_pages() -> Vec<u8> {
    pdf(&["Hello World", "Second page"], (612, 792), None)
}
