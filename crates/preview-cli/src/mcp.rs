//! Read-only MCP server over stdio: `preview mcp [--root DIR]`.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Context as _;
use base64::Engine as _;
use bitefoundry_mcp::{
    Args, BoxFuture, McpError, McpHandler, McpServerConfig, McpToolDef, ReadOnlyPolicy,
    ToolCallOutput,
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

/// Largest PNG `render_page` returns; its base64 stays well inside the output budget.
const MAX_PNG_BYTES: usize = 4 << 20;

#[cfg(feature = "cdp")]
const RENDER_PAGE_ABOUT: &str = "A PDF page, SVG, image or HTML page (rendered offline at 1024x768 CSS px) as base64 PNG (at most 4 MiB; lower dpi if larger).";
#[cfg(not(feature = "cdp"))]
const RENDER_PAGE_ABOUT: &str =
    "A PDF page, SVG or image as base64 PNG (at most 4 MiB; lower dpi if larger).";
#[cfg(feature = "cdp")]
const RENDER_PAGE_PAGE: &str = "1-based PDF page or 1024x768 CSS-pixel HTML page (default 1)";
#[cfg(not(feature = "cdp"))]
const RENDER_PAGE_PAGE: &str = "1-based PDF page (default 1)";

pub fn config() -> McpServerConfig {
    McpServerConfig::new("preview", env!("CARGO_PKG_VERSION"))
        .with_read_only(true)
        .with_read_only_policy(ReadOnlyPolicy::HideFromListAndReject)
        .with_max_output_chars(6_000_000)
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
    ) -> Result<ToolCallOutput, McpError> {
        let args = Args::new(args)?;
        let result = match name {
            "inspect_file" => self.inspect_file(&args),
            "read_text" => self.read_text(&args),
            "search_file" => self.search_file(&args),
            "render_page" => self.render_page(
                &args,
                #[cfg(feature = "cdp")]
                cancel,
            ),
            "list_dir" => self.list_dir(&args),
            other => return Err(McpError::unknown_tool(other)),
        };
        match result {
            Ok(value) => ToolCallOutput::json(&value),
            Err(err) => Ok(ToolCallOutput::error(format!("{err:#}"))),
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
        let max = args.bounded_usize("max_outline", 200, 1, usize::MAX)?;
        let mut info = self.load(&path)?.info(&password)?;
        let total = info.outline.len();
        info.outline = info.outline.into_iter().skip(offset).take(max).collect();
        let next = offset.saturating_add(info.outline.len());
        let mut value = serde_json::to_value(&info)?;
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
        let max = args.bounded_usize("max_chars", 32_000, 1, usize::MAX)?;
        let source = self.load(&path)?;
        let text = source.extract_text(&password, pages, 100, offset.saturating_add(max))?;
        let chunk: String = text.text.chars().skip(offset).collect();
        let mut value = json!({ "text": chunk, "truncated": text.truncated });
        if text.truncated {
            value["next_offset"] = json!(offset + max);
        }
        Ok(value)
    }

    fn search_file(&self, args: &Args) -> anyhow::Result<Value> {
        args.reject_unknown(&["path", "query", "case_sensitive", "max_matches", "password"])?;
        let (path, password) = (args.required_str("path")?, password(args)?);
        let query = args.required_str("query")?;
        let case_sensitive = args.optional_bool("case_sensitive")?.unwrap_or(false);
        let max = args.bounded_usize("max_matches", 100, 1, usize::MAX)?;
        let source = self.load(&path)?;
        // PDF text is searched page by page so each match carries its page.
        let blocks: Vec<(Option<usize>, String)> = if source.kind == FileKind::Pdf {
            let doc = pdf::open_pdf(source.bytes.clone(), &password)?;
            (0..doc.pages().len())
                .map(|i| Ok((Some(i + 1), pdf::extract_text(&doc, i)?)))
                .collect::<anyhow::Result<_>>()?
        } else {
            vec![(
                None,
                source.extract_text(&password, None, 100, usize::MAX)?.text,
            )]
        };
        let needle = if case_sensitive {
            query.clone()
        } else {
            query.to_lowercase()
        };
        let mut matches = Vec::new();
        let mut truncated = false;
        'search: for (page, text) in &blocks {
            for (i, line) in sanitize_terminal_text(text).lines().enumerate() {
                let hay = if case_sensitive {
                    line.to_owned()
                } else {
                    line.to_lowercase()
                };
                if !hay.contains(&needle) {
                    continue;
                }
                if matches.len() == max {
                    truncated = true;
                    break 'search;
                }
                let mut hit = json!({ "line": i + 1, "text": line });
                if let Some(page) = page {
                    hit["page"] = json!(page);
                }
                matches.push(hit);
            }
        }
        Ok(json!({ "matches": matches, "truncated": truncated }))
    }

    fn render_page(
        &self,
        args: &Args,
        #[cfg(feature = "cdp")] cancel: &CancelHandle,
    ) -> anyhow::Result<Value> {
        args.reject_unknown(&["path", "page", "dpi", "password"])?;
        let (path, password) = (args.required_str("path")?, password(args)?);
        let page = args.bounded_usize("page", 1, 1, usize::MAX)?;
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
        Ok(json!({
            "mime_type": "image/png",
            "width": width,
            "height": height,
            "png_base64": base64::engine::general_purpose::STANDARD.encode(png),
        }))
    }

    fn list_dir(&self, args: &Args) -> anyhow::Result<Value> {
        args.reject_unknown(&["path", "show_hidden", "max_entries"])?;
        let path = args.optional_str("path")?.unwrap_or_else(|| ".".into());
        let show_hidden = args.optional_bool("show_hidden")?.unwrap_or(false);
        let max = args.bounded_usize("max_entries", 200, 1, usize::MAX)?;
        let dir = self.resolve(&path)?;
        let mut entries: Vec<_> = std::fs::read_dir(&dir)?
            .flatten()
            .map(|entry| (entry.file_name().to_string_lossy().into_owned(), entry))
            .filter(|(name, _)| show_hidden || !name.starts_with('.'))
            .collect();
        entries.sort_by(|a, b| a.0.cmp(&b.0));
        let truncated = entries.len() > max;
        let entries: Vec<Value> = (entries.into_iter().take(max))
            .map(|(name, entry)| {
                let file_type = entry.file_type().ok();
                let kind = match file_type {
                    Some(t) if t.is_dir() => "directory",
                    Some(t) if t.is_file() => pio::read_header_prefix(&entry.path(), 512, true)
                        .map_or("unreadable", |head| {
                            sniff(Some(&name), &head, head.len() == 512).as_str()
                        }),
                    _ => "other",
                };
                let mut item = json!({ "name": name, "kind": kind });
                if file_type.is_some_and(|t| t.is_file()) {
                    item["bytes"] = json!(entry.metadata().map_or(0, |m| m.len()));
                }
                item
            })
            .collect();
        Ok(json!({ "entries": entries, "truncated": truncated }))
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
    vec![
        McpToolDef::read_only(
            "inspect_file",
            "Kind, size, page count, lock state, PDF title/author/subject and a page of the outline.",
            schema(
                json!({
                    "path": path,
                    "outline_offset": { "type": "integer", "minimum": 0 },
                    "max_outline": count("Outline items per call (default 200)"),
                    "password": password,
                }),
                &["path"],
            ),
        ),
        McpToolDef::read_only(
            "read_text",
            "Terminal-safe text of a document; continue from next_offset (characters) when truncated.",
            schema(
                json!({
                    "path": path,
                    "pages": { "type": "string", "description": "1-based PDF page or range, e.g. 2 or 3-5" },
                    "offset": { "type": "integer", "minimum": 0 },
                    "max_chars": count("Characters per call (default 32000)"),
                    "password": password,
                }),
                &["path"],
            ),
        ),
        McpToolDef::read_only(
            "search_file",
            "Lines containing a query, with 1-based line numbers (and pages for PDFs).",
            schema(
                json!({
                    "path": path,
                    "query": { "type": "string" },
                    "case_sensitive": { "type": "boolean" },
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
            "Directory entries sorted by name, each with its detected kind.",
            schema(
                json!({
                    "path": { "type": "string", "description": "Directory, relative to the server root (default .)" },
                    "show_hidden": { "type": "boolean" },
                    "max_entries": count("Entries to return (default 200)"),
                }),
                &[],
            ),
        ),
    ]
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

    /// The tool's JSON on success, its error text on `isError`.
    fn call(handler: &Handler, tool: &str, arguments: Value) -> Result<Value, String> {
        let result = request(
            handler,
            "tools/call",
            json!({ "name": tool, "arguments": arguments }),
        );
        let text = result["content"][0]["text"].as_str().unwrap().to_owned();
        match result["isError"].as_bool() {
            Some(false) => Ok(serde_json::from_str(&text).unwrap()),
            _ => Err(text),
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
        let out = call(&handler, "render_page", json!({ "path": "noise.png" })).unwrap();
        let encoded = out["png_base64"].as_str().unwrap();
        assert!(encoded.len() > 32_000, "{}", encoded.len());
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .unwrap();
        assert_eq!(decoded, expected);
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
