# preview

Preview PDF, HTML, Markdown, SVG, images, code and data in the terminal: tabs, hot reload,
stdin pipes, and a read-only MCP server for AI agents. One binary, no runtime.

## Install

```sh
npm install -g @bitefoundry/preview
# or from source
cargo install --git https://github.com/BiteFoundry/preview preview-cli --locked
```

Prebuilt binaries: Windows, macOS and Linux (glibc 2.28+), x64 and arm64.

## Use

```sh
preview report.pdf notes.md          # TUI, one tab per file (Ctrl+Tab cycles)
preview                              # file tree of the current directory
curl -s https://example.com | preview --name page.html
preview cat diagram.svg              # pixels (kitty/sixel/iTerm2/half-block) or text
preview info report.pdf --json       # kind, size, pages, lock state, title, outline
preview text report.pdf --pages 2-4  # terminal-safe text
preview render report.pdf --page 3 --dpi 200 --out page3.png   # never overwrites
```

Encrypted PDFs: `--password-env VAR` reads the password from an environment variable; the
TUI prompts for it. Passwords are never taken on the command line.

TUI keys for PDFs: `[` `]` page, `g` go to page, `O` outline, `F6` text view, `+`/`-` zoom,
`/` search, `p` image protocol, `o` open externally, `q` quit. HTML and Markdown open in the
offline, no-JS pixel CSS renderer on pixel-capable terminals (`F6` toggles the cell view, `m`
switches to raw source, `j`/`k`/wheel scroll, `+`/`-` reflow zoom; `--mode pixel` forces pixels on
half-block terminals, and `--text-ui` forces the text UI). `.docx`/`.xlsx`/`.pptx` files open
in the BiteFoundry `docx`/`xlsx`/`pptx` apps with `e` when they are installed.
`preview cat` prints HTML and Markdown as text by default; pass `--format image|halfblock|halfblock-json`
for pixels.

## MCP

```json
{ "mcpServers": { "preview": { "command": "preview", "args": ["mcp", "--root", "/path/to/docs"] } } }
```

Read-only tools, confined to `--root` (default: the current directory; `..`, links and device
names are refused):

| Tool | Returns |
| --- | --- |
| `inspect_file` | kind, size, pages, lock state, PDF metadata, outline (paged by `outline_offset`) |
| `read_text` | text, paged by `offset`/`max_chars` (characters) |
| `search_file` | matching lines, with page numbers for PDFs |
| `render_page` | base64 PNG of a PDF page, HTML/Markdown page (`1024×768` CSS px scaled by `dpi / 96`), SVG or image (dpi ≤ 300, PNG ≤ 4 MiB) |
| `list_dir` | sorted entries with their detected kind |

## License

MIT, with third-party notices (including bundled PDF font/CMap data and MPL-2.0 source links) in [LICENSE](LICENSE).
