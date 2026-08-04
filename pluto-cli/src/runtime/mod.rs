mod bootstrap;
mod effects;
mod event_loop;
mod headless;
mod renderer;
mod session;

pub use bootstrap::run as run_tui;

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
    match run_tui().await {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("pluto: {error:#}");
            1
        }
    }
}
