//! Cross-cutting output formatting for the arachne CLI.
//!
//! Every command takes an `OutputFormat` (from clap's `value_enum` derive)
//! and `resolve()`s `Auto` to `Table` if stdout is a TTY, `Json` otherwise.

use std::io::IsTerminal;

use clap::ValueEnum;
use serde::Serialize;

/// Output format selected by the user (`--output` / `-o`).
///
/// `Auto` is the clap default and resolves at runtime in `resolve()`.
#[derive(Copy, Clone, Debug, PartialEq, Eq, ValueEnum)]
#[clap(rename_all = "lower")]
pub enum OutputFormat {
    Auto,
    Table,
    Json,
    Text,
}

impl OutputFormat {
    /// Collapse `Auto` to `Table` (TTY) or `Json` (piped).
    pub fn resolve(requested: Self) -> Self {
        match requested {
            OutputFormat::Auto => {
                if std::io::stdout().is_terminal() {
                    OutputFormat::Table
                } else {
                    OutputFormat::Json
                }
            }
            explicit => explicit,
        }
    }
}

/// Render `value` according to the chosen format.
///
/// - `Table` and `Text` write pretty-printed content via `Display` impls
///   provided by the caller (this keeps the formatter dependency-free).
/// - `Json` writes a single JSON object on stdout for piping.
pub fn print<T>(format: OutputFormat, value: &T) -> anyhow::Result<()>
where
    T: Serialize,
{
    match format {
        OutputFormat::Json => {
            let payload = serde_json::to_string_pretty(value)?;
            println!("{payload}");
        }
        // For Table/Text the caller pre-formats via the formatters in
        // commands/*. They hand us a `String` via the `print_str` helper.
        OutputFormat::Table | OutputFormat::Text | OutputFormat::Auto => {}
    }
    Ok(())
}

/// Emit a pre-formatted string line (used by Table/Text renderers).
pub fn print_str(content: &str) {
    print!("{content}");
}

/// Emit a JSON value as a single line (NDJSON-friendly for streaming verbs).
pub fn print_json_line<T: Serialize>(value: &T) -> anyhow::Result<()> {
    let line = serde_json::to_string(value)?;
    println!("{line}");
    Ok(())
}

/// Simple two-column rendering helper for `Table` output. Avoids pulling in
/// `comfy-table` / `tabled` for v1 — they bloat deps for ~5 columns.
pub fn table(headers: &[&str], rows: Vec<Vec<String>>) -> String {
    use std::fmt::Write as _;
    let widths: Vec<usize> = headers
        .iter()
        .enumerate()
        .map(|(idx, header)| {
            rows.iter()
                .map(|row| row.get(idx).map(String::len).unwrap_or(0))
                .chain(std::iter::once(header.len()))
                .max()
                .unwrap_or(0)
        })
        .collect();

    let mut out = String::new();
    let _ = writeln!(
        out,
        "{}",
        headers
            .iter()
            .zip(&widths)
            .map(|(h, w)| format!("{h:<w$.w$}"))
            .collect::<Vec<_>>()
            .join("  ")
    );
    let _ = writeln!(
        out,
        "{}",
        widths
            .iter()
            .map(|w| "-".repeat(*w))
            .collect::<Vec<_>>()
            .join("  ")
    );
    for row in rows {
        let _ = writeln!(
            out,
            "{}",
            row.iter()
                .zip(&widths)
                .map(|(cell, w)| format!("{cell:<w$.w$}"))
                .collect::<Vec<_>>()
                .join("  ")
        );
    }
    out
}
