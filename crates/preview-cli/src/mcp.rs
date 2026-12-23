//! Read-only MCP server over stdio: `preview mcp [--root DIR]`.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Context as _;
use base64::Engine as _;
use bitefoundry_mcp::{
    Args, BoxFuture, McpError, McpHandler, McpServerConfig, McpToolDef, ReadOnlyPolicy,
    ToolCallOutput, ToolCallResponse,
};
use bitefoundry_runtime::path_scope::{PathScope, check_unlinked};
use bitefoundry_runtime::safe_text::sanitize_terminal_text;
use preview_core::io::{self as pio, DEFAULT_MAX_BYTES};
use preview_core::{DEFAULT_DPI, FileKind, MAX_DPI, Source, pdf, sniff};
use serde_json::{Value, json};

use crate::cli::parse_pages;
#[cfg(feature = "cdp")]
use crate::output::capture_html;
#[cfg(feature = "cdp")]
use preview_cdp::{CancelHandle, NetworkPolicy};

const MAX_OUTPUT_CHARS: usize = 6_000_000;
/// Largest PNG returned in an image content block.
const MAX_PNG_BYTES: usize = 4 << 20;

#[cfg(feature = "cdp")]
const RENDER_PAGE_ABOUT: &str = "Render a PDF page, SVG, image, or offline HTML page (1024x768 CSS px; requires a local supported browser) as a native PNG image block (raw PNG capped at 4 MiB; lower dpi for scalable formats if exceeded) plus mime_type, width, and height metadata. Pass password for encrypted PDFs. Use read_text for text extraction or inspect_file for page count and lock state.";
#[cfg(not(feature = "cdp"))]
const RENDER_PAGE_ABOUT: &str = "Render a PDF page, SVG, or image as a native PNG image block (raw PNG capped at 4 MiB; lower dpi for scalable formats if exceeded) plus mime_type, width, and height metadata. Pass password for encrypted PDFs. Use read_text for text extraction or inspect_file for page count and lock state.";
#[cfg(feature = "cdp")]
const RENDER_PAGE_PAGE: &str = "1-based PDF page or 1024x768 CSS-pixel HTML page (default 1)";
#[cfg(not(feature = "cdp"))]
const RENDER_PAGE_PAGE: &str = "1-based PDF page (default 1)";

pub fn config() -> McpServerConfig {
    McpServerConfig::new("preview", env!("CARGO_PKG_VERSION"))
        .with_read_only(true)
        .with_read_only_policy(ReadOnlyPolicy::HideFromListAndReject)
        .with_max_output_chars(MAX_OUTPUT_CHARS)
}

/// Serves until stdin closes. `root` defaults to the current directory.
pub async fn serve(root: Option<PathBuf>) -> anyhow::Result<()> {
    let root = match root {
        Some(root) => root,
        None => std::env::current_dir()?,
    };
    let handler = Handler::new(&root)?;
    bitefoundry_mcp::run_stdio(config(), handler)
        .await
        .map_err(|err| anyhow::anyhow!("{err}"))
}

pub struct Handler {
    scope: Arc<Scope>,
    tools: Vec<McpToolDef>,
}

struct Scope {
    root: PathBuf,
    scope: PathScope,
}

impl Handler {
    pub fn new(root: &Path) -> anyhow::Result<Self> {
        let root = std::path::absolute(root)?;
        let scope = PathScope::new(&root, true)?;
        Ok(Self {
            scope: Arc::new(Scope { root, scope }),
            tools: tools(),
        })
    }
}

impl McpHandler for Handler {
    fn tools(&self) -> &[McpToolDef] {
        &self.tools
    }

    fn call_tool<'a>(
        &'a self,
        name: &'a str,
        args: Value,
    ) -> BoxFuture<'a, Result<ToolCallOutput, McpError>> {
        Box::pin(async move {
            self.call_tool_response(name, args)
                .await
                .map(ToolCallResponse::into_output)
        })
    }

    fn call_tool_response<'a>(
        &'a self,
        name: &'a str,
        args: Value,
    ) -> BoxFuture<'a, Result<ToolCallResponse, McpError>> {
        let (scope, tool) = (self.scope.clone(), name.to_owned());
        Box::pin(async move {
            // A dropped (cancelled) call kills the capture browser instead of leaving it running.
            #[cfg(feature = "cdp")]
            let (cancel, _kill_on_drop) = {
                let cancel = CancelHandle::new();
                (cancel.clone(), CancelOnDrop(cancel))
            };
            tokio::task::spawn_blocking(move || {
                scope.call(
                    &tool,
                    &args,
                    #[cfg(feature = "cdp")]
                    &cancel,
                )
            })
            .await
            .map_err(|err| McpError::internal(format!("{name} failed: {err}")))?
        })
    }
}

