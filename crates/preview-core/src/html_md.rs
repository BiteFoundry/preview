//! HTML and Markdown rendering, heading outlines and plain-text extraction.

use bitefoundry_html::{
    DomDocument, DomNodeId, GraphicKind, HtmlTheme, RenderedHtml, markdown_to_html_document,
    render_dom, render_html_plain_text, render_markdown_document, render_markdown_plain_text,
};
use bitefoundry_runtime::safe_text::sanitize_terminal_inline;

use crate::{FileKind, OutlineItem};

/// Renders HTML (or Markdown when `kind` is [`FileKind::Markdown`]) into wrapped terminal lines.
pub fn render(kind: FileKind, raw: &str, width: u16, theme: &HtmlTheme) -> RenderedHtml {
    if kind == FileKind::Markdown {
        render_markdown_document(raw, usize::from(width), theme, false)
    } else {
        render_dom(&DomDocument::parse(raw), width, theme, None, None, false)
    }
}

/// Visible DOM text without terminal decorations or width-dependent line breaks.
pub fn rendered_text(kind: FileKind, raw: &str, _width: u16) -> String {
    if kind == FileKind::Markdown {
        render_markdown_plain_text(raw)
    } else {
        render_html_plain_text(raw)
    }
}

/// Wrapped terminal output for `cat`. Replace slots from the end so earlier indices stay valid.
pub fn render_for_cat(
    kind: FileKind,
    raw: &str,
    width: u16,
    theme: Option<&HtmlTheme>,
) -> RenderedHtml {
    let mut doc = render(kind, raw, width, theme.unwrap_or(&HtmlTheme::no_color()));
    for graphic in doc.graphics.drain(..).rev() {
        let alt = graphic
            .alt
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(match graphic.kind {
                GraphicKind::InlineSvg => "[SVG]",
                GraphicKind::Canvas2d => "[Canvas]",
                GraphicKind::DataImage => "[Image]",
            });
        let start = graphic.line_start;
        doc.lines.splice(
            start..start + graphic.line_count,
            [sanitize_terminal_inline(alt).into_owned().into()],
        );
    }
    while doc
        .lines
        .last()
        .is_some_and(|l| l.spans.iter().all(|s| s.content.trim().is_empty()))
    {
        doc.lines.pop();
    }
    doc
}

/// Visible `h1`–`h6` headings in document order.
pub fn outline(kind: FileKind, raw: &str) -> Vec<OutlineItem> {
    let doc = if kind == FileKind::Markdown {
        DomDocument::parse(&markdown_to_html_document(None, raw))
    } else {
        DomDocument::parse(raw)
    };
    let mut items = Vec::new();
    collect_headings(&doc, doc.root(), &mut items);
    items
}

fn collect_headings(doc: &DomDocument, id: DomNodeId, items: &mut Vec<OutlineItem>) {
    if doc.is_effectively_hidden(id) {
        return;
    }
    let level = doc.element(id).and_then(|el| match el.tag.as_str() {
        "h1" => Some(1),
        "h2" => Some(2),
        "h3" => Some(3),
        "h4" => Some(4),
        "h5" => Some(5),
        "h6" => Some(6),
        _ => None,
    });
    if let Some(level) = level {
        let text = doc.visible_text_content(id);
        let title = sanitize_terminal_inline(&text)
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        if !title.is_empty() {
            items.push(OutlineItem {
                level,
                title,
                page: None,
            });
        }
        return;
    }
    if let Some(node) = doc.node(id) {
        for &child in &node.children {
            collect_headings(doc, child, items);
        }
    }
}
