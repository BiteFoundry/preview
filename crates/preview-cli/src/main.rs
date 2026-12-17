//! `preview`: terminal previewer for PDF, HTML, Markdown, SVG, images, code and data.
//!
//! Exit codes: 0 success, 2 usage error, 1 any other failure.

#![forbid(unsafe_code)]

mod cli;
mod output;
#[cfg(feature = "tui")]
mod tui;

use clap::Parser;

fn main() -> anyhow::Result<()> {
    let cli = cli::Cli::parse();
    match cli.command {
        Some(cli::Command::Cat(args)) => output::cat(&args),
        Some(cli::Command::Info(args)) => output::info(&args),
        Some(cli::Command::Text(args)) => output::text(&args),
        Some(cli::Command::Render(args)) => output::render(&args),
        #[cfg(feature = "tui")]
        None => tui::run(cli.tui),
        #[cfg(not(feature = "tui"))]
        None => anyhow::bail!("this build has no TUI; use a subcommand (see --help)"),
    }
}
