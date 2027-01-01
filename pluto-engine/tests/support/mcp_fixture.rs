//! Real MCP servers for tests, run from `fixtures/mcp_server.sh`, and whether
//! their processes are alive.
//!
//! The tests of each crate that starts servers include this file with
//! `#[path]`. It has to be a `pub mod` of the crate root there, because none of
//! them uses all of it.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use pluto_engine::config::EngineConfig;
use pluto_engine::mcp::McpRuntimeInput;

const SCRIPT: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../pluto-engine/tests/fixtures/mcp_server.sh"
);

/// Where the servers of one test report. Dropping it kills what is left of
/// them, so that a failed test leaves no process.
#[derive(Debug)]
pub struct McpFixture {
    reports: tempfile::TempDir,
}

/// A process that a server reported.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FixtureProcess {
    pid: i32,
    /// Another process with the same id has another one.
    started: String,
}

impl Default for McpFixture {
    fn default() -> Self {
        let reports = tempfile::tempdir().expect("a directory for the reports");
        Self { reports }
    }
}

impl McpFixture {
    pub fn new() -> Self {
        Self::default()
    }

    /// An entry for `config.toml`. The script describes the behaviors; `extra`
    /// is more lines of the entry.
    pub fn entry(&self, name: &str, behaviors: &str, extra: &str) -> String {
        self.entry_with_command("/bin/sh", name, behaviors, extra)
    }

    /// `command` has to be a shell.
    pub fn entry_with_command(
        &self,
        command: &str,
        name: &str,
        behaviors: &str,
        extra: &str,
    ) -> String {
        let reports = self.reports.path().display();
        format!(
            "[mcp.servers.{name}]\ntransport = \"stdio\"\ncommand = \"{command}\"\n\
             args = [\"{SCRIPT}\", \"{reports}\", \"{name}\", \"{behaviors}\"]\n{extra}\n"
        )
    }

    pub fn project_stdio_entry(&self, name: &str, behaviors: &str) -> serde_json::Value {
        serde_json::json!({
            "command": "/bin/sh",
            "args": [
                SCRIPT,
                self.reports.path().display().to_string(),
                name,
                behaviors,
            ]
        })
    }

    pub fn client_stdio_server(&self, name: &str, behaviors: &str) -> serde_json::Value {
        serde_json::json!({
            "name": name,
            "command": "/bin/sh",
            "args": self.client_stdio_args(name, behaviors),
            "env": [],
        })
    }

    pub fn client_stdio_args(&self, name: &str, behaviors: &str) -> Vec<String> {
        vec![
            SCRIPT.to_string(),
            self.reports.path().display().to_string(),
            name.to_string(),
            behaviors.to_string(),
        ]
    }

    fn path(&self, report: &str) -> PathBuf {
        self.reports.path().join(report)
    }

    pub fn report(&self, report: &str) -> Option<String> {
        std::fs::read_to_string(self.path(report)).ok()
    }

    /// Replaces the tools of a server that has not started yet.
    pub fn offer(&self, name: &str, tools: &serde_json::Value) {
        let path = self.path(&format!("{name}.tools.json"));
        std::fs::write(path, tools.to_string()).expect("write the tools");
    }

    /// Replaces what a server answers to a call: `member` is `result` or
    /// `error`.
    pub fn answer(&self, name: &str, member: &str, value: &serde_json::Value) {
        let path = self.path(&format!("{name}.answer.json"));
        std::fs::write(path, format!("\"{member}\":{value}")).expect("write the answer");
    }

    /// The lines that a server got for its calls, as it got them.
    pub fn raw_calls(&self, name: &str) -> Vec<String> {
        let calls = self.report(&format!("{name}.calls")).unwrap_or_default();
        calls.lines().map(str::to_string).collect()
    }

    /// The tool and the arguments of every call that a server got.
    pub fn calls(&self, name: &str) -> Vec<(String, serde_json::Value)> {
        let parse = |line: String| {
            let mut call: serde_json::Value = serde_json::from_str(&line).expect("a request");
            let params = &mut call["params"];
            let arguments = params["arguments"].take();
            let tool = params["name"].as_str().expect("the name of a tool");
            (tool.to_string(), arguments)
        };
        self.raw_calls(name).into_iter().map(parse).collect()
    }