/// Kills a running HTML capture when its tool call is dropped.
#[cfg(feature = "cdp")]
struct CancelOnDrop(CancelHandle);

#[cfg(feature = "cdp")]
impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

impl Scope {
    fn call(
        &self,
        name: &str,
        args: &Value,
        #[cfg(feature = "cdp")] cancel: &CancelHandle,
    ) -> Result<ToolCallResponse, McpError> {
        let args = Args::new(args)?;
        let result = match name {
            "inspect_file" => self.inspect_file(&args),
            "read_text" => self.read_text(&args),
            "search_file" => self.search_file(&args),
            "render_page" => match self.render_page(
                &args,
                #[cfg(feature = "cdp")]
                cancel,
            ) {
                Ok((meta, encoded)) => {
                    return Ok(
                        ToolCallResponse::from(ToolCallOutput::json_structured(&meta)?)
                            .with_image("image/png", encoded),
                    );
                }
                Err(err) => Err(err),
            },
            "list_dir" => self.list_dir(&args),
            other => return Err(McpError::unknown_tool(other)),
        };
        match result {
            Ok(value) => Ok(ToolCallOutput::json_structured(&value)?.into()),
            Err(err) => Ok(ToolCallOutput::coded_error("tool_error", &format!("{err:#}")).into()),
        }
    }

    /// Checks, in order: unsafe Windows names, links below the root, then root containment.
    fn resolve(&self, raw: &str) -> anyhow::Result<PathBuf> {
        let raw = Path::new(raw);
        let candidate = if raw.is_absolute() {
            raw.to_path_buf()
        } else {
            self.root.join(raw)
        };
        pio::reject_unsafe_windows_path(&candidate)?;
        check_unlinked(&candidate, self.scope.raw_root())?;
        Ok(self.scope.resolve(raw, true)?)
    }

