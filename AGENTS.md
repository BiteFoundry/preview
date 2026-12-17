# Agent & Contributor Guidelines

Guidelines for humans and coding agents working in `BiteFoundry/preview`.

## Architecture

```text
preview-core  <--  preview-cli (binary `preview`)
```

- `crates/preview-core`: format sniffing, bounded file/stdin reads, PDF (hayro), SVG/raster,
  HTML/Markdown, code/data, Office detection and app handoff. No terminal, async or server code.
- `crates/preview-cli`: CLI subcommands, the TUI (feature `tui`), the stdio MCP server
  (feature `mcp`), HTML page scripts (feature `html-js`) and inline SVG/canvas graphics in the
  HTML view (feature `svg-graphics`). All four features are on by default.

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
```

## Repo hygiene rules

- **Toolchain**: pinned by `rust-toolchain.toml`. Both crates are `#![forbid(unsafe_code)]`.
- **Read-only**: the TUI and MCP server never create or modify files. The only write is
  `preview render --out <new-path>`, which refuses existing paths.
- **Secrets**: no passwords in argv (`--password-env` or the TUI prompt only); never log
  passwords or raw MCP arguments.
- **Features**: `html-js` (`bitefoundry-tui-preview/html-js`) and `svg-graphics`
  (`bitefoundry-tui-preview/html-graphics`) are on by default; keep `bitefoundry-html/serve` off.
  Do not bundle CJK fonts; PDFs fall back to installed ones.
- **Shared crates**: check `BiteFoundry/bitefoundry-kit` before writing a runtime, TUI, media or MCP
  helper.
- **Licenses**: `LICENSE` must contain `THIRD_PARTY_NOTICES.md` verbatim (`sync-version --check`).
- **Workflows**: pin GitHub Actions to 40-character SHAs with version comments and minimal
  `permissions`.
- **Commits**: Conventional Commits. No remote, push, publish or tag without owner approval.
