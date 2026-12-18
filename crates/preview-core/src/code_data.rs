//! Code, JSON, CSV/TSV and plain-text display: syntax highlighting, tables and search.

use std::sync::OnceLock;

use anyhow::{Context as _, Result};
use bitefoundry_runtime::safe_text::sanitize_terminal_text;
use syntect::easy::HighlightLines;
use syntect::highlighting::{FontStyle, ThemeSet};
use syntect::parsing::SyntaxSet;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::{FileKind, Source};

/// Widest a CSV/TSV column is drawn before its cells are cut with `…`.
const MAX_COLUMN_WIDTH: usize = 40;

fn assets() -> &'static (SyntaxSet, ThemeSet) {
    static ASSETS: OnceLock<(SyntaxSet, ThemeSet)> = OnceLock::new();
    ASSETS.get_or_init(|| {
        (
            SyntaxSet::load_defaults_newlines(),
            ThemeSet::load_defaults(),
        )
    })
}

/// A run of highlighted text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Segment {
    pub text: String,
    pub fg: [u8; 3],
    pub bold: bool,
    pub italic: bool,
}

/// Display lines of a text-like source: CSV/TSV as an aligned table, JSON pretty-printed when
/// `pretty` is set and the document parses, everything else as sanitized lines.
pub fn source_lines(source: &Source, pretty: bool) -> Result<Vec<String>> {
    Ok(match source.kind {
        FileKind::Csv => table_lines(&read_table(&source.bytes, b',')?),
        FileKind::Tsv => table_lines(&read_table(&source.bytes, b'\t')?),
        FileKind::Json if pretty => {
            let text = source.text();
            display_lines(&pretty_json(&text).unwrap_or_else(|_| text.into_owned()))
        }
        _ => display_lines(&source.text()),
    })
}

/// Splits untrusted text into display lines: terminal controls stripped, tabs expanded.
pub fn display_lines(text: &str) -> Vec<String> {
    sanitize_terminal_text(text)
        .lines()
        .map(|line| line.replace('\t', "    "))
        .collect()
}

/// Incremental syntect highlighter; `None` when no bundled syntax matches the extension
/// (TOML, for one, stays plain).
pub struct Highlighter {
    inner: HighlightLines<'static>,
    lines: Vec<Vec<Segment>>,
}

impl Highlighter {
    pub fn new(extension: &str, dark: bool) -> Option<Self> {
        let (syntaxes, themes) = assets();
        let syntax = syntaxes.find_syntax_by_extension(&extension.to_ascii_lowercase())?;
        let theme = &themes.themes[if dark {
            "base16-ocean.dark"
        } else {
            "InspiredGitHub"
        }];
        Some(Self {
            inner: HighlightLines::new(syntax, theme),
            lines: Vec::new(),
        })
    }

    /// Highlighted segments of `lines[..end]`, highlighting only lines not done yet.
    pub fn highlight_until(&mut self, lines: &[String], end: usize) -> &[Vec<Segment>] {
        let end = end.min(lines.len());
        while self.lines.len() < end {
            let line = format!("{}\n", lines[self.lines.len()]);
            let ranges = self
                .inner
                .highlight_line(&line, &assets().0)
                .unwrap_or_default();
            self.lines.push(
                ranges
                    .into_iter()
                    .map(|(style, text)| Segment {
                        text: text.trim_end_matches('\n').to_owned(),
                        fg: [style.foreground.r, style.foreground.g, style.foreground.b],
                        bold: style.font_style.contains(FontStyle::BOLD),
                        italic: style.font_style.contains(FontStyle::ITALIC),
                    })
                    .filter(|seg| !seg.text.is_empty())
                    .collect(),
            );
        }
        &self.lines[..end]
    }
}

