//! `pluto config` — inspect the configuration file itself.
//!
//! Only `default` exists today: it prints the annotated template that a first
//! run writes to `~/.pluto/config.toml`, so an existing install can adopt the
//! documented version without deleting its live config and merging by hand.

use crate::config::DEFAULT_CONFIG;

pub fn run(args: &[String]) -> i32 {
    let result = match args.first().map(String::as_str) {
        Some("default") => {
            print!("{DEFAULT_CONFIG}");
            Ok(())
        }
        Some(other) => Err(anyhow::anyhow!(
            "unknown config subcommand {other:?}; expected `default`"
        )),
        None => Err(anyhow::anyhow!("usage: pluto config default")),
    };
    match result {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("pluto: {error:#}");
            1
        }
    }
}
