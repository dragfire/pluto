//! The repo's gate, as a program.
//!
//! This program defines what has to be green before a change lands, so that
//! enforcing it does not depend on anyone remembering the list. CI and local
//! hooks invoke it, so their definitions cannot drift.
//!
//! Stated once here, so the git hook, an agent hook, and a person at a
//! terminal all run the same thing and cannot drift from each other or from
//! the document.

use std::process::{Command, ExitCode};
use std::time::Instant;

mod terminal_compare;

/// `pluto-cli` integration targets that drive a real terminal through tmux.
///
/// Held out of `FAST` on cost alone, not importance: these are about 31 of the
/// 32 seconds `-p pluto-cli` adds over `--lib`, and a gate that takes a minute
/// gets bypassed. They run in `FULL`, as part of `cli all tests`.
///
/// `tmux_terminal_conformance` is the odd one: it drives no application, only
/// the production encoder into a bare pane, to measure the terminal behaviours
/// `VirtualTerminal` claims. It belongs here because it needs tmux, not because
/// it is slow.
const CLI_TERMINAL_TESTS: [&str; 9] = [
    "tmux_program_status",
    "tmux_access",
    "tmux_interrupts",
    "tmux_mcp",
    "tmux_resize_reflow",
    "tmux_task_panel",
    "tmux_plan_handoff",
    "tmux_terminal_conformance",
    "tmux_background",
];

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
            "--locked",
            "--workspace",
            "--all-targets",
            // `pluto-cli`'s benchmark targets declare `required-features =
            // ["bench"]`, so without this they are silently not built and a
            // broken bench passes the gate. Namespaced because this is a
            // workspace invocation; the per-package steps spell it `bench`.
            "--features",
            "pluto-cli/bench",
            "--",
            "-D",
            "warnings",
        ],
    ),
    cargo("engine tests", &["test", "--locked", "-p", "pluto-engine"]),
    cargo(
        "cli unit tests",
        &["test", "--locked", "-p", "pluto-cli", "--lib"],
    ),
    // `--lib` above reaches no integration target, and a suite such as
    // `mock_headless` catches what unit tests cannot, like `~/.pluto` left
    // world-readable. These are the targets cheap enough to run on every
    // commit; `CLI_TERMINAL_TESTS` holds the rest.
    // `check_cli_test_coverage` fails if a new file lands in neither list.
    cargo(
        "cli process tests",
        &[
            "test",
            "--locked",
            "-p",
            "pluto-cli",
            "--test",
            "mock_headless",
            "--test",
            "mock_llm",
            "--test",
            "model_refresh",
            "--test",
            "acp_process",
            "--test",
            "resume_workspace_scope",
            "--test",
            "background_headless",
            "--test",
            "mcp_process",
            "--test",
            "mcp_tools",
        ],
    ),
    cargo(
        "tui tests",
        &[
            "test",
            "--locked",
            "-p",
            "pluto-tui",
            "--all-features",
            "--all-targets",
        ],
    ),
];

/// Everything `FAST` runs, plus the suites that need a terminal or a build of
/// every target. The tier to run before a change lands.
const FULL: &[Step] = &[
    // First, and not a duplicate of the per-package steps: cargo unifies
    // features across a workspace build, so `-p pluto-engine` and
    // `--workspace` compile dependencies differently and a test can pass under
    // one and fail under the other. The workspace build is the one that ships.
    // See "Feature unification" in AGENTS.md.
    cargo("workspace tests", &["test", "--locked", "--workspace"]),
    cargo("cli all tests", &["test", "--locked", "-p", "pluto-cli"]),
    cargo(
        "cli targets",
        &[
            "check",
            "--locked",
            "-p",
            "pluto-cli",
            "--all-targets",
            "--features",
            "bench",
        ],
    ),
    cargo(
        "tui targets",
        &["check", "--locked", "-p", "pluto-tui", "--all-targets"],
    ),
    cargo("acp tests", &["test", "--locked", "-p", "pluto-acp"]),
];