/// Re-indents valid JSON with two spaces, keeping key order and number spelling.
pub fn pretty_json(text: &str) -> Result<String> {
    serde_json::from_str::<serde::de::IgnoredAny>(text).context("invalid JSON")?;
    let mut out = String::with_capacity(text.len() + text.len() / 4);
    let mut depth = 0usize;
    let (mut in_string, mut escaped) = (false, false);
    let mut chars = text.chars().peekable();
    let newline = |out: &mut String, depth: usize| {
        out.push('\n');
        out.extend(std::iter::repeat_n("  ", depth));
    };
    while let Some(c) = chars.next() {
        if in_string {
            out.push(c);
            match c {
                _ if escaped => escaped = false,
                '\\' => escaped = true,
                '"' => in_string = false,
                _ => {}
            }
            continue;
        }
        match c {
            '"' => {
                in_string = true;
                out.push(c);
            }
            '{' | '[' => {
                out.push(c);
                while chars.peek().is_some_and(|n| n.is_whitespace()) {
                    chars.next();
                }
                if chars.peek().is_some_and(|&n| n == '}' || n == ']') {
                    out.push(chars.next().unwrap_or_default());
                } else {
                    depth += 1;
                    newline(&mut out, depth);
                }
            }
            '}' | ']' => {
                depth = depth.saturating_sub(1);
                newline(&mut out, depth);
                out.push(c);
            }
            ',' => {
                out.push(c);
                newline(&mut out, depth);
            }
            ':' => out.push_str(": "),
            c if c.is_whitespace() => {}
            c => out.push(c),
        }
    }
    Ok(out)
}

/// Parses CSV/TSV records (rows of any length; the first row is the header).
pub fn read_table(bytes: &[u8], delimiter: u8) -> Result<Vec<Vec<String>>> {
    let mut reader = csv::ReaderBuilder::new()
        .flexible(true)
        .has_headers(false)
        .delimiter(delimiter)
        .from_reader(bytes);
    let mut rows = Vec::new();
    for record in reader.byte_records() {
        let record = record.context("malformed CSV")?;
        rows.push(
            record
                .iter()
                .map(|field| {
                    let text = String::from_utf8_lossy(field);
                    sanitize_terminal_text(&text).replace(['\n', '\t'], " ")
                })
                .collect(),
        );
    }
    Ok(rows)
}

/// Lays out table rows as aligned text lines with a rule under the header.
pub fn table_lines(rows: &[Vec<String>]) -> Vec<String> {
    let cols = rows.iter().map(Vec::len).max().unwrap_or(0);
    // Avoid a rectangular expansion dominated by missing cells, or padding alone
    // larger than the input budget. Preserve even long fields in the unaligned view.
    let projected = rows.len().saturating_mul(cols);
    let present = rows.iter().map(Vec::len).sum::<usize>();
    if projected - present > present
        || projected.saturating_mul(MAX_COLUMN_WIDTH + " │ ".len())
            > crate::io::DEFAULT_MAX_BYTES as usize
    {
        return rows.iter().map(|row| row.join(" │ ")).collect();
    }
    let mut widths = vec![0usize; cols];
    for row in rows {
        for (w, cell) in widths.iter_mut().zip(row) {
            *w = (*w).max(cell.width()).min(MAX_COLUMN_WIDTH);
        }
    }
    let mut lines = Vec::with_capacity(rows.len() + 1);
    for (i, row) in rows.iter().enumerate() {
        let cells: Vec<String> = widths
            .iter()
            .enumerate()
            .map(|(c, &w)| fit_cell(row.get(c).map_or("", String::as_str), w))
            .collect();
        lines.push(cells.join(" │ ").trim_end().to_owned());
        if i == 0 {
            let rule: Vec<String> = widths.iter().map(|&w| "─".repeat(w)).collect();
            lines.push(rule.join("─┼─"));
        }
    }
    lines
}

fn fit_cell(cell: &str, width: usize) -> String {
    let mut out = String::new();
    let mut used = 0;
    if cell.width() > width {
        for c in cell.chars() {
            let w = c.width().unwrap_or(0);
            if used + w + 1 > width {
                break;
            }
            out.push(c);
            used += w;
        }
        out.push('…');
        used += 1;
    } else {
        out.push_str(cell);
        used = cell.width();
    }
    out.extend(std::iter::repeat_n(' ', width.saturating_sub(used)));
    out
}

/// Indices of lines containing `query`, ignoring case.
pub fn search_lines(lines: &[String], query: &str) -> Vec<usize> {
    if query.is_empty() {
        return Vec::new();
    }
    let query = query.to_lowercase();
    lines
        .iter()
        .enumerate()
        .filter(|(_, line)| line.to_lowercase().contains(&query))
        .map(|(i, _)| i)
        .collect()
}