    fn load(&self, raw: &str) -> anyhow::Result<Source> {
        let path = self.resolve(raw)?;
        let bytes = pio::read_regular_bounded(&path, DEFAULT_MAX_BYTES, true)
            .with_context(|| format!("cannot read {raw}"))?;
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned());
        let mut source = Source::new(name, bytes, None);
        if let Some(dir) = path.parent() {
            source = source.with_base_dir(dir.to_path_buf());
        }
        Ok(source.with_path(path))
    }

    fn inspect_file(&self, args: &Args) -> anyhow::Result<Value> {
        args.reject_unknown(&["path", "outline_offset", "max_outline", "password"])?;
        let (path, password) = (args.required_str("path")?, password(args)?);
        let offset = args.optional_usize("outline_offset")?.unwrap_or(0);
        let max = positive(args, "max_outline", 200)?;
        let source = self.load(&path)?;
        let mut info = source.info(&password)?;
        let total = info.outline.len();
        let outline = std::mem::take(&mut info.outline);
        let mut value = crate::output::info_value(&source, &info, DEFAULT_MAX_BYTES)?;
        value["truncated"] = json!(false);
        let mut overhead = value.to_string().chars().count();
        if offset < total {
            overhead += format!(r#","outline":[],"next_outline_offset":{total}"#).len();
        }
        anyhow::ensure!(
            overhead <= MAX_OUTPUT_CHARS,
            "metadata exceeds the MCP output budget"
        );
        let mut page = Items::new(overhead);
        for item in outline.into_iter().skip(offset).take(max) {
            if !page.push(serde_json::to_value(item)?) {
                break;
            }
        }
        let next = offset + page.items.len();
        anyhow::ensure!(
            next > offset || next >= total,
            "outline item exceeds the MCP output budget"
        );
        if !page.items.is_empty() {
            value["outline"] = Value::Array(page.items);
        }
        value["truncated"] = json!(next < total);
        if next < total {
            value["next_outline_offset"] = json!(next);
        }
        Ok(value)
    }

    fn read_text(&self, args: &Args) -> anyhow::Result<Value> {
        args.reject_unknown(&["path", "pages", "offset", "max_chars", "password"])?;
        let (path, password) = (args.required_str("path")?, password(args)?);
        let pages = (args.optional_str("pages")?.as_deref())
            .map(parse_pages)
            .transpose()
            .map_err(McpError::invalid_params)?
            .map(|range| (range.first, range.last));
        let offset = args.optional_usize("offset")?.unwrap_or(0);
        let max = positive(args, "max_chars", 32_000)?.min(MAX_OUTPUT_CHARS);
        let source = self.load(&path)?;
        let mut text = match source.kind {
            #[cfg(feature = "office")]
            FileKind::Office => {
                crate::office_text::office_text_page(&source, DEFAULT_MAX_BYTES, offset, max)?
            }
            #[cfg(not(feature = "office"))]
            FileKind::Office => anyhow::bail!(crate::output::OFFICE_REQUIRED),
            _ => source.extract_text_page(&password, pages, offset, max)?,
        };
        // The only JSON escapes left after terminal sanitization cost two characters.
        let envelope = json!({"text":"","truncated":true,"next_offset":usize::MAX});
        let mut budget = MAX_OUTPUT_CHARS - envelope.to_string().len();
        let mut count = 0;
        for (index, ch) in text.text.char_indices() {
            let cost = if matches!(ch, '"' | '\\' | '\n' | '\t') {
                2
            } else {
                1
            };
            if cost > budget {
                text.text.truncate(index);
                text.truncated = true;
                break;
            }
            budget -= cost;
            count += 1;
        }
        let mut value = serde_json::to_value(&text)?;
        if text.truncated {
            value["next_offset"] = json!(offset + count);
        }
        Ok(value)
    }

    fn search_file(&self, args: &Args) -> anyhow::Result<Value> {
        args.reject_unknown(&["path", "query", "case_sensitive", "max_matches", "password"])?;
        let (path, password) = (args.required_str("path")?, password(args)?);
        let query = args.required_str("query")?;
        let case_sensitive = args.optional_bool("case_sensitive")?.unwrap_or(false);
        let max = positive(args, "max_matches", 100)?;
        let source = self.load(&path)?;
        let (matches, truncated) = if source.kind == FileKind::Office {
            #[cfg(feature = "office")]
            {
                crate::office_text::search_office_lines(
                    &source,
                    DEFAULT_MAX_BYTES,
                    &query,
                    case_sensitive,
                    max,
                )?
            }
            #[cfg(not(feature = "office"))]
            anyhow::bail!(crate::output::OFFICE_REQUIRED)
        } else {
            let mut search = LineSearch::new(&query, case_sensitive, max);
            if source.kind == FileKind::Pdf {
                let doc = pdf::open_pdf(source.bytes.clone(), &password)?;
                for i in 0..doc.pages().len() {
                    if !search.scan(&pdf::extract_text(&doc, i)?, Some(i + 1)) {
                        break;
                    }
                }
            } else {
                search.scan(&source.document_text()?, None);
            }
            search.finish()
        };
        let mut value = json!({ "truncated": truncated });
        value["matches"] = Value::Array(matches);
        Ok(value)
    }

    fn render_page(
        &self,
        args: &Args,
        #[cfg(feature = "cdp")] cancel: &CancelHandle,
    ) -> anyhow::Result<(Value, String)> {
        args.reject_unknown(&["path", "page", "dpi", "password"])?;
        let (path, password) = (args.required_str("path")?, password(args)?);
        let page = positive(args, "page", 1)?;
        let dpi = match args.get("dpi") {
            None | Some(Value::Null) => DEFAULT_DPI,
            Some(value) => value
                .as_f64()
                .map(|dpi| dpi as f32)
                .filter(|dpi| dpi.is_finite() && *dpi > 0.0 && *dpi <= MAX_DPI)
                .ok_or_else(|| {
                    McpError::invalid_params(format!("'dpi' must be in (0, {MAX_DPI}]"))
                })?,
        };
        let source = self.load(&path)?;
        let (width, height, png) = match source.kind {
            // Offline: the page sees only files beside it, never the network.
            #[cfg(feature = "cdp")]
            FileKind::Html => {
                let (offline, cancel) = (NetworkPolicy::Offline, Some(cancel));
                let page =
                    capture_html(&source, page - 1, dpi, DEFAULT_MAX_BYTES, offline, cancel)?;
                (page.width, page.height, page.png)
            }
            _ => {
                let rendered = source.render(page - 1, dpi, &password)?;
                (rendered.width, rendered.height, rendered.to_png()?)
            }
        };
        anyhow::ensure!(
            png.len() <= MAX_PNG_BYTES,
            "PNG is {} bytes, over the {MAX_PNG_BYTES}-byte limit: retry with a lower dpi",
            png.len()
        );
        let meta = json!({ "mime_type": "image/png", "width": width, "height": height });
        Ok((meta, base64::engine::general_purpose::STANDARD.encode(png)))
    }

    fn list_dir(&self, args: &Args) -> anyhow::Result<Value> {
        args.reject_unknown(&["path", "show_hidden", "max_entries"])?;
        let path = args.optional_str("path")?.unwrap_or_else(|| ".".into());
        let show_hidden = args.optional_bool("show_hidden")?.unwrap_or(false);
        let max = positive(args, "max_entries", 200)?;
        let dir = self.resolve(&path)?;
        let overhead = r#"{"entries":[],"truncated":false}"#.len();
        // Even an empty name and kind require this much space on the wire.
        let k = max.min((MAX_OUTPUT_CHARS - overhead) / r#"{"name":"","kind":""}"#.len());
        let mut top = BTreeSet::new();
        let mut page = Items::new(overhead);
        for entry in std::fs::read_dir(&dir)?.flatten() {
            let raw = entry.file_name();
            let name = raw.to_string_lossy().into_owned();
            if show_hidden || !name.starts_with('.') {
                top.insert((name, raw));
                if top.len() > k {
                    top.pop_last();
                    page.truncated = true;
                }
            }
        }
        for (name, raw) in top {
            let path = dir.join(raw);
            let metadata = path.symlink_metadata().ok();
            let kind = match &metadata {
                Some(m) if m.is_dir() => "directory",
                Some(m) if m.is_file() => pio::read_header_prefix(&path, 512, true)
                    .map_or("unreadable", |head| {
                        sniff(Some(&name), &head, head.len() == 512).as_str()
                    }),
                _ => "other",
            };
            let mut item = json!({ "name": name, "kind": kind });
            if let Some(file) = metadata.filter(|m| m.is_file()) {
                item["bytes"] = json!(file.len());
            }
            if !page.push(item) {
                break;
            }
        }
        let mut value = json!({ "truncated": page.truncated });
        value["entries"] = Value::Array(page.items);
        Ok(value)
    }
}

fn positive(args: &Args, key: &str, default: usize) -> anyhow::Result<usize> {
    let n = args.optional_usize(key)?.unwrap_or(default);
    anyhow::ensure!(n > 0, "'{key}' must be >= 1");
    Ok(n)
}

/// Reserve the empty response envelope once, then charge each compact JSON item and comma.
struct Items {
    items: Vec<Value>,
    remaining: usize,
    truncated: bool,
}

impl Items {
    fn new(overhead: usize) -> Self {
        Self {
            items: Vec::new(),
            remaining: MAX_OUTPUT_CHARS - overhead,
            truncated: false,
        }
    }

    fn push(&mut self, item: Value) -> bool {
        let cost = item.to_string().chars().count() + usize::from(!self.items.is_empty());
        if cost > self.remaining {
            self.truncated = true;
            return false;
        }
        self.remaining -= cost;
        self.items.push(item);
        true
    }
}

pub(crate) struct LineSearch {
    needle: String,
    case_sensitive: bool,
    max: usize,
    line: usize,
    hits: Items,
}

impl LineSearch {
    pub(crate) fn new(query: &str, case_sensitive: bool, max: usize) -> Self {
        Self {
            needle: if case_sensitive {
                query.to_owned()
            } else {
                query.to_lowercase()
            },
            case_sensitive,
            max,
            line: 0,
            hits: Items::new(r#"{"matches":[],"truncated":false}"#.len()),
        }
    }

    pub(crate) fn scan(&mut self, text: &str, page: Option<usize>) -> bool {
        if page.is_some() {
            self.line = 0;
        }
        for line in sanitize_terminal_text(text).split('\n') {
            self.line += 1;
            let found = if self.case_sensitive {
                line.contains(&self.needle)
            } else {
                line.to_lowercase().contains(&self.needle)
            };
            if found {
                if self.hits.items.len() == self.max
                    || line.chars().nth(self.hits.remaining).is_some()
                {
                    self.hits.truncated = true;
                    return false;
                }
                let mut hit = json!({ "line": self.line, "text": line });
                if let Some(page) = page {
                    hit["page"] = json!(page);
                }
                if !self.hits.push(hit) {
                    return false;
                }
            }
        }
        true
    }

    pub(crate) fn finish(self) -> (Vec<Value>, bool) {
        (self.hits.items, self.hits.truncated)
    }
}

fn password(args: &Args) -> Result<String, McpError> {
    Ok(args.optional_str("password")?.unwrap_or_default())
}

fn tools() -> Vec<McpToolDef> {
    let path = json!({ "type": "string", "description": "File path, relative to the server root" });
    let password = json!({ "type": "string", "description": "PDF password" });
    let count = |what: &str| json!({ "type": "integer", "minimum": 1, "description": what });
    let schema = |properties: Value, required: &[&str]| {
        json!({
            "type": "object",
            "properties": properties,
            "required": required,
            "additionalProperties": false,
        })
    };
    let mut tools = vec![
        McpToolDef::read_only(
            "inspect_file",
            "Inspect file metadata and document outline (kind, size, page count, lock state, PDF title/author/subject, and an optional paginated outline slice) without returning body text. Always returns truncated and includes next_outline_offset when more outline items remain; locked PDFs report locked/password_required and accept password. Use read_text for text content, search_file to locate matching lines, render_page for page images, or list_dir for directories.",
            schema(
                json!({
                    "path": path,
                    "outline_offset": { "type": "integer", "minimum": 0, "description": "0-based outline item index for pagination (default 0); pass next_outline_offset from a truncated response." },
                    "max_outline": count("Outline items per call (default 200)"),
                    "password": password,
                }),
                &["path"],
            ),
        ),
        McpToolDef::read_only(
            "read_text",
            "Extract terminal-safe text from a document, returning text, truncated, and next_offset (character index, present only when truncated) to continue reading with the same pages filter. Use pages for 1-based PDF ranges and password for encrypted PDFs. Use search_file to locate specific lines, inspect_file for metadata, or render_page for visual layouts.",
            schema(
                json!({
                    "path": path,
                    "pages": { "type": "string", "description": "1-based PDF page or range, e.g. 2 or 3-5" },
                    "offset": { "type": "integer", "minimum": 0, "description": "0-based character offset to resume from (default 0); pass next_offset from a truncated response." },
                    "max_chars": count("Characters per call (default 32000)"),
                    "password": password,
                }),
                &["path"],
            ),
        ),
        McpToolDef::read_only(
            "search_file",
            "Search a file for lines containing a literal substring (case-insensitive by default; not regex), returning 1-based line numbers (reset per page for PDFs, with page numbers) and truncated when matches exceed max_matches or the output budget. Pass password for encrypted PDFs. Use read_text for sequential full or ranged text, or inspect_file for metadata and outline.",
            schema(
                json!({
                    "path": path,
                    "query": { "type": "string", "description": "Literal substring to search for (plain text, not a regular expression)." },
                    "case_sensitive": { "type": "boolean", "description": "Match exact letter case when true; case-insensitive substring matching by default (false)." },
                    "max_matches": count("Matches to return (default 100)"),
                    "password": password,
                }),
                &["path", "query"],
            ),
        ),
        McpToolDef::read_only(
            "render_page",
            RENDER_PAGE_ABOUT,
            schema(
                json!({
                    "path": path,
                    "page": count(RENDER_PAGE_PAGE),
                    "dpi": { "type": "number", "exclusiveMinimum": 0, "maximum": MAX_DPI, "description": "Default 150" },
                    "password": password,
                }),
                &["path"],
            ),
        ),
        McpToolDef::read_only(
            "list_dir",
            "List entries in a directory under the server root, sorted by name, returning entries containing name, kind, and bytes for regular files, plus truncated when capped by max_entries or the output budget. Hides dot-prefixed entries unless show_hidden is true and rejects non-directory or out-of-root paths. Combine the directory path and entry name for follow-up inspect_file, read_text, or search_file calls.",
            schema(
                json!({
                    "path": { "type": "string", "description": "Directory, relative to the server root (default .)" },
                    "show_hidden": { "type": "boolean", "description": "Include dot-prefixed hidden entries when true (default false)." },
                    "max_entries": count("Entries to return (default 200)"),
                }),
                &[],
            ),
        ),
    ];
    for tool in &mut tools {
        tool.annotations.open_world_hint = Some(false);
    }
    tools
}

#[cfg(test)]
mod tests {
    use super::*;
    use bitefoundry_mcp::{
        SUPPORTED_PROTOCOL_VERSIONS, dispatch_request, validate_schema_additional_properties,
    };
    use preview_core::RenderedPage;

    fn root(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("preview-mcp-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn request(handler: &Handler, method: &str, params: Value) -> Value {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let response = runtime.block_on(dispatch_request(
            json!(1),
            method,
            params,
            &config(),
            handler,
            SUPPORTED_PROTOCOL_VERSIONS,
        ));
        serde_json::from_str::<Value>(&response.to_json_string()).unwrap()["result"].take()
    }

    fn rpc(handler: &Handler, tool: &str, arguments: Value) -> Value {
        let result = request(
            handler,
            "tools/call",
            json!({ "name": tool, "arguments": arguments }),
        );
        let content = &result["content"][0];
        assert_eq!(content["type"], "text");
        let text = content["text"].as_str().unwrap();
        assert!(text.chars().count() <= MAX_OUTPUT_CHARS);
        assert_eq!(
            serde_json::from_str::<Value>(text).unwrap(),
            result["structuredContent"]
        );
        result
    }

    fn call(handler: &Handler, tool: &str, arguments: Value) -> Result<Value, String> {
        let mut result = rpc(handler, tool, arguments);
        match result["isError"].as_bool() {
            Some(false) => Ok(result["structuredContent"].take()),
            Some(true) => {
                let error = &result["structuredContent"]["error"];
                assert_eq!(error["code"], "tool_error");
                Err(error["message"].as_str().unwrap().to_owned())
            }
            None => panic!("missing isError"),
        }
    }

    #[test]
    fn render_page_round_trips_a_large_png_byte_for_byte() {
        let dir = root("render");
        // Noise barely compresses, so the base64 is far past the kit's default 32,000 chars.
        let mut seed = 0x1234_5678_u32;
        let rgba = (0..160 * 160 * 4)
            .map(|i| match i % 4 {
                3 => 255,
                _ => {
                    seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                    (seed >> 24) as u8
                }
            })
            .collect();
        let png = RenderedPage {
            width: 160,
            height: 160,
            rgba,
        }
        .to_png()
        .unwrap();
        std::fs::write(dir.join("noise.png"), &png).unwrap();
        let expected = Source::new(Some("noise.png".into()), png, None)
            .render(0, DEFAULT_DPI, "")
            .unwrap()
            .to_png()
            .unwrap();

        let handler = Handler::new(&dir).unwrap();
        let args = json!({ "path": "noise.png" });
        let result = rpc(&handler, "render_page", args.clone());
        assert_eq!(result["isError"], false);
        assert_eq!(result["content"].as_array().unwrap().len(), 2);
        let out = &result["structuredContent"];
        assert_eq!(
            out,
            &json!({"width":160, "height":160, "mime_type":"image/png"})
        );
        assert!(
            !result["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("png_base64")
        );
        let image = &result["content"][1];
        assert_eq!(image["type"], "image");
        assert_eq!(image["mimeType"], "image/png");
        let encoded = image["data"].as_str().unwrap();
        assert!(encoded.len() > 32_000, "{}", encoded.len());
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .unwrap();
        assert_eq!(decoded, expected);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let response = runtime
            .block_on(handler.call_tool_response("render_page", args.clone()))
            .unwrap()
            .with_warning("warning");
        assert_eq!(response.images()[0].data, encoded);
        let direct = runtime
            .block_on(handler.call_tool("render_page", args))
            .unwrap();
        assert_eq!(direct.structured_content.as_ref(), Some(out));
        assert_eq!(
            (out["width"].clone(), out["mime_type"].clone()),
            (json!(160), json!("image/png"))
        );

        let too_sharp = call(
            &handler,
            "render_page",
            json!({ "path": "noise.png", "dpi": 301 }),
        );
        assert!(too_sharp.unwrap_err().contains("dpi"));
        let args = json!({ "path": "noise.png", "output_path": "copy.png" });
        assert!(call(&handler, "render_page", args).is_err());
        assert_eq!(
            std::fs::read_dir(&dir).unwrap().count(),
            1,
            "MCP must not write files"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn escaped_cjk_pages_reassemble_without_gaps() {
        let dir = root("escaped");
        let original = "한\"\t\\\n".repeat(MAX_OUTPUT_CHARS / 8);
        std::fs::write(dir.join("body.txt"), &original).unwrap();
        let handler = Handler::new(&dir).unwrap();
        let mut text = String::new();
        let mut offset = 0;
        loop {
            let page = call(
                &handler,
                "read_text",
                json!({"path":"body.txt","offset":offset,"max_chars":usize::MAX}),
            )
            .unwrap();
            let chunk = page["text"].as_str().unwrap();
            text.push_str(chunk);
            if page["truncated"] == false {
                assert!(page.get("next_offset").is_none());
                break;
            }
            assert_eq!(page["truncated"], true);
            assert!(!chunk.is_empty());
            offset += chunk.chars().count();
            assert_eq!(page["next_offset"], offset);
        }
        assert!(offset > 0);
        assert_eq!(text, original);
        let end = call(
            &handler,
            "read_text",
            json!({"path":"body.txt","offset":usize::MAX}),
        )
        .unwrap();
        assert_eq!(end, json!({"text":"","truncated":false}));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn escaped_outline_and_hits_respect_serialized_budget() {
        let dir = root("budget");
        let heading = "\\".repeat(MAX_OUTPUT_CHARS / 4);
        let raw = format!("<html><h1>A{heading}</h1><h1>B{heading}</h1></html>");
        std::fs::write(dir.join("headings.html"), raw).unwrap();
        let handler = Handler::new(&dir).unwrap();
        let page = call(
            &handler,
            "inspect_file",
            json!({"path":"headings.html","max_outline":usize::MAX}),
        )
        .unwrap();
        assert_eq!(page["next_outline_offset"], 1);
        assert_eq!(page["truncated"], true);
        assert_eq!(page["outline"][0]["title"], format!("A{heading}"));
        let end = call(
            &handler,
            "inspect_file",
            json!({"path":"headings.html","outline_offset":1}),
        )
        .unwrap();
        assert_eq!(end["truncated"], false);
        assert_eq!(end["outline"][0]["title"], format!("B{heading}"));
        let hits = call(
            &handler,
            "search_file",
            json!({"path":"headings.html","query":"\\","case_sensitive":true}),
        )
        .unwrap();
        assert_eq!(hits["matches"].as_array().unwrap().len(), 1);
        assert_eq!(hits["truncated"], true);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn page_size_zero_reports_a_lower_bound() {
        let dir = root("limits");
        let handler = Handler::new(&dir).unwrap();
        for (tool, key) in [
            ("inspect_file", "max_outline"),
            ("read_text", "max_chars"),
            ("search_file", "max_matches"),
            ("list_dir", "max_entries"),
        ] {
            let mut args = json!({"path":".",key:0});
            if tool == "search_file" {
                args["query"] = json!("text");
            }
            let err = call(&handler, tool, args).unwrap_err();
            assert!(
                err.contains("must be >= 1") && !err.contains(&usize::MAX.to_string()),
                "{err}"
            );
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn office_metadata_survives_unreadable_documents() {
        let dir = root("ole");
        std::fs::write(dir.join("locked.xlsm"), b"\xd0\xcf\x11\xe0\xa1\xb1\x1a\xe1").unwrap();
        let handler = Handler::new(&dir).unwrap();
        let args = json!({"path":"locked.xlsm"});
        let info = call(&handler, "inspect_file", args.clone()).unwrap();
        assert_eq!(info["kind"], "office");
        assert_eq!(info["format"], "xlsx");
        assert!(info["error"].as_str().unwrap().contains("OLE2"));
        let why = if cfg!(feature = "office") {
            "OLE2"
        } else {
            "office files require the office feature"
        };
        for tool in ["read_text", "search_file"] {
            let mut request = args.clone();
            if tool == "search_file" {
                request["query"] = json!("text");
            }
            assert!(call(&handler, tool, request).unwrap_err().contains(why));
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(feature = "office")]
    #[test]
    fn office_inspect_read_and_search() {
        let dir = root("ooxml");
        let handler = Handler::new(&dir).unwrap();
        for (name, bytes, expected) in crate::office_text::tests::documents() {
            std::fs::write(dir.join(name), bytes).unwrap();
            let info = call(&handler, "inspect_file", json!({"path":name})).unwrap();
            assert_eq!(info["kind"], "office");
            assert_eq!(info["format"], &name[..4]);
            assert!(info.get("error").is_none(), "{info}");
            let page = call(
                &handler,
                "read_text",
                json!({"path":name,"offset":1,"max_chars":2}),
            )
            .unwrap();
            assert_eq!(
                page["text"],
                expected.chars().skip(1).take(2).collect::<String>()
            );
            assert_eq!(page["next_offset"], 3);
            let hits = call(
                &handler,
                "search_file",
                json!({"path":name, "query":"nEEDle","max_matches":1}),
            )
            .unwrap();
            assert_eq!(hits["matches"].as_array().unwrap().len(), 1, "{name}");
            assert_eq!(hits["truncated"], expected.matches("Needle").count() > 1);
            let exact = call(
                &handler,
                "search_file",
                json!({"path":name, "query":"nEEDle","case_sensitive":true}),
            )
            .unwrap();
            assert_eq!(exact["matches"], json!([]));
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn inspect_file_and_read_text_page_through_long_results() {
        let dir = root("pages");
        let doc = "# One\n\n## Two\n\n## Three\n\n# Four\n\n# Five\n";
        std::fs::write(dir.join("doc.md"), doc).unwrap();
        std::fs::write(dir.join("kr.txt"), "가나다라마바사").unwrap();
        let handler = Handler::new(&dir).unwrap();

        let first = call(
            &handler,
            "inspect_file",
            json!({ "path": "doc.md", "max_outline": 2 }),
        );
        let first = first.unwrap();
        assert_eq!(first["outline"].as_array().unwrap().len(), 2);
        assert_eq!(first["truncated"], json!(true));
        assert_eq!(first["next_outline_offset"], json!(2));
        let args = json!({ "path": "doc.md", "outline_offset": 4, "max_outline": 2 });
        let last = call(&handler, "inspect_file", args).unwrap();
        assert_eq!(last["outline"][0]["title"], json!("Five"));
        assert_eq!(last["truncated"], json!(false));
        assert!(last.get("next_outline_offset").is_none());

        let head = call(
            &handler,
            "read_text",
            json!({ "path": "kr.txt", "max_chars": 3 }),
        )
        .unwrap();
        assert_eq!(
            (head["text"].clone(), head["next_offset"].clone()),
            (json!("가나다"), json!(3))
        );
        let args = json!({ "path": "kr.txt", "offset": 6, "max_chars": 3 });
        let tail = call(&handler, "read_text", args).unwrap();
        assert_eq!(
            (tail["text"].clone(), tail["truncated"].clone()),
            (json!("사"), json!(false))
        );

        let hits = call(
            &handler,
            "search_file",
            json!({ "path": "doc.md", "query": "tWO" }),
        )
        .unwrap();
        assert_eq!(hits["matches"].as_array().unwrap().len(), 1);
        assert!(hits["matches"][0]["text"].as_str().unwrap().contains("Two"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn list_dir_sorts_hides_dotfiles_and_sniffs_files_past_512_bytes() {
        let dir = root("list");
        let mut report = b"%PDF-1.7\n".to_vec();
        report.resize(2048, b' ');
        std::fs::write(dir.join("report"), &report).unwrap();
        // The 512-byte header cuts the 3-byte character after 511 ASCII bytes.
        std::fs::write(dir.join("notes"), format!("{}가 and more", "a".repeat(511))).unwrap();
        std::fs::write(dir.join(".secret"), b"x").unwrap();
        std::fs::create_dir(dir.join("sub")).unwrap();
        let handler = Handler::new(&dir).unwrap();

        let listing = call(&handler, "list_dir", json!({})).unwrap();
        let entries: Vec<(&str, &str)> = (listing["entries"].as_array().unwrap().iter())
            .map(|e| (e["name"].as_str().unwrap(), e["kind"].as_str().unwrap()))
            .collect();
        assert_eq!(
            entries,
            [("notes", "text"), ("report", "pdf"), ("sub", "directory")]
        );
        let all = call(
            &handler,
            "list_dir",
            json!({ "show_hidden": true, "max_entries": 1 }),
        );
        let all = all.unwrap();
        assert_eq!(all["entries"][0]["name"], json!(".secret"));
        assert_eq!(all["truncated"], json!(true));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn paths_outside_the_root_are_rejected() {
        let base = root("scope");
        let (inside, outside) = (base.join("inside"), base.join("outside"));
        std::fs::create_dir_all(&inside).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("secret.txt"), b"secret").unwrap();
        let handler = Handler::new(&inside).unwrap();

        let absolute = outside.join("secret.txt").to_string_lossy().into_owned();
        for path in ["../outside/secret.txt", "NUL", "con.txt", absolute.as_str()] {
            let read = call(&handler, "read_text", json!({ "path": path }));
            assert!(read.is_err(), "{path} was readable");
        }
        assert!(call(&handler, "list_dir", json!({ "path": ".." })).is_err());

        #[cfg(windows)]
        {
            let status = std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(inside.join("link"))
                .arg(&outside)
                .stdout(std::process::Stdio::null())
                .status()
                .unwrap();
            assert!(status.success());
            let read = call(&handler, "read_text", json!({ "path": "link/secret.txt" }));
            assert!(read.unwrap_err().contains("linked path"));
            assert!(call(&handler, "list_dir", json!({ "path": "link" })).is_err());
        }
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn server_lists_only_read_only_tools_without_output_paths() {
        let dir = root("schema");
        let handler = Handler::new(&dir).unwrap();
        assert!(config().read_only);
        let tools = request(&handler, "tools/list", json!({}))["tools"].take();
        let tools = tools.as_array().unwrap();
        let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
        assert_eq!(
            names,
            [
                "inspect_file",
                "read_text",
                "search_file",
                "render_page",
                "list_dir"
            ]
        );
        let render = &tools[3];
        assert_eq!(render["annotations"]["idempotentHint"], json!(true));
        let about = render["description"].as_str().unwrap();
        assert_eq!(about.contains("HTML"), cfg!(feature = "cdp"), "{about}");
        assert!(!about.contains("Markdown"), "{about}");
        for tool in tools {
            assert_eq!(tool["annotations"]["readOnlyHint"], json!(true), "{tool}");
            validate_schema_additional_properties(&tool["inputSchema"]).unwrap();
            assert!(
                tool["inputSchema"]["properties"]
                    .get("output_path")
                    .is_none()
            );
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn tools_and_parameters_are_described_and_closed_world() {
        let dir = root("described");
        let handler = Handler::new(&dir).unwrap();
        let tools = request(&handler, "tools/list", json!({}))["tools"].take();
        let tools = tools.as_array().unwrap();
        assert_eq!(tools.len(), 5);
        let described = |value: &Value| {
            (value["description"].as_str()).is_some_and(|about| !about.trim().is_empty())
        };
        for tool in tools {
            assert!(described(tool), "{tool}");
            assert_eq!(tool["annotations"]["openWorldHint"], json!(false), "{tool}");
            for (name, property) in tool["inputSchema"]["properties"].as_object().unwrap() {
                assert!(described(property), "{}.{name}", tool["name"]);
            }
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn render_page_refuses_html_and_markdown() {
        let dir = root("rich");
        std::fs::write(dir.join("page.html"), "<h1>Hi</h1>").unwrap();
        std::fs::write(dir.join("notes.md"), "# Hi\n").unwrap();
        let handler = Handler::new(&dir).unwrap();
        // With cdp the HTML page is captured by a real browser (see preview-cdp's live test).
        #[cfg(not(feature = "cdp"))]
        {
            let html = call(&handler, "render_page", json!({ "path": "page.html" }));
            assert!(html.unwrap_err().contains("requires the cdp feature"));
        }
        let md = call(&handler, "render_page", json!({ "path": "notes.md" }));
        assert!(md.unwrap_err().contains("rendered as rich text"));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
