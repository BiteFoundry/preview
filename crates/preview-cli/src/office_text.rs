//! Read-only OOXML extraction shared by the CLI and MCP.

use anyhow::{Context, Result, bail};
use bitefoundry_docx::{BodyBlock, DocxDocument, OpcConfig};
use bitefoundry_pptx::{GraphicFrameKind, PptxDeck, ShapeKind, ShapeNode, TextBody};
use bitefoundry_xlsx::XlsxWorkbook;
use preview_core::{ExtractedText, Source, TextPage};

use crate::output::{OfficeInspect, office_metadata};

pub(crate) fn bounded_opc_config(input_max_bytes: u64) -> OpcConfig {
    let mut cfg = OpcConfig::default();
    cfg.max_compressed_bytes = cfg.max_compressed_bytes.min(input_max_bytes);
    cfg
}

pub(crate) fn inspect_office(source: &Source, max_bytes: u64) -> OfficeInspect {
    let mut info = office_metadata(source);
    if info.error.is_none()
        && let Err(err) = visit_office(source, max_bytes, |_| false)
    {
        info.error = Some(format!("{err:#}"));
    }
    info
}

pub(crate) fn extract_office_text(
    source: &Source,
    max_bytes: u64,
    max_chars: usize,
) -> Result<ExtractedText> {
    office_text_page(source, max_bytes, 0, max_chars)
}

pub(crate) fn office_text_page(
    source: &Source,
    max_bytes: u64,
    offset: usize,
    max_chars: usize,
) -> Result<ExtractedText> {
    let mut page = TextPage::new(offset, max_chars);
    let mut first = true;
    visit_office(source, max_bytes, |line| {
        let more = (first || page.push("\n")) && page.push(line);
        first = false;
        more
    })?;
    Ok(page.finish())
}

#[cfg(feature = "mcp")]
pub(crate) fn search_office_lines(
    source: &Source,
    max_bytes: u64,
    query: &str,
    case_sensitive: bool,
    max_matches: usize,
) -> Result<(Vec<serde_json::Value>, bool)> {
    let mut search = crate::mcp::LineSearch::new(query, case_sensitive, max_matches);
    visit_office(source, max_bytes, |line| search.scan(line, None))?;
    Ok(search.finish())
}

/// Stop as soon as the consumer has its page or one extra match.
fn visit_office(
    source: &Source,
    max_bytes: u64,
    mut visit: impl FnMut(&str) -> bool,
) -> Result<()> {
    let info = office_metadata(source);
    if let Some(error) = info.error {
        bail!(error);
    }
    let config = bounded_opc_config(max_bytes);
    let bytes = || source.bytes.as_ref().clone();
    match info.format {
        "docx" => {
            let doc = DocxDocument::from_bytes(bytes(), config).context("cannot read DOCX")?;
            visit_blocks(doc.blocks(), &mut visit);
        }
        "xlsx" => {
            let book = XlsxWorkbook::from_bytes(bytes(), config).context("cannot read XLSX")?;
            for name in book.sheet_names() {
                let sheet = book.read_sheet(name)?;
                let mut cells = sheet.cells.values().peekable();
                while let Some(first) = cells.next() {
                    let mut row = first.display.clone();
                    while let Some(cell) = cells.next_if(|cell| cell.coord.row == first.coord.row) {
                        row.push('\t');
                        row.push_str(&cell.display);
                    }
                    if !visit(&row) {
                        return Ok(());
                    }
                }
            }
        }
        "pptx" => {
            let deck = PptxDeck::from_bytes(bytes(), config).context("cannot read PPTX")?;
            for slide in deck.slides() {
                let mut lines = Vec::new();
                shapes_text(&deck.shapes(slide.slide_id)?, &mut lines);
                if !lines.iter().all(|line| visit(line)) {
                    break;
                }
                if let Some(notes) = deck.notes(slide.slide_id)?
                    && !body_text(&notes.body).iter().all(|line| visit(line))
                {
                    break;
                }
            }
        }
        _ => bail!("unknown Office format; provide a file name with --name"),
    }
    Ok(())
}

fn visit_blocks(blocks: &[BodyBlock], visit: &mut impl FnMut(&str) -> bool) -> bool {
    blocks.iter().all(|block| match block {
        BodyBlock::Paragraph(p) => visit(&p.text),
        BodyBlock::Table(t) => t
            .rows
            .iter()
            .flat_map(|r| &r.cells)
            .all(|cell| visit_blocks(&cell.blocks, visit)),
    })
}

