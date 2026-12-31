mod acp;
mod approval_keys;
mod bootstrap;
mod config;
mod effects;
mod end_signals;
pub(crate) mod event_loop;
mod headless;
pub mod models;
pub(crate) mod onboarding;
pub mod providers;
mod reload;
pub(crate) mod renderer;
mod session;

use std::fmt::Display;
use std::io::Write;

use pluto_engine::mcp::McpRuntimeInput;

pub async fn run() -> i32 {
    let args = std::env::args().collect::<Vec<_>>();
    run_with(&args, McpRuntimeInput::default()).await
}

/// Pluto with these arguments, of which the first is the program. Each session
/// starts these MCP servers for itself. Returns the exit status.
pub async fn run_with(args: &[String], mcp: McpRuntimeInput) -> i32 {
    if args
        .get(1)
        .is_some_and(|arg| arg == "--version" || arg == "-V")
    {
        println!("pluto {}", env!("CARGO_PKG_VERSION"));
        return 0;
    }
    if args.get(1).is_some_and(|arg| arg == "run") {
        return headless::run(&args[2..], mcp).await;
    }
    if args.get(1).is_some_and(|arg| arg == "models") {
        return models::run(&args[2..]).await;
    }
    if args.get(1).is_some_and(|arg| arg == "providers") {
        return providers::run(&args[2..]).await;
    }
    if args.get(1).is_some_and(|arg| arg == "config") {
        return config::run(&args[2..]);
    }
    let (name, outcome) = if args.get(1).is_some_and(|arg| arg == "acp") {
        ("pluto acp", acp::run(&args[2..], mcp).await)
    } else {
        let args = args.iter().skip(1).cloned().collect();
        ("pluto", bootstrap::run(args, mcp).await)
    };
    outcome.unwrap_or_else(|error| {
        report(format_args!("{name}: {error:#}"));
        1
    })
}

/// Writes a line to stderr. `eprintln!` panics if the terminal is gone, which
/// would skip the rest of an orderly end.
fn report(line: impl Display) {
    if let Err(error) = writeln!(std::io::stderr(), "{line}") {
        tracing::debug!(%error, "could not write to stderr");
    }
}
