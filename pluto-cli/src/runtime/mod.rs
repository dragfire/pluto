mod acp;
mod bootstrap;
mod config;
mod effects;
mod event_loop;
mod headless;
pub mod models;
pub(crate) mod onboarding;
pub mod providers;
mod reload;
mod renderer;
mod session;

pub use bootstrap::run as run_tui;

/// `~`-relative rendering of a workspace path, for display only.
///
/// Two checkouts of one project differ in the tail of the path, so shortening
/// the head is what makes a session listing readable without losing what
/// distinguishes its rows. Shared by `--sessions` and the `/resume` picker so
/// one session cannot be labelled two ways depending on where it is shown.
pub(super) fn home_relative(path: &std::path::Path) -> String {
    let Some(home) = std::env::var_os("HOME").map(std::path::PathBuf::from) else {
        return path.display().to_string();
    };
    match path.strip_prefix(&home) {
        Ok(rest) => format!("~/{}", rest.display()),
        Err(_) => path.display().to_string(),
    }
}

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
