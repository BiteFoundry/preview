//! Command-line interface.

use std::path::PathBuf;

use clap::{Args, Parser, Subcommand, ValueEnum};
use preview_core::io::DEFAULT_MAX_BYTES;
use preview_core::{DEFAULT_DPI, FileKind};

/// Preview PDF, HTML, Markdown, SVG, images, code and data in the terminal.
#[derive(Debug, Parser)]
#[command(name = "preview", version)]
#[cfg_attr(feature = "tui", command(args_conflicts_with_subcommands = true))]
#[cfg_attr(
    not(feature = "tui"),
    command(subcommand_required = true, arg_required_else_help = true)
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Option<Command>,
    #[cfg(feature = "tui")]
    #[command(flatten)]
    pub tui: TuiArgs,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Print a file: pixels for PDF/SVG/images, text for everything else
    #[cfg_attr(
        feature = "cdp",
        doc = "\n\n--format image/halfblock captures an HTML page (1024x768 CSS px) in local Edge/Chrome."
    )]
    Cat(CatArgs),
    /// Show kind, size, page count and lock state
    Info(InfoArgs),
    /// Extract terminal-safe text
    Text(TextArgs),
    #[cfg_attr(
        feature = "cdp",
        doc = "Rasterize a PDF page, SVG, image or HTML page (1024x768 CSS px, local Edge/Chrome) to PNG"
    )]
    #[cfg_attr(
        not(feature = "cdp"),
        doc = "Rasterize a PDF page, SVG or image to PNG"
    )]
    Render(RenderArgs),
    /// Serve read-only document tools to AI agents over MCP stdio
    Mcp {
        /// Directory the tools may read (default: the current directory)
        #[arg(long, value_name = "DIR")]
        root: Option<PathBuf>,
    },
}

/// Input options shared by every command.
#[derive(Debug, Clone, Args)]
pub struct SourceOpts {
    /// Treat the input as this kind instead of sniffing it
    #[arg(long = "as", value_name = "KIND")]
    pub kind: Option<FileKind>,
    /// Display name; also the format hint for stdin
    #[arg(long)]
    pub name: Option<String>,
    /// Read the PDF password from this environment variable
    #[arg(long, value_name = "VAR")]
    pub password_env: Option<String>,
    /// Largest input to read, in bytes
    #[arg(long, value_name = "N", default_value_t = DEFAULT_MAX_BYTES)]
    pub max_bytes: u64,
}

#[derive(Debug, Args)]
pub struct Input {
    /// File to read, or - for stdin
    #[arg(value_name = "FILE|-")]
    pub file: PathBuf,
    #[command(flatten)]
    pub source: SourceOpts,
}

#[derive(Debug, Args)]
pub struct CatArgs {
    #[command(flatten)]
    pub input: Input,
    #[cfg_attr(
        feature = "cdp",
        doc = "1-based PDF page, or 1024x768 CSS-pixel HTML page"
    )]
    #[cfg_attr(not(feature = "cdp"), doc = "1-based PDF page")]
    #[arg(long, default_value_t = 1, value_parser = clap::value_parser!(u32).range(1..))]
    pub page: u32,
    #[arg(long, default_value_t = DEFAULT_DPI)]
    pub dpi: f32,
    /// Output width in cells (terminal width or 80, unbounded for Kitty)
    #[arg(long)]
    pub width: Option<u16>,
    /// Output height in cells (terminal height or 24, unbounded for Kitty)
    #[arg(long)]
    pub height: Option<u16>,
    /// Image protocol (explicit selection overrides environment detection)
    #[arg(long, value_enum, default_value_t = Protocol::Auto)]
    pub protocol: Protocol,
    #[arg(long, value_enum, default_value_t = CatFormat::Auto)]
    pub format: CatFormat,
}

