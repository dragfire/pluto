mod acp;
mod approval_keys;
mod bootstrap;
mod config;
mod effects;
pub(crate) mod event_loop;
mod headless;
mod interrupt;
pub mod models;
pub(crate) mod onboarding;
pub mod providers;
mod reload;
pub(crate) mod renderer;
mod session;

pub use bootstrap::{run as run_tui, run_with as run_tui_with};

pub async fn run() -> i32 {
    let args = std::env::args().collect::<Vec<_>>();
    if args
        .get(1)
        .is_some_and(|arg| arg == "--version" || arg == "-V")
    {
        println!("pluto {}", env!("CARGO_PKG_VERSION"));
        return 0;
    }
    if args.get(1).is_some_and(|arg| arg == "run") {
        return headless::run(&args[2..]).await;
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
    if args.get(1).is_some_and(|arg| arg == "acp") {
        return match acp::run(&args[2..]).await {
            Ok(()) => 0,
            Err(error) => {
                eprintln!("pluto acp: {error:#}");
                1
            }
        };
    }
    match run_tui().await {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("pluto: {error:#}");
            1
        }
    }
}