/// The sweeps that are too slow to run per change.
///
/// Run when a branch merges into `master` (see [`merge`]), which is the point
/// where being wrong stops being cheap. The sweep itself runs at proptest's
/// default case count in every `cargo test -p pluto-cli`, so this is an
/// intensity escalation, not the only time it runs.
const DEEP: &[Step] = &[Step {
    label: "repaint sweep (1024 cases)",
    program: "cargo",
    args: &["test", "--locked", "-p", "pluto-cli", "repaint_invariants"],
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
        "terminal-compare" => {
            return terminal_compare::run(
                terminal_compare::Gate::Comparison,
                std::env::args_os().skip(2),
            );
        }
        "terminal-process" => {
            return terminal_compare::run(
                terminal_compare::Gate::Process,
                std::env::args_os().skip(2),
            );
        }
        "terminal-lifecycle" => {
            return terminal_compare::run(
                terminal_compare::Gate::Lifecycle,
                std::env::args_os().skip(2),
            );
        }
        "terminal-cancel" => {
            return terminal_compare::run(
                terminal_compare::Gate::Cancellation,
                std::env::args_os().skip(2),
            );
        }
        "merge" => {
            let Some(branch) = std::env::args().nth(2) else {
                eprintln!("usage: cargo xtask merge <branch>");
                return ExitCode::FAILURE;
            };
            return merge(&branch);
        }
        "help" | "--help" | "-h" => return usage(),
        other => {
            eprintln!("unknown stage {other:?}");
            return usage();
        }
    };

    // First, unlike the boundary check: this one says whether the gate about to
    // run covers what it claims to. Spending three minutes on a list that is
    // missing a target reports green over something nothing ran.
    if let Err(failure) = check_cli_test_coverage() {
        eprintln!("✗ gate coverage");
        eprintln!("  {failure}");
        return ExitCode::FAILURE;
    }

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
    if let Err(failure) = check_mcp_boundary() {
        eprintln!("\n✗ MCP boundary");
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
  deep   full, plus the 1024-case repaint sweep                (forced)

cargo xtask terminal-compare --server <path> --wezterm <path>
                            [--tmux <path>] [--artifacts <directory>]

  Opt-in comparison of selected rendering contracts in the pinned headless
  WezTerm and tmux. Supplied binaries are required; failures retain receipts.

cargo xtask terminal-process --server <path> --wezterm <path> --pluto <path>
                            [--artifacts <directory>]

  Opt-in real-process keyboard, HTTP streaming, and resize checks in the pinned
  headless WezTerm. Supplied binaries are required; failures retain receipts.

cargo xtask terminal-lifecycle --server <path> --wezterm <path> --pluto <path>
                              [--artifacts <directory>]

  Opt-in partial-stream cancellation, active shutdown, and second-process resume
  checks in the pinned headless WezTerm. Failures retain receipts.

cargo xtask terminal-cancel --server <path> --wezterm <path> --pluto <path>
                           [--artifacts <directory>]

  Opt-in continuously streaming text, approval rejection, tool process-tree
  cancellation, and second-process resume checks. Failures retain receipts.

cargo xtask merge <branch>

  Merges <branch> into master behind the deep gate: stages the merge without
  committing, runs `deep` against the merged tree, and commits only if it is
  green. A red gate aborts the merge and leaves master where it was.

Each stage runs the one before it. See AGENTS.md for why each step is here."
    );
    ExitCode::FAILURE
}

/// Merge `branch` into `master` behind the deep gate.
///
/// The gate runs against the *merged* tree, not against the branch: two
/// changes that are each green can still be broken together, and that is
/// exactly what a merge produces. So the merge is staged with `--no-commit`,
/// the gate runs, and the merge is committed or aborted on the result.
///
/// `--no-ff` because a fast-forward creates no merge commit, and git runs no
/// merge hook for one — a fast-forward would be a merge that silently skipped
/// its own gate. The explicit merge commit is also what makes the gate's
/// verdict recoverable: one `git revert -m 1` undoes the whole branch.
fn merge(branch: &str) -> ExitCode {
    match current_branch() {
        Ok(name) if name == "master" => {}
        Ok(name) => {
            eprintln!("on {name}, not master — `cargo xtask merge` merges into master");
            return ExitCode::FAILURE;
        }
        Err(error) => {
            eprintln!("{error}");
            return ExitCode::FAILURE;
        }
    }
    // Refused rather than stashed: uncommitted work belongs to whoever left it
    // there, and a gate is not entitled to move it.
    match git(&["status", "--porcelain"]) {
        Ok(output) if !output.trim().is_empty() => {
            eprintln!("master has uncommitted changes; commit or stash them first:");
            eprintln!("{}", output.trim_end());
            return ExitCode::FAILURE;
        }
        Ok(_) => {}
        Err(error) => {
            eprintln!("{error}");
            return ExitCode::FAILURE;
        }
    }

    println!("staging merge of {branch} into master");
    if let Err(error) = git(&["merge", "--no-ff", "--no-commit", branch]) {
        eprintln!("{error}");
        // A conflicted merge leaves the tree mid-merge; undo it so the failure
        // does not also cost the caller their working state.
        abort_merge();
        return ExitCode::FAILURE;
    }

    if let Err(failure) = check_cli_test_coverage() {
        eprintln!("✗ gate coverage\n  {failure}");
        eprintln!("  aborting the merge; master is unchanged");
        abort_merge();
        return ExitCode::FAILURE;
    }

    let started = Instant::now();
    let steps = FAST.iter().chain(FULL).chain(DEEP);
    for step in steps {
        if let Err(failure) = run(step) {
            eprintln!("\n✗ {} failed after {:.1}s", step.label, elapsed(started));
            eprintln!("  {failure}");
            eprintln!("  reproduce: {}", command_line(step));
            eprintln!("  aborting the merge; master is unchanged");
            abort_merge();
            return ExitCode::FAILURE;
        }
    }
    if let Err(failure) = check_framework_boundary() {
        eprintln!("\n✗ framework boundary\n  {failure}");
        eprintln!("  aborting the merge; master is unchanged");
        abort_merge();
        return ExitCode::FAILURE;
    }
    if let Err(failure) = check_mcp_boundary() {
        eprintln!("\n✗ MCP boundary\n  {failure}");
        eprintln!("  aborting the merge; master is unchanged");
        abort_merge();
        return ExitCode::FAILURE;
    }

    if let Err(error) = git(&["commit", "--no-edit"]) {
        eprintln!("{error}");
        return ExitCode::FAILURE;
    }
    println!(
        "\n✓ merged {branch} into master behind the deep gate ({:.1}s)",
        elapsed(started)
    );
    ExitCode::SUCCESS
}

