# preview

Preview PDF, HTML, Markdown, Office (`.docx`/`.xlsx`/`.pptx`), SVG, images, code and data in the
terminal: tabs, hot reload, stdin pipes, and a read-only MCP server for AI agents (no TCP debugging port for CDP).

[![BiteFoundry/preview MCP server](https://glama.ai/mcp/servers/BiteFoundry/preview/badges/score.svg)](https://glama.ai/mcp/servers/BiteFoundry/preview)

![preview live CDP HTML slide deck in Windows Terminal](https://bitefoundry.dev/assets/demos/preview-cdp-dark.webp)

## Install

```sh
npm install -g @bitefoundry/preview
# or Homebrew: brew install bitefoundry/tap/preview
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
preview cat diagram.svg --protocol kitty --width 80
preview info report.pdf --json       # kind, size, pages, lock state, title, outline
preview text report.pdf --pages 2-4  # terminal-safe text
preview text slides.pptx --json      # slide text and speaker notes
preview render report.pdf --page 3 --dpi 200 --out page3.png   # never overwrites
preview render report.html --out page1.png                     # 1024x768 CSS px via local browser
```

An explicit `cat --protocol` overrides environment detection for image output. Kitty keeps
the native size by default. Set `--width`, `--height` or both in terminal cells to fit the
image proportionally. For `info --json` and `text --json`, runtime errors produce one JSON
object on stderr and exit 1. Argument errors exit 2.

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
- `cat` replaces inline graphics with a single description. `text`, MCP `read_text` and
  `search_file` use visible document text without terminal borders or wrapping.

### Office documents

- `.docx`/`.docm`, `.xlsx`/`.xlsm` (cached values, no formula engine), and `.pptx`/`.pptm` (slide
  outline plus extracted text and speaker notes) render read-only inside the TUI.
- Press `e` on a file-backed OOXML tab to hand it off to the installed BiteFoundry `docx`, `xlsx`,
  or `pptx` app. (Stdin Office documents and legacy binary `.doc`/`.xls`/`.ppt` files do not offer
  handoff; legacy binary formats display an unsupported message.)
- `preview text`, MCP `read_text` and `search_file` extract Word paragraphs and tables,
  cached spreadsheet cells in row order, and slide text with notes. `cat` shows a summary.
  `info --json` and MCP `inspect_file` report `kind: "office"`, the format and any parse error.
  Builds without the `office` feature still identify formats by filename and container.

### Keys & encrypted PDFs

- For encrypted PDFs, use `--password-env VAR` with the CLI or TUI. Set the password in the
  named environment variable before starting preview.
- Select a tab with `Alt+1..9`. Switch tabs with `Alt+←/→`, `Ctrl+PageUp/PageDown` or `Ctrl+Tab`.
  `Ctrl+W` closes the active tab. `Esc` cancels the current action.
- Outside live web pages and text input, `x` closes a tab and `q` quits with confirmation
  when two or more tabs are open. `Ctrl+Q` quits immediately. Press `/` to search Markdown
  or HTML in Rich view.
- PDF keys: `[` `]` page, `g` go to page, `O` outline, `F6` text view, `+`/`-` zoom, `/` search,
  `p` image protocol, `o` open externally.
- Live CDP web keys: `F6` return to Rich view, `Alt+O` open externally, `Ctrl+R` reload, `Ctrl+B`
  toggle files, `Ctrl+O` focus files, `Ctrl+T` theme picker. Tab shortcuts still work.
  The page receives typing (including `q` and `x`), paste and mouse events.
- Office keys: `/` search in `.docx`, `[` `]` switch sheets in `.xlsx`, `↑`/`↓` select slides in
  `.pptx`, `e` open externally (file-backed OOXML).
- `--text-ui` forces a text-only UI (for terminals without graphics).

### Security & Privacy

- Preview sends no telemetry. The TUI and MCP server leave user files unchanged. Only
  `preview render --out NEW.png` writes an output file and it refuses existing paths.
- Browser-backed HTML in the TUI (`F6`) and CLI (`render`/`cat`) allows `http(s):` by default.
  MCP `render_page` runs offline, blocking external network access, DNS, WebSockets and
  non-session loopback ports. The browser uses an isolated `preview-cdp-profile-*` directory
  under the system temporary directory and removes it on close.
- The browser blocks `file://`. A token-protected `127.0.0.1` server serves the entry file
  and allowed same-folder web assets (32 MiB per asset, **128 MiB per document load**,
  reset on reload). Files such as `.env`, `.key`, `.pem` and `.txt` are excluded as assets.
  Stdin HTML uses `about:blank` without a local server.
- On a color TTY, `cat` can query the terminal background with OSC 11 for HTML and Markdown.
  Pressing `e` on a file-backed OOXML tab looks up `docx`, `xlsx` or `pptx` on `PATH` and
  passes the file to that app. Windows also checks the npm global directory.

## MCP

```json
{ "mcpServers": { "preview": { "command": "preview", "args": ["mcp", "--root", "/path/to/docs"] } } }
```

Read-only tools, confined to `--root` (default: the current directory; `..`, links and device
names are refused):

| Tool | Returns |
| --- | --- |
| `inspect_file` | kind, size, Office format/errors, pages, lock state, PDF metadata, outline (paged by `outline_offset`) |
| `read_text` | text including Office bodies, paged by `offset`/`max_chars` (characters) |
| `search_file` | matching lines, with page numbers for PDFs |
| `render_page` | PNG in a native MCP `image` content block for a PDF page, offline HTML page (1024×768 CSS px), SVG or image (dpi ≤ 300, PNG ≤ 4 MiB) |
| `list_dir` | sorted entries with their detected kind |

The first content block contains the same JSON as `structuredContent`. For `render_page`
this is the MIME type, width and height. Only the second block contains the base64 PNG.
When a page is truncated, use the returned `next_offset` or `next_outline_offset` to continue.

## License

[MIT](https://github.com/BiteFoundry/preview/blob/main/LICENSE). Release archives and npm packages ship
[THIRD_PARTY_NOTICES.md](https://github.com/BiteFoundry/preview/blob/main/THIRD_PARTY_NOTICES.md)
alongside `LICENSE`. It covers bundled PDF font/CMap data, MPL-2.0 source links, and the
`graiz/KittyBrowser` v0.4.0 MIT notice.
