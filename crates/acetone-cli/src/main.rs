//! The acetone CLI (spec §7) — a thin client over the library crates.

#![forbid(unsafe_code)]

mod author;
mod cli;
mod commands;
mod documents;
mod export;
mod failure;
mod import;
mod json;
mod manifest;
mod output;
mod query;
#[cfg(test)]
mod reference;
mod report;
mod serve;
mod value;

use clap::Parser;

fn main() {
    let cli = cli::Cli::parse();
    let json = cli.command.json();
    if let Err(err) = commands::run(&cli.repo, cli.graph.as_deref(), cli.command) {
        // The Display chain (`{:#}`), never Debug: acetone-graph's errors
        // are already the friendly, typed messages a user should see.
        eprintln!("error: {err:#}");
        if let Some(document) = failure::document(&err).filter(|_| json) {
            // Not `emit_json`, which exits 0 if no one reads stdout: the
            // exit code still says that the command failed.
            use std::io::Write;
            let _ = writeln!(std::io::stdout(), "{}", crate::json::pretty(&document));
        }
        std::process::exit(failure::exit(&err) as i32);
    }
}
