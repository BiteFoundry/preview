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
    preview_with_env(args, stdin, &[])
}

fn preview_with_env(args: &[&str], stdin: &[u8], vars: &[(&str, &str)]) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_preview"))
        .args(args)
        .envs(vars.iter().copied())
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
#[cfg(feature = "mcp")]
fn mcp_pdf_search_stops_after_one_extra_match() {
    let dir = std::env::temp_dir().join(format!("preview-search-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("pages.pdf");
    std::fs::write(
        &path,
        pdf(&["skip", "First match", "Second match"], (612, 792), None),
    )
    .unwrap();
    let request = serde_json::json!({
        "jsonrpc":"2.0","id":1,"method":"tools/call",
        "params":{"name":"search_file","arguments":{"path":"pages.pdf","query":"match","max_matches":1}}
    });
    let out = stdout(&preview(
        &["mcp", "--root", dir.to_str().unwrap()],
        format!("{request}\n").as_bytes(),
    ));
    std::fs::remove_file(path).unwrap();
    std::fs::remove_dir(dir).unwrap();
    let response: Value = serde_json::from_str(&out).unwrap();
    let result = &response["result"];
    assert_eq!(result["isError"], false, "{response}");
    let hits = &result["structuredContent"];
    assert_eq!(hits["truncated"], true);
    assert_eq!(hits["matches"].as_array().unwrap().len(), 1);
    assert_eq!(hits["matches"][0]["page"], 2);
    assert_eq!(hits["matches"][0]["line"], 1);
    assert!(
        hits["matches"][0]["text"]
            .as_str()
            .unwrap()
            .contains("First match")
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
fn json_runtime_errors_are_one_stderr_object() {
    for command in ["info", "text"] {
        let out = preview(&[command, "-", "--json", "--max-bytes", "1"], b"too large");
        assert_eq!(out.status.code(), Some(1));
        assert!(out.stdout.is_empty());
        let error: Value = serde_json::from_slice(&out.stderr).unwrap();
        assert_eq!(error["ok"], false);
        assert!(
            error["error"]
                .as_str()
                .unwrap()
                .contains("cannot read stdin")
        );
    }
    assert_eq!(
        preview(&["text", "-", "--json", "--pages", "0"], b"")
            .status
            .code(),
        Some(2)
    );
}

#[test]
fn empty_ole2_legacy_and_damaged_files_report_the_reason() {
    for cmd in ["info", "cat"] {
        let empty = stdout(&preview(&[cmd, "-", "--name", "empty.pdf"], b""));
        assert!(empty.contains("Empty file: nothing to preview."), "{empty}");
        let ole = stdout(&preview(
            &[cmd, "-", "--name", "secret.xlsx"],
            b"\xd0\xcf\x11\xe0\xa1\xb1\x1a\xe1",
        ));
        assert!(
            ole.contains("OLE2") && !ole.contains("app:") && !ole.contains("open it"),
            "{ole}"
        );
    }
    for (name, data, format) in [
        (
            "legacy.DOC",
            &b"\xd0\xcf\x11\xe0\xa1\xb1\x1a\xe1"[..],
            "doc",
        ),
        ("broken.docm", &b"PK\x03\x04\0broken"[..], "docx"),
    ] {
        let info: Value = serde_json::from_str(&stdout(&preview(
            &["info", "-", "--json", "--name", name],
            data,
        )))
        .unwrap();
        assert_eq!(info["kind"], "office");
        assert_eq!(info["format"], format);
        if cfg!(feature = "office") || format == "doc" {
            assert!(info["error"].is_string());
        }
        let err = preview(&["text", "-", "--json", "--name", name], data);
        assert_eq!(err.status.code(), Some(1));
        let msg: Value = serde_json::from_slice(&err.stderr).unwrap();
        let why = match (cfg!(feature = "office"), format) {
            (false, _) => "office files require the office feature",
            (true, "doc") => "legacy binary Office format (.doc/.xls/.ppt) has no extractable text",
            _ => "cannot read DOCX",
        };
        assert!(msg["error"].as_str().unwrap().contains(why), "{msg}");
    }
}

#[cfg(feature = "office")]
#[test]
fn cli_extracts_office_body_and_reports_format() {
    use bitefoundry_docx::{DocxDocument, MarkdownDoc, MdBlock, MdInline};
    let doc = DocxDocument::from_markdown_doc_bytes(&MarkdownDoc {
        blocks: vec![MdBlock::Paragraph(vec![MdInline::Text(
            "가나다 본문".into(),
        )])],
        ..Default::default()
    })
    .unwrap();
    let info: Value = serde_json::from_str(&stdout(&preview(
        &["info", "-", "--name", "a.docx", "--json"],
        &doc,
    )))
    .unwrap();
    assert_eq!(info["kind"], "office");
    assert_eq!(info["format"], "docx");
    assert!(info.get("error").is_none());
    let text: Value = serde_json::from_str(&stdout(&preview(
        &[
            "text",
            "-",
            "--name",
            "a.docm",
            "--max-chars",
            "3",
            "--json",
        ],
        &doc,
    )))
    .unwrap();
    assert_eq!(text, serde_json::json!({"text":"가나다","truncated":true}));
}

#[test]
fn cat_honors_explicit_protocol_and_kitty_axes() {
    let env = [
        ("BITEFOUNDRY_IMAGE_PROTOCOL", "sixel"),
        ("BITEFOUNDRY_CELL_PIXEL_SIZE", "8x16"),
    ];
    let render = |protocol: &str, dims: &[&str]| {
        let mut args = vec!["cat", "-", "--format", "image", "--protocol", protocol];
        args.extend_from_slice(dims);
        stdout(&preview_with_env(&args, SVG_RED.as_bytes(), &env))
    };
    let blocks = render("halfblock", &["--width", "4"]);
    assert!(
        blocks.contains('▀') && !blocks.contains("\x1bP"),
        "{blocks:?}"
    );
    for (dims, axis) in [
        (&[][..], ""),
        (&["--width", "80"], "c=80,"),
        (&["--height", "24"], "r=24,"),
        (&["--width", "80", "--height", "2"], "r=2,"),
        (&["--width", "2", "--height", "24"], "c=2,"),
    ] {
        let kitty = render("kitty", dims);
        assert!(
            kitty.starts_with(&format!("\x1b_Gf=100,a=T,{axis}m=")),
            "{kitty:?}"
        );
    }
}

#[test]
fn cat_emits_one_final_lf_and_preserves_interior_breaks() {
    for (kind, raw) in [
        ("html", "<pre>alpha\n\nbeta</pre>"),
        ("markdown", "~~~\nalpha\n\nbeta\n~~~\n"),
        ("text", "alpha\n\nbeta\n\n"),
    ] {
        let printed = stdout(&preview(&["cat", "-", "--as", kind], raw.as_bytes()));
        assert!(
            printed.ends_with('\n') && !printed.ends_with("\n\n"),
            "{printed:?}"
        );
        assert!(
            printed.contains("alpha") && printed.contains("beta") && printed.lines().count() >= 3,
            "{printed:?}"
        );
    }
}

#[cfg(feature = "svg-graphics")]
#[test]
fn cat_replaces_only_the_inline_svg_rows() {
    let html = r#"<p>Above</p><svg xmlns="http://www.w3.org/2000/svg" width="100" height="140" aria-label="Revenue"><rect width="40" height="20"/></svg><p>Below</p>"#;
    let out = stdout(&preview(&["cat", "-", "--as", "html"], html.as_bytes()));
    let visible: Vec<_> = out
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    assert_eq!(visible, ["Above", "Revenue", "Below"]);
    assert!(!out.contains("\n\n\n") && !out.ends_with("\n\n"), "{out:?}");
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
    assert!(md.contains("제목") && md.contains("[img:"), "{md}");
}

#[test]
fn cat_office_names_no_app_it_cannot_know() {
    let ole2 = b"\xD0\xCF\x11\xE0\xA1\xB1\x1A\xE1\0\0\0\0";
    let unnamed = stdout(&preview(&["cat", "-", "--as", "office"], ole2));
    assert_eq!(
        unnamed.trim_end(),
        "Office document (12 bytes) of unknown format."
    );
    let legacy = stdout(&preview(&["cat", "-", "--name", "old.ppt"], ole2));
    assert_eq!(
        legacy.trim_end(),
        "Legacy binary Office format (.doc/.xls/.ppt) is not supported"
    );
}

#[test]
fn render_refuses_markdown_and_html_without_cdp() {
    let out = preview(&["render", "-", "--as", "markdown"], b"# Hi\n");
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("rendered as rich text"));
    let md = std::env::temp_dir().join(format!("preview-cli-{}-x.md", std::process::id()));
    std::fs::write(&md, "# Hi\n").unwrap();
    let out = preview(&["render", md.to_str().unwrap()], b"");
    std::fs::remove_file(&md).unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("rendered as rich text"));
    // With cdp the page is captured by a real browser (see preview-cdp's live test).
    #[cfg(not(feature = "cdp"))]
    {
        let out = preview(&["render", "-", "--as", "html"], b"<h1>Hi</h1>");
        assert_eq!(out.status.code(), Some(1));
        assert!(String::from_utf8_lossy(&out.stderr).contains("requires the cdp feature"));
    }
}

fn two_pages() -> Vec<u8> {
    pdf(&["Hello World", "Second page"], (612, 792), None)
}
