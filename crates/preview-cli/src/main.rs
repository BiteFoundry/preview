use std::path::PathBuf;
use std::time::Instant;

use anyhow::Result;
use preview_core::{
    DEFAULT_DPI, FileKind, encode_png, extract_pdf_page_text, inspect_pdf, open_pdf,
    render_html_lines, render_pdf_page, sniff,
};

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() {
        eprintln!("usage: preview <file> [--out out.png] [--dpi 150] [--password pw]");
        std::process::exit(2);
    }
    let path = PathBuf::from(&args[0]);
    let mut out_png: Option<PathBuf> = None;
    let mut dpi = DEFAULT_DPI;
    let mut password = String::new();
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--out" => {
                i += 1;
                out_png = args.get(i).map(PathBuf::from);
            }
            "--dpi" => {
                i += 1;
                dpi = args.get(i).and_then(|s| s.parse().ok()).unwrap_or(DEFAULT_DPI);
            }
            "--password" => {
                i += 1;
                password = args.get(i).cloned().unwrap_or_default();
            }
            _ => {}
        }
        i += 1;
    }

    let t0 = Instant::now();
    let bytes = std::fs::read(&path)?;
    let name = path.file_name().and_then(|n| n.to_str());
    let kind = sniff(name, &bytes);
    match kind {
        FileKind::Pdf => {
            let info = inspect_pdf(bytes.clone(), &password)?;
            println!("info={}", serde_json::to_string(&info)?);
            if info.encrypted == Some(true) {
                return Ok(());
            }
            let pdf = open_pdf(bytes, &password)?;
            let t_open = t0.elapsed();
            let page = render_pdf_page(&pdf, 0, dpi)?;
            let t_render = t0.elapsed() - t_open;
            let text = extract_pdf_page_text(&pdf, 0)?;
            let t_text = t0.elapsed() - t_open - t_render;
            let preview_snippet: String = text.chars().take(120).collect();
            println!(
                "render={}x{} open={:.1}ms render={:.1}ms text={:.1}ms chars={} sample={:?}",
                page.width,
                page.height,
                t_open.as_secs_f64() * 1000.0,
                t_render.as_secs_f64() * 1000.0,
                t_text.as_secs_f64() * 1000.0,
                text.chars().count(),
                preview_snippet
            );
            if let Some(dst) = out_png {
                let png = encode_png(&page)?;
                std::fs::write(&dst, &png)?;
                println!("wrote={} ({} B)", dst.display(), png.len());
            }
        }
        FileKind::Html => {
            let html = String::from_utf8_lossy(&bytes);
            let lines = render_html_lines(&html, 120);
            println!(
                "kind=html bytes={} lines={} elapsed={:.1}ms",
                bytes.len(),
                lines,
                t0.elapsed().as_secs_f64() * 1000.0
            );
        }
        other => {
            println!(
                "kind={other:?} bytes={} elapsed={:.1}ms",
                bytes.len(),
                t0.elapsed().as_secs_f64() * 1000.0
            );
        }
    }
    Ok(())
}
