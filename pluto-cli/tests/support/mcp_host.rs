//! Pluto with MCP servers, in a process of its own.
//!
//! A test binary that includes this file runs itself, and there the public
//! entry point of Pluto. So a test can tell the status that Pluto returned from
//! the end by force, which exits with the same one. The binary also needs
//! `mcp_fixture` and `support` in its root.

use std::path::Path;

use pluto_cli::runtime::run_with;

use crate::mcp_fixture::{FixtureProcess, McpFixture};
use crate::support::IsolatedHome;

/// Make the test binary run [`host`] and nothing else.
pub const HOST_ARGS: [&str; 4] = ["mcp_host::host", "--exact", "--ignored", "--nocapture"];
/// For a host that is never prompted.
pub const NO_MODEL: &str = "http://127.0.0.1:9/v1";

/// The signals that end a host.
pub const SIGNALS: [i32; 3] = [libc::SIGHUP, libc::SIGINT, libc::SIGTERM];
/// Such a server ends only once it is killed.
pub const STUBBORN: &str = "grandchild ignore-eof ignore-term";
pub const LONG_STARTUP: &str = "startup_timeout_secs = 300";

/// The process under test, with the arguments from its home.
#[test]
#[ignore = "the other tests run it as a process"]
fn host() {
    let home = std::path::PathBuf::from(std::env::var_os("HOME").unwrap());
    let read = |name| std::fs::read_to_string(home.join(name)).unwrap();
    let args = read("args");
    let args: Vec<_> = ["pluto"]
        .into_iter()
        .chain(args.lines())
        .map(String::from)
        .collect();
    std::fs::write(home.join("pid"), std::process::id().to_string()).unwrap();
    let tokio = tokio::runtime::Runtime::new().unwrap();
    let code = tokio.block_on(run_with(&args));
    std::fs::write(home.join("code"), code.to_string()).unwrap();
    std::process::exit(code);
}

/// A home whose configuration asks for the most detailed log.
pub fn home_with_full_log(model_url: &str) -> IsolatedHome {
    let home = IsolatedHome::openai(model_url);
    let config = std::fs::read_to_string(home.path().join(".pluto/config.toml")).unwrap();
    home.with_home_file(
        ".pluto/config.toml",
        &format!("log_level = \"trace\"\n{config}"),
    )
}

/// All log files below the directory.
pub fn logs(directory: &Path) -> String {
    let mut text = String::new();
    for entry in std::fs::read_dir(directory).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            text.push_str(&logs(&path));
        } else if path.extension().is_some_and(|extension| extension == "log") {
            text.push_str(&std::fs::read_to_string(path).unwrap());
        }
    }
    text
}

/// Adds the servers to `config.toml`. `args` has one argument in each line.
pub fn configure(home: &IsolatedHome, servers: &str, args: &str) {
    let path = home.path().join(".pluto/config.toml");
    let config = std::fs::read_to_string(&path).unwrap();
    std::fs::write(&path, format!("{config}\n{servers}")).unwrap();
    std::fs::write(home.path().join("args"), args).unwrap();
}

/// The arguments for a prompt in the working directory. All files are in the
/// home.
pub fn run_args(home: &IsolatedHome) -> String {
    let home = home.path();
    std::fs::write(home.join("prompt.md"), "finish").unwrap();
    let home = home.display();
    format!(
        "run\n--workspace\n.\n--prompt-file\n{home}/prompt.md\n\
         --state-dir\n{home}/state\n--events\n{home}/events.jsonl"
    )
}

/// What `pluto run` recorded last has to be that it ended like this.
pub fn assert_terminal_status(home: &IsolatedHome, expected: &str) {
    let events = std::fs::read_to_string(home.path().join("events.jsonl")).unwrap();
    let last = events.lines().last().unwrap();
    let last: serde_json::Value = serde_json::from_str(last).unwrap();
    assert_eq!(last["kind"], "terminal", "{last}");
    assert_eq!(last["status"], expected, "{last}");
}

/// The status that Pluto wanted to end with. `None` if it was killed, or has
/// created the file but not yet written to it.
pub fn returned_code(home: &Path) -> Option<i32> {
    let code = std::fs::read_to_string(home.join("code")).ok()?;
    (!code.is_empty()).then(|| code.parse().unwrap())
}

/// Fails if the host has ended.
pub fn send(home: &Path, signal: i32) -> std::io::Result<()> {
    let pid = std::fs::read_to_string(home.join("pid")).unwrap();
    // SAFETY: `kill` touches no memory.
    match unsafe { libc::kill(pid.parse().unwrap(), signal) } {
        0 => Ok(()),
        _ => Err(std::io::Error::last_os_error()),
    }
}

/// The server `a` and its background process.
pub fn both(fixture: &McpFixture) -> [FixtureProcess; 2] {
    ["a.server", "a.grandchild"].map(|role| fixture.wait_for(role, 1).remove(0))
}

/// Runs the check for all signals at once.
pub fn for_each_signal(check: impl Fn(i32) + Sync) {
    std::thread::scope(|scope| {
        for signal in SIGNALS {
            let check = &check;
            scope.spawn(move || check(signal));
        }
    });
}
