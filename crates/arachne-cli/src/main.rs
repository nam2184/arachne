//! arachne-cli: terminal interface for arachne-agents.
//!
//! Drives Arachne's session + project model from the shell. Shares the
//! desktop app's data directory unless `ARACHNE_CLI_HOME` is set.

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};

mod app;
mod commands;
mod output;

use app::ArachneApp;
use commands::{project, session};
use output::OutputFormat;

#[derive(Debug, Parser)]
#[command(
    name = "arachne",
    version,
    about = "Drive arachne-agents sessions and projects from the terminal.",
    long_about = None,
)]
pub struct Cli {
    /// Override the shared data directory (defaults to the arachne-agents
    /// default; respects `ARACHNE_CLI_HOME` if set).
    #[arg(long, env = "ARACHNE_CLI_HOME", global = true)]
    cli_home: Option<std::path::PathBuf>,

    /// Output format. Defaults to `table` when stdout is a TTY, `json` otherwise.
    #[arg(
        long,
        short = 'o',
        global = true,
        value_enum,
        default_value_t = OutputFormat::Auto
    )]
    output: OutputFormat,

    /// Verbose logging (use `RUST_LOG` for fine control).
    #[arg(long, global = true)]
    verbose: bool,

    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Inspect and drive arachne sessions.
    #[command(subcommand)]
    Session(session::SessionCommand),
    /// Inspect and drive arachne projects.
    #[command(subcommand)]
    Project(project::ProjectCommand),
}

/// Test helper — `Cli::try_parse_from` plus `.command`. Kept public-ish
/// (in-crate) so `#[cfg(test)] mod tests` blocks in `commands/*.rs` can
/// drive the dispatcher without going through `main()`.
pub fn parse_command_from<I, T>(args: I) -> Command
where
    I: IntoIterator<Item = T>,
    T: Into<std::ffi::OsString> + Clone,
{
    Cli::try_parse_from(args).expect("parse cli").command
}

/// Dispatch a `Command` against an `ArachneApp`. Same as `main()` does
/// after parsing; exposed for tests.
pub fn dispatch_command(
    command: Command,
    app: &mut ArachneApp,
    output: OutputFormat,
) -> Result<()> {
    match command {
        Command::Session(cmd) => session::dispatch(cmd, app, output),
        Command::Project(cmd) => project::dispatch(cmd, app, output),
    }
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    init_tracing(cli.verbose);

    let mut app = ArachneApp::bootstrap(cli.cli_home.as_deref())
        .context("failed to bootstrap the arachne CLI app state")?;
    let output = OutputFormat::resolve(cli.output);

    let result = match cli.command {
        Command::Session(cmd) => session::dispatch(cmd, &mut app, output),
        Command::Project(cmd) => project::dispatch(cmd, &mut app, output),
    };

    if let Err(error) = result {
        // Errors are emitted as JSON to stderr when --output json is requested
        // so the parent process can parse them, otherwise as plain text.
        if matches!(output, OutputFormat::Json) {
            let payload = serde_json::json!({
                "error": error.to_string(),
            });
            eprintln!("{payload}");
        } else {
            eprintln!("error: {error:?}");
        }
        std::process::exit(1);
    }
    Ok(())
}

fn init_tracing(verbose: bool) {
    let default_level = if verbose { "debug" } else { "info" };
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new(default_level));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .try_init();
}
