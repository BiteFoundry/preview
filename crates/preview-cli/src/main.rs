//! `preview`: terminal previewer for PDF, HTML, Markdown, SVG, images, code and data.
//!
//! Exit codes: 0 success, 2 usage error, 1 any other failure.

#![forbid(unsafe_code)]

mod cli;
#[cfg(feature = "mcp")]
mod mcp;
#[cfg(feature = "office")]
mod office_text;
mod output;
#[cfg(feature = "tui")]
mod tui;

use std::path::PathBuf;
use std::process::ExitCode;

use clap::Parser;

fn main() -> ExitCode {
    let cli = cli::Cli::parse();
    let json = match &cli.command {
        Some(cli::Command::Info(args)) => args.json,
        Some(cli::Command::Text(args)) => args.json,
        _ => false,
    };
    let result = match cli.command {
        Some(cli::Command::Cat(args)) => output::cat(&args),
        Some(cli::Command::Info(args)) => output::info(&args),
        Some(cli::Command::Text(args)) => output::text(&args),
        Some(cli::Command::Render(args)) => output::render(&args),
        Some(cli::Command::Mcp { root }) => serve_mcp(root),
        #[cfg(feature = "tui")]
        None => tui::run(cli.tui),
        #[cfg(not(feature = "tui"))]
        None => Err(anyhow::anyhow!(
            "this build has no TUI; use a subcommand (see --help)"
        )),
    };
    if let Err(err) = result {
        if json {
            eprintln!(
                "{}",
                serde_json::json!({"ok": false, "error": format!("{err:#}")})
            );
        } else {
            eprintln!("Error: {err:#}");
        }
        return ExitCode::from(1);
    }
    ExitCode::SUCCESS
}

#[cfg(feature = "mcp")]
fn serve_mcp(root: Option<PathBuf>) -> anyhow::Result<()> {
    bitefoundry_runtime::cli::run_with_adaptive_runtime(false, move || mcp::serve(root))
}

#[cfg(not(feature = "mcp"))]
fn serve_mcp(_root: Option<PathBuf>) -> anyhow::Result<()> {
    anyhow::bail!("this build has no MCP server; install the default build of preview")
}
