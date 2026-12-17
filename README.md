# preview

Preview PDF, HTML, Markdown, Office (`.docx`/`.xlsx`/`.pptx`), SVG, images, code and data in the
terminal: tabs, hot reload, stdin pipes, and a read-only MCP server for AI agents.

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
preview deck.html --mode pixel       # open HTML directly in live CDP pixel mode
preview                              # file tree of the current directory
curl -s https://example.com | preview --name page.html
preview cat README.md                # styled ANSI on a color TTY; plain text when piped / NO_COLOR
preview cat diagram.svg              # pixels (kitty/sixel/iTerm2/half-block) or text
preview info report.pdf --json       # kind, size, pages, lock state, title, outline
preview text report.pdf --pages 2-4  # terminal-safe text
preview render report.pdf --page 3 --dpi 200 --out page3.png   # never overwrites
preview render report.html --out page1.png                     # 1024x768 CSS px via local browser
```

### Markdown and HTML

- **Default Rich view**: Markdown and HTML open as crisp terminal text with inline SVG/Canvas
  graphics, QuickJS `keydown`/DOM interaction for HTML, and OSC 11 auto dark/light theme selection
  (`Ctrl+T` opens the theme picker, `y` copies raw source, drag-select copies via OSC 52).
- **Markdown is always Rich text**: `.md` files are not converted to PNG in the TUI, `render`,
  `cat --format image|halfblock`, or MCP `render_page`.
- **`cat` styling**: `preview cat` emits terminal-safe ANSI colors for HTML/Markdown on a color
  TTY (stripping raw escape sequences from document content) and plain text (zero ESC bytes) when
  piped or when `NO_COLOR` is set.
- **Interactive HTML (`F6` / `--mode pixel`)**: On terminals supporting Kitty, Sixel, or iTerm2
  graphics (disabled under `--text-ui` or Halfblock), pressing `F6` on an HTML tab streams the live
  page through an installed local Edge, Chrome, Chromium, or Brave over the DevTools pipe (no TCP
  debugging port, isolated temporary profile). Set `PREVIEW_BROWSER` to override the executable
  path (single file path, no arguments).
- **CDP network & local files**:
  - `file://` is always blocked. File-backed HTML is served from a scoped `127.0.0.1` loopback
    server with a random session token, exposing the entry file and same-folder files whose
    extension is on the web-asset allowlist (32 MiB per asset, 128 MiB cumulative; non-asset files
    such as `.env`, `.key`, `.pem`, and `.txt` are rejected). Stdin HTML runs in `about:blank` with
    no local server.
  - TUI (`F6`) and CLI (`render`/`cat`) allow `http(s):` by default so external fonts and scripts
    load. MCP `render_page` runs **offline** (blocking external network, DNS, WebSockets, and
    non-session loopback ports).

### Office documents

- `.docx`/`.docm`, `.xlsx`/`.xlsm` (cached values, no formula engine), and `.pptx`/`.pptm` (slide
  outline plus extracted text and speaker notes) render read-only inside the TUI.
- Press `e` on a file-backed OOXML tab to hand it off to the installed BiteFoundry `docx`, `xlsx`,
  or `pptx` app. (Stdin Office documents and legacy binary `.doc`/`.xls`/`.ppt` files do not offer
  handoff; legacy binary formats display an unsupported message.)
- CLI `cat`, `text`, and `info` keep their existing metadata/informational behavior for Office
  files without extracting document bodies.

### Keys & encrypted PDFs

- Encrypted PDFs: `--password-env VAR` reads the password from an environment variable; the TUI
  prompts for it. Passwords are never taken on the command line.
- PDF keys: `[` `]` page, `g` go to page, `O` outline, `F6` text view, `+`/`-` zoom, `/` search,
  `p` image protocol, `o` open externally, `q` quit.
- Live CDP web keys: `F6` return to Rich view, `Alt+O` open externally, `Ctrl+R` reload, `Ctrl+B`
  toggle files, `Ctrl+O` focus files, `Ctrl+T` theme picker, `Ctrl+W` close tab, `Ctrl+Q` quit;
  other keys, paste, and mouse events go to the page.
- Office keys: `/` search in `.docx`, `[` `]` switch sheets in `.xlsx`, `↑`/`↓` select slides in
  `.pptx`, `e` open externally (file-backed OOXML).
- `--text-ui` forces a text-only UI (for terminals without graphics).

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
| `render_page` | base64 PNG of a PDF page, offline HTML page (1024×768 CSS px), SVG or image (dpi ≤ 300, PNG ≤ 4 MiB) |
| `list_dir` | sorted entries with their detected kind |

## License

MIT, with third-party notices (bundled PDF font/CMap data, MPL-2.0 source links, and
`graiz/KittyBrowser` v0.4.0 MIT notice) in [LICENSE](LICENSE).