fn current_branch() -> Result<String, String> {
    git(&["rev-parse", "--abbrev-ref", "HEAD"]).map(|name| name.trim().to_string())
}

/// Undo a half-finished merge, reporting a failure to undo it.
///
/// The callers all print "master is unchanged" beside this. If the abort
/// itself fails that sentence is false and the caller is left mid-merge, so
/// the error has to reach them — `let _ =` here made the reassuring message
/// unconditional.
fn abort_merge() {
    if let Err(error) = git(&["merge", "--abort"]) {
        eprintln!("  could not abort the merge: {error}");
        eprintln!("  the working tree is still mid-merge; run `git merge --abort`");
    }
}

fn git(args: &[&str]) -> Result<String, String> {
    let output = Command::new("git")
        .args(args)
        .output()
        .map_err(|error| format!("could not run git: {error}"))?;
    if output.status.success() {
        return Ok(String::from_utf8_lossy(&output.stdout).into_owned());
    }
    Err(format!(
        "git {} failed: {}",
        args.join(" "),
        String::from_utf8_lossy(&output.stderr).trim_end()
    ))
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
/// This check catches application coupling that compiles and passes every
/// rendering test, so nothing else in the gate will report it.
fn check_framework_boundary() -> Result<(), String> {
    const FORBIDDEN: [&str; 3] = ["Screen", "CommandRegistry", "cement_live_separator"];

    let offenders = lines_naming(&walk("pluto-tui/src")?, &FORBIDDEN)?;
    if offenders.is_empty() {
        return Ok(());
    }
    Err(format!(
        "Pluto application types reached the framework:\n    {}\n  \
         The framework may not know what a Screen is; move the coupling into pluto-cli.",
        offenders.join("\n    ")
    ))
}

/// The MCP library is named in one file, so that its types and its error texts,
/// which quote the server, stay behind the engine's own.
fn check_mcp_boundary() -> Result<(), String> {
    const ADAPTER: &str = "pluto-engine/src/mcp/rmcp_client.rs";

    let mut files = Vec::new();
    for root in ["pluto-acp", "pluto-cli", "pluto-engine", "pluto-tui"] {
        files.extend(walk(root)?);
    }
    files.retain(|file| file != std::path::Path::new(ADAPTER));
    let offenders = lines_naming(&files, &["rmcp"])?;
    if offenders.is_empty() {
        return Ok(());
    }
    Err(format!(
        "The MCP library is named outside its adapter:\n    {}\n  \
         Use the types of `pluto_engine::mcp`, or extend {ADAPTER}.",
        offenders.join("\n    ")
    ))
}

/// Each line of `files` that names one of `words`, as `path:line: word`.
fn lines_naming(files: &[std::path::PathBuf], words: &[&str]) -> Result<Vec<String>, String> {
    let mut found = Vec::new();
    for file in files {
        let contents = std::fs::read_to_string(file)
            .map_err(|error| format!("reading {}: {error}", file.display()))?;
        for (number, line) in contents.lines().enumerate() {
            if let Some(word) = words.iter().find(|word| contains_word(line, word)) {
                found.push(format!("{}:{}: {word}", file.display(), number + 1));
            }
        }
    }
    Ok(found)
}

/// Whether `line` names `word` as a whole identifier rather than as a fragment
/// of a longer one.
///
/// A plain `contains` would reject crossterm's `KeyCode::PrintScreen`, a name
/// the framework is entitled to; `pluto-tui/AGENTS.md` documents this check as
/// matching whole words. Hand-rolled because this crate takes no dependencies:
/// the gate has to run when the workspace does not compile.
fn contains_word(line: &str, word: &str) -> bool {
    let is_ident = |byte: u8| byte.is_ascii_alphanumeric() || byte == b'_';
    let bytes = line.as_bytes();
    line.match_indices(word).any(|(start, _)| {
        let end = start + word.len();
        let before = start == 0 || !is_ident(bytes[start - 1]);
        let after = end == bytes.len() || !is_ident(bytes[end]);
        before && after
    })
}

/// Every `pluto-cli` integration target is named by the `FAST` step that runs
/// it or by [`CLI_TERMINAL_TESTS`].
///
/// The `FAST` step lists its targets explicitly, because `Step::args` is a
/// const and cannot be computed. That list is the kind that goes stale in
/// silence: a new `tests/*.rs` file would simply not be in it, and the tier
/// would keep reporting green over a target nothing runs — the same shape as
/// the `--lib` gap that made this step necessary. So the lists are checked
/// against the directory rather than trusted.
fn check_cli_test_coverage() -> Result<(), String> {
    let fast = FAST
        .iter()
        .find(|step| step.label == "cli process tests")
        .ok_or("the `cli process tests` step is gone; this check needs updating")?;

    let mut ungated = Vec::new();
    let entries = std::fs::read_dir("pluto-cli/tests")
        .map_err(|error| format!("reading pluto-cli/tests: {error}"))?;
    for entry in entries {
        let path = entry.map_err(|error| error.to_string())?.path();
        // `support/` and `fixtures/` are modules and data, not targets.
        if path.extension().is_none_or(|extension| extension != "rs") {
            continue;
        }
        let Some(target) = path.file_stem().and_then(|stem| stem.to_str()) else {
            continue;
        };
        if fast.args.contains(&target) || CLI_TERMINAL_TESTS.contains(&target) {
            continue;
        }
        ungated.push(target.to_string());
    }
    if ungated.is_empty() {
        return Ok(());
    }
    ungated.sort();
    Err(format!(
        "pluto-cli integration targets no gate step names:\n    {}\n  \
         Add each to the `cli process tests` step in FAST, or to \
         CLI_TERMINAL_TESTS if it drives a real terminal.",
        ungated.join("\n    ")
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

#[cfg(test)]
mod tests {
    use super::{check_mcp_boundary, contains_word, lines_naming, walk};

    /// The checks read paths from the workspace root.
    fn enter_workspace() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        std::env::set_current_dir(root).unwrap();
    }

    #[test]
    fn only_the_adapter_names_the_mcp_library() {
        enter_workspace();
        assert_eq!(check_mcp_boundary(), Ok(()));
        let naming = lines_naming(&walk("pluto-engine/src/mcp").unwrap(), &["rmcp"]).unwrap();
        assert!(!naming.is_empty(), "the check looks for the wrong name");
        assert!(!contains_word("mod rmcp_client;", "rmcp"));
    }

    #[test]
    fn the_boundary_check_reads_identifiers_not_substrings() {
        // Rejecting this would push an exhaustive crossterm match into a
        // catch-all just to get past the check.
        assert!(!contains_word("        | KeyCode::PrintScreen", "Screen"));
        assert!(!contains_word("let screenful = rows;", "Screen"));
        assert!(!contains_word("struct ScreenReader;", "Screen"));
        // Still caught, which is the whole point of the check.
        assert!(contains_word("use crate::ui::screen::Screen;", "Screen"));
        assert!(contains_word("fn draw(screen: &Screen) {", "Screen"));
        assert!(contains_word(
            "    registry: CommandRegistry,",
            "CommandRegistry"
        ));
        assert!(contains_word(
            "cement_live_separator(&mut frame);",
            "cement_live_separator"
        ));
    }

    #[test]
    fn a_word_at_either_end_of_the_line_still_matches() {
        assert!(contains_word("Screen", "Screen"));
        assert!(contains_word("Screen,", "Screen"));
        assert!(contains_word("&Screen", "Screen"));
    }
}