/// Slide text in shape order, including grouped shapes and table rows.
pub(crate) fn shapes_text(shapes: &[ShapeNode], out: &mut Vec<String>) {
    for shape in shapes {
        match &shape.kind {
            ShapeKind::Shape {
                text: Some(body), ..
            } => out.extend(body_text(body)),
            ShapeKind::Group { children, .. } => shapes_text(children, out),
            ShapeKind::GraphicFrame(GraphicFrameKind::Table(table)) => {
                for row in &table.rows {
                    let cells = row.cells.iter().filter(|c| !c.h_merge && !c.v_merge);
                    out.push(
                        cells
                            .map(|c| body_text(&c.text).join(" "))
                            .collect::<Vec<_>>()
                            .join(" | "),
                    );
                }
            }
            _ => {}
        }
    }
}

pub(crate) fn body_text(body: &TextBody) -> Vec<String> {
    body.paragraphs
        .iter()
        .map(|p| {
            p.runs
                .iter()
                .map(|r| if r.line_break { "\n" } else { &r.text })
                .collect()
        })
        .collect()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use bitefoundry_docx::{MarkdownDoc, MdBlock, MdInline};
    use bitefoundry_pptx::{PptxEdit, TextParagraph, TextRun};
    use bitefoundry_xlsx::{CellCoord, EditValue};

    pub(crate) fn documents() -> [(&'static str, Vec<u8>, &'static str); 3] {
        let doc = DocxDocument::from_markdown_doc_bytes(&MarkdownDoc {
            blocks: ["가나다 Needle", "두번째 Needle"]
                .into_iter()
                .map(|t| MdBlock::Paragraph(vec![MdInline::Text(t.into())]))
                .collect(),
            ..Default::default()
        })
        .unwrap();
        let book = XlsxWorkbook::create_blank().unwrap();
        let (sheet, _) = book
            .set_cell_bytes(
                book.sheet_names()[0],
                CellCoord::new(CellCoord::MAX_ROW, CellCoord::MAX_COL).unwrap(),
                EditValue::Text("희소셀 Needle".into()),
            )
            .unwrap();

        let deck = PptxDeck::blank().unwrap();
        let notes = PptxEdit::SetNotes {
            slide_id: deck.slides()[0].slide_id,
            body: TextBody {
                paragraphs: vec![TextParagraph {
                    runs: vec![TextRun {
                        text: "Notes Needle".into(),
                        ..Default::default()
                    }],
                    ..Default::default()
                }],
                ..Default::default()
            },
        };
        let (mut patch, _) = deck.apply_edits(&[notes], &Default::default()).unwrap();
        let part = "ppt/slides/slide1.xml";
        let xml = deck.package().read_part_xml_utf8(part).unwrap();
        patch.replace(part, xml.replace("</p:spTree>", r#"<p:sp><p:nvSpPr><p:cNvPr id="2" name="Title"/><p:cNvSpPr/><p:nvPr/></p:nvSpPr><p:spPr/><p:txBody><a:bodyPr/><a:p><a:r><a:t>Slide Needle</a:t></a:r></a:p></p:txBody></p:sp></p:spTree>"#));
        let slides = deck.save_patched_to_bytes(&patch).unwrap();
        [
            ("docx.docm", doc, "가나다 Needle\n두번째 Needle"),
            ("xlsx.xlsm", sheet, "희소셀 Needle"),
            ("pptx.pptm", slides, "Slide Needle\nNotes Needle"),
        ]
    }

    #[test]
    fn compressed_limit_is_clamped_independently() {
        let cfg = bounded_opc_config(128 << 20);
        assert_eq!(cfg.max_compressed_bytes, 128 << 20);
        assert_eq!(cfg.max_unpacked_bytes, 512 << 20);
        assert_eq!(
            bounded_opc_config(u64::MAX).max_compressed_bytes,
            OpcConfig::default().max_compressed_bytes
        );
    }

    #[test]
    fn office_pages_are_measured_in_visible_characters() {
        for (name, bytes, expected) in documents() {
            let source = Source::new(Some(name.into()), bytes, None);
            let size = source.bytes.len() as u64;
            assert!(inspect_office(&source, size - 1).error.is_some());
            assert!(inspect_office(&source, size).error.is_none(), "{name}");
            let text = extract_office_text(&source, size, expected.chars().count()).unwrap();
            assert_eq!(text.text, expected, "{name}");
            assert!(!text.truncated);
            let head = extract_office_text(&source, size, 2).unwrap();
            assert!(head.truncated);
            let tail = office_text_page(&source, size, 2, usize::MAX).unwrap();
            assert_eq!(head.text + &tail.text, expected);
            let end = office_text_page(&source, size, usize::MAX, usize::MAX).unwrap();
            assert!(!end.truncated && end.text.is_empty());
        }
    }
}