    /// Lets a server with the behavior `wait` answer.
    pub fn release(&self, name: &str) {
        std::fs::write(self.path(&format!("{name}.go")), "").expect("release a server");
    }

    /// The processes with this role, in any order: `NAME.server`,
    /// `NAME.grandchild`, or `NAME.ended` for the servers that saw their input
    /// closed and so were not simply killed.
    pub fn processes(&self, role: &str) -> Vec<FixtureProcess> {
        let role = format!("{role}.");
        self.report_files()
            .filter(|path| {
                let name = path.file_name().and_then(|name| name.to_str());
                name.is_some_and(|name| name.starts_with(&role))
            })
            .map(|path| {
                let report = std::fs::read_to_string(path).expect("read a report");
                let (pid, started) = report.split_once(' ').expect("an id and a time");
                FixtureProcess {
                    pid: pid.parse().expect("a process id"),
                    started: words(started),
                }
            })
            .collect()
    }

    fn report_files(&self) -> impl Iterator<Item = PathBuf> {
        let entries = std::fs::read_dir(self.reports.path()).expect("list the reports");
        entries.map(|entry| entry.expect("a report").path())
    }

    /// Blocks until that many processes have this role, and returns them.
    pub fn wait_for(&self, role: &str, count: usize) -> Vec<FixtureProcess> {
        until(&format!("{count} of {role}"), || {
            let processes = self.processes(role);
            (processes.len() == count).then_some(processes)
        })
    }

    /// Blocks until a server has reported this.
    pub fn wait_for_report(&self, report: &str) -> String {
        until(report, || self.report(report))
    }

    fn all_processes(&self) -> Vec<FixtureProcess> {
        let names: std::collections::BTreeSet<_> = self
            .report_files()
            .filter_map(|path| {
                let name = path.file_name()?.to_str()?;
                let (role, pid) = name.rsplit_once('.')?;
                pid.parse::<i32>().ok()?;
                (!role.starts_with('.')).then(|| role.to_string())
            })
            .collect();
        names.iter().flat_map(|role| self.processes(role)).collect()
    }
}

impl Drop for McpFixture {
    fn drop(&mut self) {
        for process in self.all_processes() {
            if process.is_alive() {
                process.signal("KILL");
            }
        }
    }
}

impl FixtureProcess {
    /// Also false if it has ended and is only waiting to be reaped, or if its
    /// id now belongs to another process.
    pub fn is_alive(&self) -> bool {
        let output = Command::new("ps")
            .args(["-o", "stat=", "-o", "lstart=", "-p", &self.pid.to_string()])
            .env("LC_ALL", "C")
            .env("TZ", "UTC")
            .output()
            .expect("run ps");
        let line = words(&String::from_utf8_lossy(&output.stdout));
        line.split_once(' ')
            .is_some_and(|(state, started)| !state.starts_with('Z') && started == self.started)
    }

    /// Blocks until it has ended.
    pub fn wait_for_end(&self) {
        until(&format!("the end of {self:?}"), || {
            (!self.is_alive()).then_some(())
        });
    }

    pub fn signal(&self, name: &str) {
        assert!(self.pid > 1, "{self:?} is no process of a test");
        let status = Command::new("kill")
            .args([&format!("-{name}"), &self.pid.to_string()])
            .status();
        assert!(status.is_ok(), "run kill: {status:?}");
    }
}

/// What a host passes on for these entries of `config.toml`.
pub fn runtime_input(entries: &str) -> McpRuntimeInput {
    let directory = tempfile::tempdir().expect("a directory for the entries");
    let path = directory.path().join("config.toml");
    std::fs::write(&path, entries).expect("write the entries");
    McpRuntimeInput::from(&EngineConfig::load(&path).expect("load the entries").mcp)
}

/// Blocks until `check` has a result.
pub fn until<T>(what: &str, mut check: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if let Some(found) = check() {
            return found;
        }
        assert!(Instant::now() < deadline, "timed out: {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// A link to the shell, to be started by a path inside `directory`.
#[cfg(unix)]
pub fn link_shell(directory: &Path, name: &str) {
    std::os::unix::fs::symlink("/bin/sh", directory.join(name)).expect("link the shell");
}

fn words(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}