#[derive(Debug, Args)]
pub struct InfoArgs {
    #[command(flatten)]
    pub input: Input,
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct TextArgs {
    #[command(flatten)]
    pub input: Input,
    /// 1-based PDF page or inclusive range, e.g. 3 or 1-5
    #[arg(long, value_name = "N|A-B", value_parser = parse_pages)]
    pub pages: Option<PageRange>,
    #[arg(long, default_value_t = 64_000)]
    pub max_chars: usize,
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct RenderArgs {
    #[command(flatten)]
    pub input: Input,
    #[cfg_attr(
        feature = "cdp",
        doc = "1-based PDF page, or 1024x768 CSS-pixel HTML page"
    )]
    #[cfg_attr(not(feature = "cdp"), doc = "1-based PDF page")]
    #[arg(long, default_value_t = 1, value_parser = clap::value_parser!(u32).range(1..))]
    pub page: u32,
    #[arg(long, default_value_t = DEFAULT_DPI)]
    pub dpi: f32,
    /// Write the PNG to this new file instead of stdout (never overwrites)
    #[arg(long, value_name = "NEW.png")]
    pub out: Option<PathBuf>,
}

/// Interactive viewer options (the default action).
#[cfg(feature = "tui")]
#[derive(Debug, Args)]
pub struct TuiArgs {
    /// Files or directories to open (default: stdin when piped, else the current directory)
    #[arg(value_name = "PATHS")]
    pub paths: Vec<PathBuf>,
    #[command(flatten)]
    pub source: SourceOpts,
    #[arg(long, value_enum, default_value_t = Mode::Auto)]
    pub mode: Mode,
    #[arg(long, value_enum, default_value_t = Protocol::Auto)]
    pub protocol: Protocol,
    /// Text-only UI (same as --mode text)
    #[arg(long)]
    pub text_ui: bool,
    /// 1-based PDF page to open
    #[arg(long, default_value_t = 1, value_parser = clap::value_parser!(u32).range(1..))]
    pub page: u32,
    #[arg(long, default_value_t = DEFAULT_DPI)]
    pub dpi: f32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Protocol {
    Auto,
    Kitty,
    Sixel,
    Iterm2,
    Halfblock,
}

impl Protocol {
    pub fn preference(self) -> bitefoundry_media::ImageProtocolPreference {
        use bitefoundry_media::ImageProtocolPreference as P;
        match self {
            Self::Auto => P::Auto,
            Self::Kitty => P::Kitty,
            Self::Sixel => P::Sixel,
            Self::Iterm2 => P::Iterm2,
            Self::Halfblock => P::Halfblock,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum CatFormat {
    Auto,
    Text,
    Halfblock,
    HalfblockJson,
    Image,
}

#[cfg(feature = "tui")]
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Mode {
    Auto,
    Pixel,
    Text,
}

/// 0-based inclusive page range.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PageRange {
    pub first: usize,
    pub last: usize,
}

pub(crate) fn parse_pages(s: &str) -> Result<PageRange, String> {
    let page = |p: &str| match p.trim().parse::<usize>() {
        Ok(n) if n >= 1 => Ok(n - 1),
        _ => Err(format!("'{p}' is not a page number (pages start at 1)")),
    };
    let (first, last) = match s.split_once('-') {
        Some((a, b)) => (page(a)?, page(b)?),
        None => (page(s)?, page(s)?),
    };
    if first > last {
        return Err(format!("page range '{s}' is reversed"));
    }
    Ok(PageRange { first, last })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_ranges_are_one_based_and_ordered() {
        assert_eq!(parse_pages("1-5"), Ok(PageRange { first: 0, last: 4 }));
        assert_eq!(parse_pages("3"), Ok(PageRange { first: 2, last: 2 }));
        assert!(parse_pages("0").is_err());
        assert!(parse_pages("5-2").is_err());
        assert!(parse_pages("x").is_err());
    }

    #[test]
    fn page_zero_is_a_usage_error() {
        let err = Cli::try_parse_from(["preview", "render", "a.pdf", "--page", "0"]).unwrap_err();
        assert_eq!(err.exit_code(), 2);
        let err = Cli::try_parse_from(["preview", "info", "a.pdf", "--password", "x"]).unwrap_err();
        assert_eq!(err.exit_code(), 2);
    }
}
