//! The repo's gate, as a program.
//!
//! AGENTS.md documents what has to be green before a change lands. Until this
//! existed, that list was enforced by whoever remembered it: there is no CI on
//! push (`.github/workflows/release.yml` fires on `v*` tags only), so every
//! run of the gate was a voluntary act. Four defects shipped in one session
//! that the documented gate would have caught.
//!
//! Stated once here, so the git hook, an agent hook, and a person at a
//! terminal all run the same thing and cannot drift from each other or from
//! the document.

use std::process::{Command, ExitCode};
use std::time::Instant;

/// One command in a stage, with the reason it is in the gate.
struct Step {
    /// Shown while running and in the summary.
    label: &'static str,
    program: &'static str,
    args: &'static [&'static str],
    /// Environment applied to this step only.
    env: &'static [(&'static str, &'static str)],
}

const fn cargo(label: &'static str, args: &'static [&'static str]) -> Step {
    Step {
        label,
        program: "cargo",
        args,
        env: &[],
    }
}

/// Formatting and lint, then the tests that run in seconds.
///
/// The tier a pre-commit hook and an agent hook run. It is deliberately short:
/// a gate that takes a minute gets bypassed, and a bypassed gate is worse than
/// no gate because it is still believed.
const FAST: &[Step] = &[
    cargo("fmt", &["fmt", "--check"]),
    cargo(
        "clippy",
        &[
            "clippy",
            "--workspace",
            "--all-targets",
            "--",
            "-D",
            "warnings",
        ],
    ),
    cargo("engine tests", &["test", "-p", "pluto-engine"]),
    cargo("cli unit tests", &["test", "-p", "pluto-cli", "--lib"]),
    cargo(
        "tui tests",
        &["test", "-p", "pluto-tui", "--all-features", "--all-targets"],
    ),
];

/// Everything `FAST` runs, plus the suites that need a terminal or a build of
/// every target. The tier to run before a change lands.
const FULL: &[Step] = &[
    cargo("cli all tests", &["test", "-p", "pluto-cli"]),
    cargo(
        "cli targets",
        &["check", "-p", "pluto-cli", "--all-targets"],
    ),
    cargo(
        "tui targets",
        &["check", "-p", "pluto-tui", "--all-targets"],
    ),
];

/// The sweeps that are too slow to run per change. Before merging anything
/// touching layout, the driver, or scrollback planning.
const DEEP: &[Step] = &[Step {
    label: "repaint sweep (1024 cases)",
    program: "cargo",
    args: &["test", "-p", "pluto-cli", "repaint_invariants"],
    env: &[("PROPTEST_CASES", "1024")],
}];

fn main() -> ExitCode {
    let stage = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "fast".to_string());
    let steps: Vec<&Step> = match stage.as_str() {
        "fast" => FAST.iter().collect(),
        "full" => FAST.iter().chain(FULL).collect(),
        "deep" => FAST.iter().chain(FULL).chain(DEEP).collect(),
        "help" | "--help" | "-h" => return usage(),
        other => {
            eprintln!("unknown stage {other:?}");
            return usage();
        }
    };

    let started = Instant::now();
    for step in steps {
        if let Err(failure) = run(step) {
            eprintln!("\n✗ {} failed after {:.1}s", step.label, elapsed(started));
            eprintln!("  {failure}");
            eprintln!("  reproduce: {}", command_line(step));
            return ExitCode::FAILURE;
        }
    }
    // The boundary check is last because it is the cheapest and the least
    // likely to fail; a compile error should not be reported as a layering
    // violation.
    if let Err(failure) = check_framework_boundary() {
        eprintln!("\n✗ framework boundary");
        eprintln!("  {failure}");
        return ExitCode::FAILURE;
    }

    println!("\n✓ {stage} gate green in {:.1}s", elapsed(started));
    ExitCode::SUCCESS
}

fn usage() -> ExitCode {
    eprintln!(
        "\
cargo xtask <stage>

  fast   fmt, clippy, and the test suites that run in seconds  (pre-commit)
  full   fast, plus the terminal suites and every target       (before landing)
  deep   full, plus the 1024-case repaint sweep                (layout changes)

Each stage runs the one before it. See AGENTS.md for why each step is here."
    );
    ExitCode::FAILURE
}

fn run(step: &Step) -> Result<(), String> {
    println!("── {} ─────────────────────────────", step.label);
    let mut command = Command::new(step.program);
    command.args(step.args);
    for (key, value) in step.env {
        command.env(key, value);
    }
    // Inherited stdio: the point of a gate is the failure output, and
    // capturing it only to print it again loses the colours and the ordering.
    match command.status() {
        Ok(status) if status.success() => Ok(()),
        Ok(status) => Err(format!("exited with {status}")),
        Err(error) => Err(format!("could not run {}: {error}", step.program)),
    }
}

/// Pluto application types must not reach the `pluto-tui` framework.
///
/// AGENTS.md carries this as an `rg` invocation to run by hand. It is here
/// because it catches application coupling that compiles and passes every
/// rendering test, so nothing else in the gate will report it.
fn check_framework_boundary() -> Result<(), String> {
    const FORBIDDEN: [&str; 3] = ["Screen", "CommandRegistry", "cement_live_separator"];

    let mut offenders = Vec::new();
    for entry in walk("pluto-tui/src")? {
        let contents = std::fs::read_to_string(&entry)
            .map_err(|error| format!("reading {}: {error}", entry.display()))?;
        for (number, line) in contents.lines().enumerate() {
            if let Some(name) = FORBIDDEN.iter().find(|name| line.contains(**name)) {
                offenders.push(format!("{}:{}: {name}", entry.display(), number + 1));
            }
        }
    }
    if offenders.is_empty() {
        return Ok(());
    }
    Err(format!(
        "Pluto application types reached the framework:\n    {}\n  \
         The framework may not know what a Screen is; move the coupling into pluto-cli.",
        offenders.join("\n    ")
    ))
}

fn walk(root: &str) -> Result<Vec<std::path::PathBuf>, String> {
    let mut files = Vec::new();
    let mut pending = vec![std::path::PathBuf::from(root)];
    while let Some(directory) = pending.pop() {
        let entries = std::fs::read_dir(&directory)
            .map_err(|error| format!("reading {}: {error}", directory.display()))?;
        for entry in entries {
            let path = entry.map_err(|error| error.to_string())?.path();
            if path.is_dir() {
                pending.push(path);
            } else if path.extension().is_some_and(|extension| extension == "rs") {
                files.push(path);
            }
        }
    }
    Ok(files)
}

fn command_line(step: &Step) -> String {
    let prefix = step
        .env
        .iter()
        .map(|(key, value)| format!("{key}={value} "))
        .collect::<String>();
    format!("{prefix}{} {}", step.program, step.args.join(" "))
}

fn elapsed(since: Instant) -> f64 {
    since.elapsed().as_secs_f64()
}

// deliberate fmt break
