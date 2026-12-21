# Agent & Contributor Guidelines

Guidelines for humans and coding agents working in `BiteFoundry/preview`.

## Architecture

```text
preview-core  <--  preview-cdp  <--  preview-cli (binary `preview`)
     ^                                    |
     '------------------------------------'
```

- `crates/preview-core`: format sniffing, bounded file/stdin reads, PDF (hayro), SVG/raster,
  HTML/Markdown, code/data, Office detection and app handoff. No terminal, async or server code.
- `crates/preview-cdp`: live HTML pages and HTML page capture in a local headless Edge/Chrome
  over the DevTools pipe (no debugging port), with documents served from a scoped 127.0.0.1
  server. Pipe transport and Windows launch adapted from MIT `graiz/KittyBrowser` v0.4.0. No
  terminal or async code.
- `crates/preview-cli`: CLI subcommands, the TUI (feature `tui`), the stdio MCP server
  (feature `mcp`), HTML page scripts (feature `html-js`), inline SVG/canvas graphics in the
  HTML view (feature `svg-graphics`), the browser-backed HTML view and capture (feature
  `cdp`: TUI `F6`, `render`/`cat`, MCP `render_page` with a native `image` block) and read-only
  Office TUI views and CLI/MCP text extraction (feature `office`). All six features are on by default.

## Local verification (run before committing)

```sh
cargo fmt --all -- --check
cargo check --workspace --all-targets --locked
cargo check --workspace --no-default-features --all-targets --locked
cargo clippy --workspace --all-targets -- -D warnings
cargo clippy --workspace --no-default-features --all-targets -- -D warnings
cargo nextest run --workspace --locked && cargo test --doc --workspace --locked
cargo test --workspace --no-default-features --locked
cargo doc --workspace --no-deps --locked
cargo deny check
cargo machete --with-metadata
node scripts/sync-version.mjs --check
```

Dependency boundaries (expect no output):

```sh
cargo tree -p preview-core --prefix none | grep -E '^(crossterm|ratatui|tokio|rusqlite|axum|rquickjs|onig) '
cargo tree -p preview-cli --no-default-features --prefix none | grep -E '^(ratatui|tokio|bitefoundry-mcp|bitefoundry-tui-preview|bitefoundry-theme|bitefoundry-tui-chrome|bitefoundry-tui-mouse|open|reqwest) '
cargo tree -p preview-cdp --prefix none | grep -E '^(tokio|ratatui|crossterm) '
```

Live browser check (needs Edge or Chrome, or `PREVIEW_BROWSER`):

```sh
cargo test -p preview-cdp --test live_cdp -- --ignored --nocapture
```

## Repo hygiene rules

- **Toolchain**: pinned by `rust-toolchain.toml`. `preview-core` and `preview-cli` are
  `#![forbid(unsafe_code)]`. `preview-cdp` is `#![deny(unsafe_code)]` with `unsafe` only in
  `spawn_unix.rs`/`spawn_windows.rs` (pipe handles, process group / Job Object), and never
  depends on `tokio`.
- **Read-only**: the TUI and MCP server never create or modify files. The only write is
  `preview render --out <new-path>`, which refuses existing paths. In CDP mode the browser runs
  with an isolated temporary profile that is removed when it closes.
- **Browser network**: TUI and CLI HTML may load public and local resources; MCP `render_page`
  is offline (only the document's folder through the scoped server; no `file://`, no network).
- **Secrets**: use `--password-env VAR` for encrypted PDFs in both the CLI and TUI. Keep passwords
  out of argv and never log passwords or raw MCP arguments.
- **Features**: `html-js` (`bitefoundry-tui-preview/html-js`), `svg-graphics`
  (`bitefoundry-tui-preview/html-graphics`), `cdp` (`preview-cdp`) and `office`
  (`bitefoundry-{docx,xlsx,pptx}` with `tui` only) are on by default; keep
  `bitefoundry-html/serve` and the OOXML `calc` feature (`ironcalc`) off.
  Do not bundle CJK fonts; PDFs fall back to installed ones.
- **Shared crates**: check `BiteFoundry/bitefoundry-kit` before writing a runtime, TUI, media or MCP
  helper.
- **Licenses**: Keep `LICENSE` as the MIT text. Ship `THIRD_PARTY_NOTICES.md` alongside it in
  release archives and npm packages. `sync-version --check` verifies the notices and npm file lists.
- **Workflows**: pin GitHub Actions to 40-character SHAs with version comments and minimal
  `permissions`.
- **Commits**: Conventional Commits. No remote, push, publish or tag without owner approval.
