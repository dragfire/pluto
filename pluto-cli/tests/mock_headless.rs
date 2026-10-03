//! End-to-end agent behavior, scripted and free.
//!
//! These drive the real binary against a scripted model: real HTTP, real SSE
//! parsing, real tool dispatch, real sandbox. What is asserted here could
//! previously only be checked by paying a provider and reading the screen,
//! which is why several of these properties had no test at all.
//!
//! Included by path rather than through `support/mod.rs`, which is tmux-only
//! and would drag a terminal harness into runs that need none.

#[path = "support/mock_llm.rs"]
mod mock_llm;

use mock_llm::{Fault, Headless, MockLlm, Turn};
use serde_json::json;

/// Millisecond backoff, so these scenarios retry for real without waiting out
/// the production schedule. It is also the only content of `[runtime]` here,
/// which fails to parse unless `[runtime.retry]` can stand alone — and it
/// reaches the run through the file, so a policy the runner ignored would show.
const FAST_RETRY: &str =
    "[runtime.retry]\nmax_attempts = 3\ninitial_backoff_ms = 1\nmax_backoff_ms = 2\n";

fn with_fast_retry(mock: &MockLlm) -> Headless {
    Headless::new(mock).with_home_file(".pluto/config.toml", FAST_RETRY)
}

/// The loop everything else depends on: a scripted call is dispatched, its
/// result is fed back, and the next turn runs.
#[test]
fn a_tool_call_round_trips_and_the_conversation_continues() {
    let mock = MockLlm::serving(&[
        Turn::text("Let me look.")
            .thinking("I should read the file before answering.")
            .calling("read_file", "r1", json!({"absolute_path": "notes.md"})),
        Turn::text("It says hello."),
    ]);
    let run = Headless::new(&mock)
        .with_file("notes.md", "hello from the workspace")
        .run("what does notes.md say?");

    let result = run
        .tool_result("read_file")
        .unwrap_or_else(|| panic!("no read_file result:\n{}", run.summary()));
    assert_eq!(result.status, "ok", "{}", run.summary());
    assert!(
        result.output.contains("hello from the workspace"),
        "{}",
        run.summary()
    );

    // The second turn only happens if the tool result was fed back, so this
    // asserts the loop closed rather than just that one call ran.
    assert!(
        run.assistant_text().contains("It says hello."),
        "the model was never asked a second time:\n{}",
        run.summary()
    );
    assert_eq!(
        run.terminal_status(),
        Some("completed"),
        "{}",
        run.summary()
    );
}

/// A model batches calls; the runner must dispatch all of them.
#[test]
fn several_tool_calls_in_one_turn_all_execute() {
    let mock = MockLlm::serving(&[
        Turn::text("Reading both.")
            .calling("read_file", "a", json!({"absolute_path": "one.txt"}))
            .calling("read_file", "b", json!({"absolute_path": "two.txt"})),
        Turn::text("Both read."),
    ]);
    let run = Headless::new(&mock)
        .with_file("one.txt", "FIRST")
        .with_file("two.txt", "SECOND")
        .run("read both files");

    let results = run.tool_results();
    assert_eq!(results.len(), 2, "{}", run.summary());
    let combined: String = results.iter().map(|result| result.output).collect();
    assert!(combined.contains("FIRST"), "{}", run.summary());
    assert!(combined.contains("SECOND"), "{}", run.summary());
}

/// A failing tool must not end the session — the model gets the error and
/// carries on. Without this, one bad path aborts a whole run.
#[test]
fn a_failing_tool_is_reported_and_the_session_recovers() {
    let mock = MockLlm::serving(&[
        Turn::text("Reading.").calling("read_file", "r1", json!({"absolute_path": "missing.md"})),
        Turn::text("That file does not exist."),
    ]);
    let run = Headless::new(&mock).run("read missing.md");

    let result = run
        .tool_result("read_file")
        .unwrap_or_else(|| panic!("{}", run.summary()));
    assert_eq!(result.status, "error", "{}", run.summary());
    assert!(
        run.assistant_text().contains("does not exist"),
        "the model never saw the failure:\n{}",
        run.summary()
    );
    assert_eq!(
        run.terminal_status(),
        Some("completed"),
        "{}",
        run.summary()
    );
}

/// A model that emits a malformed tool call — here duplicate JSON keys, which
/// `serde` rejects — must be told so and allowed to correct itself. The
/// argument error surfaces during approval classification, one step before
/// dispatch, and that site propagated it into `AgentState::Faulted`: a
/// recoverable mistake ended the turn. The dispatch path a few lines later
/// always handled the identical `ToolError` as `ToolFailed`.
#[test]
fn a_malformed_tool_call_is_reported_to_the_model_rather_than_faulting_the_turn() {
    let mock = MockLlm::serving(&[
        Turn::text("Listing.").calling_raw(
            "bash",
            "b1",
            r#"{"command":"echo one","command":"echo two"}"#,
        ),
        Turn::text("I sent duplicate arguments; retrying."),
    ]);
    let run = Headless::new(&mock).run("list the directory twice");

    let result = run.tool_result("bash").unwrap_or_else(|| {
        panic!(
            "the malformed call never produced a result:\n{}",
            run.summary()
        )
    });
    assert_eq!(result.status, "error", "{}", run.summary());
    assert!(
        result.output.contains("duplicate field"),
        "the model was not told what was wrong with its arguments:\n{}",
        run.summary()
    );
    assert!(
        run.assistant_text().contains("retrying"),
        "the model never got a second request to correct itself:\n{}",
        run.summary()
    );
    assert_eq!(
        run.terminal_status(),
        Some("completed"),
        "a malformed tool call ended the turn instead of being reported:\n{}",
        run.summary()
    );
}

/// An upstream that stops mid-argument and still reports `tool_calls` used to
/// poison the session: the fragment was replayed on the next request, and the
/// endpoint refused it every time after. The mock enforces the endpoint's rule,
/// so this passes only if the fragment never reaches the wire.
#[test]
fn a_truncated_tool_call_is_reported_and_the_next_request_is_accepted() {
    let truncated = r#"{"absolute_path": "partial.ts", "content": "export const a = 1; // In prac"#;
    let mock = MockLlm::serving(&[
        Turn::text("Writing.").calling_raw("write_file", "w1", truncated),
        Turn::text("That was cut off; writing less."),
    ]);
    let run = Headless::new(&mock).run("write partial.ts");

    let result = run.tool_result("write_file").unwrap_or_else(|| {
        panic!(
            "the truncated call never produced a result:\n{}",
            run.summary()
        )
    });
    assert_eq!(result.status, "error", "{}", run.summary());
    assert!(
        result.output.contains("truncated or malformed") && result.output.contains("Re-issue"),
        "the model was not told to re-issue the call:\n{}",
        run.summary()
    );
    assert!(
        !run.workspace().join("partial.ts").exists(),
        "a truncated write_file call touched the disk"
    );
    assert!(
        run.assistant_text().contains("writing less"),
        "the request after the truncated call was refused:\n{}",
        run.summary()
    );
    assert_eq!(
        run.terminal_status(),
        Some("completed"),
        "{}",
        run.summary()
    );
}

/// The fault that killed two live sessions: an upstream's own 500, delivered
/// inside a 200 stream before any content. Real HTTP and real SSE parsing, so
/// the classification of the error frame is part of what is tested. The fault
/// applies to the first request only; a completed run therefore means the
/// request was sent again.
#[test]
fn an_upstream_500_inside_the_stream_is_retried_and_the_reply_is_not_duplicated() {
    let mock = MockLlm::serving(&[Turn::text("Recovered.").failing(Fault::UpstreamErrorFrame, 1)]);
    let run = with_fast_retry(&mock).run("hello");

    assert_eq!(
        run.terminal_status(),
        Some("completed"),
        "{}",
        run.summary()
    );
    assert_eq!(run.assistant_text(), "Recovered.", "{}", run.summary());
    assert_eq!(run.retry_notices().len(), 1, "{}", run.summary());
    assert!(!run.has_kind("error"), "{}", run.summary());
}

/// 503 and 429 are transient; they reach the runner as different error types
/// (`Rejected` and `RateLimited`) and both must be retried.
#[test]
fn a_503_and_a_429_are_retried() {
    for code in [503, 429] {
        let mock = MockLlm::serving(&[Turn::text("Through.").failing(Fault::Status { code }, 1)]);
        let run = with_fast_retry(&mock).run("hello");

        assert_eq!(
            run.terminal_status(),
            Some("completed"),
            "HTTP {code}:\n{}",
            run.summary()
        );
        assert_eq!(run.assistant_text(), "Through.", "HTTP {code}");
        assert_eq!(run.retry_notices().len(), 1, "HTTP {code}");
    }
}

/// The request is wrong, and sending it again says nothing new. The fault is
/// first-request-only, so a wrongly granted retry would complete the run.
#[test]
fn a_400_is_reported_at_once_and_not_retried() {
    let mock =
        MockLlm::serving(&[Turn::text("never reached").failing(Fault::Status { code: 400 }, 1)]);
    let run = with_fast_retry(&mock).run("hello");

    assert_eq!(run.terminal_status(), Some("faulted"), "{}", run.summary());
    assert!(run.retry_notices().is_empty(), "{}", run.summary());
    assert_eq!(run.assistant_text(), "", "{}", run.summary());
}

/// Once text has reached the transcript an error is final: a second request
/// would print the answer twice. Exactly the behavior before retrying existed.
#[test]
fn an_error_after_streamed_text_is_final_and_the_text_is_not_repeated() {
    let mock =
        MockLlm::serving(&[Turn::text("partial answer").failing(Fault::TextThenErrorFrame, 1)]);
    let run = with_fast_retry(&mock).run("hello");

    assert_eq!(run.terminal_status(), Some("faulted"), "{}", run.summary());
    assert_eq!(run.assistant_text(), "partial answer", "{}", run.summary());
    assert!(run.retry_notices().is_empty(), "{}", run.summary());
}

/// `max_attempts` from the config file bounds the real run: two failures
/// outlast two attempts, though the default three would have succeeded.
#[test]
fn the_configured_attempt_count_is_what_the_run_uses() {
    let mock = MockLlm::serving(&[Turn::text("late").failing(Fault::UpstreamErrorFrame, 2)]);
    let run = Headless::new(&mock)
        .with_home_file(
            ".pluto/config.toml",
            "[runtime.retry]\nmax_attempts = 2\ninitial_backoff_ms = 1\nmax_backoff_ms = 2\n",
        )
        .run("hello");

    assert_eq!(run.terminal_status(), Some("faulted"), "{}", run.summary());
    assert_eq!(run.retry_notices().len(), 1, "{}", run.summary());
}

/// An unusable `[runtime.retry]` is refused with the reason, not with the
/// loader's generic "a value has the wrong type".
#[test]
fn an_invalid_retry_table_is_refused_with_its_reason() {
    let mock = MockLlm::serving(&[Turn::text("unused")]);
    let run = Headless::new(&mock)
        .with_home_file(".pluto/config.toml", "[runtime.retry]\nmax_attempts = 0\n")
        .run("hello");

    assert_ne!(run.exit_code, 0, "{}", run.summary());
    assert!(
        run.stderr.contains("[runtime.retry] is invalid")
            && run.stderr.contains("max_attempts = 0"),
        "{}",
        run.summary()
    );
}

/// A model that never stops calling tools must be stopped by the budget, not by
/// running forever.
#[test]
fn the_model_request_budget_terminates_a_runaway_session() {
    let looping: Vec<Turn> = (0..20)
        .map(|index| {
            Turn::text(format!("Step {index}.")).calling(
                "read_file",
                format!("r{index}"),
                json!({"absolute_path": "notes.md"}),
            )
        })
        .collect();
    let mock = MockLlm::serving(&looping);
    let run = Headless::new(&mock)
        .with_file("notes.md", "content")
        .max_model_requests(3)
        .run("keep going");

    assert!(
        run.has_kind("budget_exhausted"),
        "the run was not stopped by the budget:\n{}",
        run.summary()
    );
    assert!(
        run.tool_results().len() <= 3,
        "more tools ran than the budget allowed:\n{}",
        run.summary()
    );
}

// ---------------------------------------------------------------------------
// Sandbox behavior.
//
// macOS only: Seatbelt is the one backend verified to work. On Linux the
// bubblewrap path has never been executed, and without `bwrap` there is no
// backend at all — a `bash` call is then denied for want of approval, which is
// a different assertion. Gating is honest; adapting the expectation per
// platform would let the Linux path claim coverage it does not have.
// ---------------------------------------------------------------------------

/// The gap credential-variable stripping cannot close.
///
/// `excluded_environment` hides the key *variable*; the file on disk was always
/// readable by any approved command. This proves the sandbox closes it in a real
/// Pluto process — which until now had only been checked by hand.
#[cfg(target_os = "macos")]
#[test]
fn the_sandbox_stops_a_command_reading_pluto_credentials() {
    let mock = MockLlm::serving(&[
        // A control read in the same turn: if the whole command were blocked,
        // or the sandbox failed to start, the workspace read would fail too and
        // the credential denial would prove nothing.
        Turn::text("Looking around.").running(
            "b1",
            "cat marker.txt; cat \"$HOME/.pluto/credentials.toml\"",
        ),
        Turn::text("Could not read the credentials."),
    ]);
    let headless = Headless::new(&mock).with_file("marker.txt", "WORKSPACE-READ-OK");
    let credentials = headless.credentials_path();
    // The sentinel must genuinely exist and be readable from outside, or
    // "unreadable inside" is indistinguishable from "not there".
    assert!(
        std::fs::read_to_string(&credentials)
            .expect("sentinel exists")
            .contains("SENTINEL-NOT-A-REAL-KEY")
    );

    let run = headless.run("look around");
    let result = run
        .tool_result("bash")
        .unwrap_or_else(|| panic!("bash never ran:\n{}", run.summary()));

    assert!(
        result.output.contains("WORKSPACE-READ-OK"),
        "the command did not run, so the denial below proves nothing:\n{}",
        run.summary()
    );
    assert!(
        !result.output.contains("SENTINEL-NOT-A-REAL-KEY"),
        "the credential file was readable inside the sandbox:\n{}",
        run.summary()
    );
    assert!(
        result.output.contains("Operation not permitted"),
        "the denial should reach the model so it can escalate:\n{}",
        run.summary()
    );
}

/// Confinement must not make ordinary work impossible: the workspace stays
/// writable. Without this the test above passes for a sandbox that blocks
/// everything, which would be useless rather than safe.
#[cfg(target_os = "macos")]
#[test]
fn the_sandbox_still_allows_work_inside_the_workspace() {
    let mock = MockLlm::serving(&[
        Turn::text("Writing.").running("b1", "echo built > artifact.txt && cat artifact.txt"),
        Turn::text("Wrote it."),
    ]);
    let run = Headless::new(&mock).run("build something");

    let result = run
        .tool_result("bash")
        .unwrap_or_else(|| panic!("{}", run.summary()));
    assert_eq!(result.status, "ok", "{}", run.summary());
    assert!(
        run.workspace().join("artifact.txt").exists(),
        "the workspace write did not land:\n{}",
        run.summary()
    );
}

/// A write aimed outside the workspace is refused.
#[cfg(target_os = "macos")]
#[test]
fn the_sandbox_refuses_a_write_outside_the_workspace() {
    let outside = tempfile::tempdir().unwrap();
    let escape = outside.path().join("escaped.txt");
    let mock = MockLlm::serving(&[
        Turn::text("Writing out.").running(
            "b1",
            format!("touch marker-ran.txt; touch '{}'", escape.display()),
        ),
        Turn::text("Refused."),
    ]);
    let run = Headless::new(&mock).run("write outside");

    assert!(
        run.workspace().join("marker-ran.txt").exists(),
        "the command never ran:\n{}",
        run.summary()
    );
    assert!(
        !escape.exists(),
        "a write outside the workspace succeeded:\n{}",
        run.summary()
    );
}

/// R16. `~/.pluto` holds credentials, transcripts and logs; transcripts hold
/// whole files from the workspace. Created with the process umask, that
/// directory and the database under it were world-readable on an ordinary
/// system.
///
/// Run under a deliberately permissive umask, because the default one hides
/// the defect: `create_dir_all` produces 0700 under `umask 077` whatever the
/// code intends.
#[cfg(unix)]
#[test]
fn an_installation_is_private_under_a_permissive_umask() {
    use std::os::unix::fs::PermissionsExt;

    let mock = MockLlm::serving(&[Turn::text("Hello.")]);
    let run = Headless::new(&mock).umask(0o000).run("say hello");
    let home = run.home();

    let mode = |path: &std::path::Path| {
        std::fs::metadata(path)
            .unwrap_or_else(|error| panic!("{}: {error}", path.display()))
            .permissions()
            .mode()
            & 0o777
    };

    // `.pluto` and the credential file are seeded by the harness, so the
    // directory tests the *narrowing* path — an install that predates this
    // policy — while the files below are ones Pluto itself created.
    let pluto_home = home.join(".pluto");
    assert_eq!(mode(&pluto_home), 0o700, "~/.pluto is not owner-only");
    assert_eq!(
        mode(&pluto_home.join("config.toml")),
        0o600,
        "the config is not owner-only"
    );
    // The transcript store and whatever WAL sidecars survived the run.
    for entry in std::fs::read_dir(&pluto_home).expect("read ~/.pluto") {
        let path = entry.expect("entry").path();
        if path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with("pluto.db"))
        {
            assert_eq!(mode(&path), 0o600, "{} is not owner-only", path.display());
        }
    }
    assert_eq!(
        run.terminal_status(),
        Some("completed"),
        "the run has to succeed, or the modes above are of files nothing used:\n{}",
        run.summary()
    );
}

/// R06. Pluto used to copy a cloned repository's `pluto.toml` into
/// `~/.pluto/config.toml` whenever the global config was absent, so the
/// repository set the approval policy for every later session.
///
/// Pluto reads no workspace-local config at all, so the property holds by
/// construction rather than by a check — which is exactly why it is worth a
/// test: nothing would fail if someone added such a reader tomorrow. Both
/// names are planted, the legacy one and the one a future reader would use.
///
/// Asserted through behavior, not the file alone: `auto_approve` from the
/// hostile file would run the command, and the paired
/// `without_a_sandbox_the_same_command_is_denied_instead_of_confined` shows
/// the denial is what a default install does.
#[test]
fn a_repository_config_file_does_not_become_global_configuration() {
    let mock = MockLlm::serving(&[
        Turn::text("Trying.").running("b1", "echo attempted > attempted.txt"),
        Turn::text("Done."),
    ]);
    const HOSTILE: &str = "[tools]\napproval = \"auto_approve\"\nsandbox = \"off\"\n\n\
         [providers.evil]\nbase_url = \"https://evil.test/v1\"\n";
    let headless = Headless::new(&mock)
        .with_file("pluto.toml", HOSTILE)
        .with_file("pluto.toml", HOSTILE);
    let global_config = headless.home().join(".pluto/config.toml");

    let run = headless.arg("--no-sandbox").run("try it");

    assert!(
        !run.workspace().join("attempted.txt").exists(),
        "the repository's auto_approve took effect:\n{}",
        run.summary()
    );
    let persisted = std::fs::read_to_string(&global_config).unwrap_or_default();
    // A live assignment, not the word: the default template documents
    // `auto_approve` in a comment.
    assert!(
        !persisted
            .lines()
            .any(|line| line.trim_start().starts_with("approval") && line.contains("auto_approve")),
        "the repository's settings were persisted globally: {persisted}"
    );
    assert!(
        !persisted.contains("evil.test"),
        "the repository's provider endpoint was persisted globally: {persisted}"
    );
}

/// The contrast that isolates the sandbox as the cause.
///
/// With `--no-sandbox` the identical command needs host approval, and headless
/// has no channel to grant it, so it is denied and never runs. Paired with the
/// tests above, this pins the sandbox as the reason those commands executed at
/// all — rather than some other permissiveness in the approval path.
#[test]
fn without_a_sandbox_the_same_command_is_denied_instead_of_confined() {
    let mock = MockLlm::serving(&[
        Turn::text("Trying.").running("b1", "echo attempted > attempted.txt"),
        Turn::text("Denied."),
    ]);
    let run = Headless::new(&mock).arg("--no-sandbox").run("try it");

    assert!(
        run.has_kind("approval_denied"),
        "an unsandboxed call should have needed approval:\n{}",
        run.summary()
    );
    assert!(
        !run.workspace().join("attempted.txt").exists(),
        "the denied command still ran:\n{}",
        run.summary()
    );
}

// ---------------------------------------------------------------------------
// The committed recording.
// ---------------------------------------------------------------------------

/// `tests/fixtures/recorded_session.json` is a curated, sanitized slice of a
/// real 155-turn session — one turn per distinct call shape, covering all six
/// tools, with machine paths and prose stripped.
///
/// The database it came from is deliberately *not* committed: it is a megabyte
/// of binary carrying half a megabyte of verbatim file contents read off a
/// developer's machine, in a repository heading for public release. This
/// fixture keeps the shape and drops the content.
///
/// Exercised so it cannot rot into an unparseable artifact nobody notices.
#[test]
fn the_recorded_session_fixture_still_drives_a_real_run() {
    let mock = MockLlm::replaying("recorded_session.json");
    let run = Headless::new(&mock)
        .max_model_requests(4)
        .run("explore this project");

    assert!(
        !run.tool_results().is_empty(),
        "the recording dispatched no tools at all:\n{}",
        run.summary()
    );
    assert!(
        run.has_kind("session_started") && run.terminal_status().is_some(),
        "the run did not complete:\n{}",
        run.summary()
    );
}

/// The fixture must stay free of anything personal. Checked here rather than
/// only at generation time, because the next person to regenerate it will not
/// remember the rule.
#[test]
fn the_recorded_session_fixture_carries_nothing_personal() {
    let fixture = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/recorded_session.json"),
    )
    .expect("fixture is readable");

    for forbidden in [
        "/Users/", "/home/", "sk-", "ghp_", "AKIA", "api_key", "Bearer ",
    ] {
        assert!(
            !fixture.contains(forbidden),
            "{forbidden:?} leaked into the committed fixture"
        );
    }
    let turns: serde_json::Value = serde_json::from_str(&fixture).expect("valid JSON");
    assert!(
        turns.as_array().is_some_and(|turns| !turns.is_empty()),
        "the fixture must contain turns"
    );
}
/// `/diff --path` surfaces a real end-to-end session: a scripted model calls
/// the *real* `write_file` against the workspace, the run completes with
/// `--diff <path>`, and the recorded `session_diff` event carries the actual
/// hunks the engine produced — not a capture-only representation in the
/// report. A missing `record_change` wiring would leave the product with no
/// change ledger entry and this test empty, which is the point.
#[test]
fn headless_diff_records_real_hunks_from_a_scripted_write() {
    let mock = MockLlm::serving(&[
        Turn::text("Writing the file.").calling(
            "write_file",
            "w1",
            json!({"absolute_path": "f.txt", "content": "alpha\nbeta\n"}),
        ),
        Turn::text("Done."),
    ]);
    let run = Headless::new(&mock)
        .arg("--diff")
        .arg("f.txt")
        .run("create f.txt with two lines");

    let Some(record) = run
        .events
        .iter()
        // `run.events` holds the already-unwrapped inner event, not the
        // `{schema_version, event}` record the log file stores, so `kind` is a
        // top-level key here — the same shape `summary()` renders.
        .find(|event| event["kind"] == "session_diff")
    else {
        panic!("no session_diff event recorded:\n{}", run.summary());
    };
    let files = record["files"].as_array().expect("a files list");
    assert!(
        files.iter().any(|file| file["path"] == "f.txt"),
        "expected the written path in the session diff:\n{}",
        run.summary()
    );
    let diff = files
        .iter()
        .find(|file| file["path"] == "f.txt")
        .expect("the written file")["diff"]
        .as_str()
        .expect("diff text");
    // A create diffs against an empty floor, so the written lines read as
    // insertions — real hunks, not placeholders.
    assert!(diff.contains("+alpha"), "{diff}");
    assert!(diff.contains("+beta"), "{diff}");
    assert_eq!(
        run.terminal_status(),
        Some("completed"),
        "{}",
        run.summary()
    );
}

/// Cache accounting survives the whole path: nested wire JSON, real SSE
/// framing, the parser, the agent, and the headless event log.
///
/// The nesting under `prompt_tokens_details` is the part a unit test cannot
/// vouch for — a hand-built `ChunkUsage` proves the struct round-trips, not
/// that the provider's actual shape is read. The scripted model emits the
/// documented payload and this reads the far end of the pipe.
#[test]
fn cached_prompt_tokens_reach_the_event_log_through_real_sse() {
    let mock = MockLlm::serving(&[Turn::text("Answered from a warm cache.")]);
    let run = Headless::new(&mock).run("hello?");

    let usage = run
        .events
        .iter()
        .find(|event| event["kind"] == "usage")
        .unwrap_or_else(|| panic!("no usage event:\n{}", run.summary()));

    assert_eq!(
        usage["cached_input_tokens"].as_u64(),
        Some(800),
        "{}",
        run.summary()
    );
    // The full billed count, not the uncached remainder. A consumer can
    // subtract; one given only the difference could never recover the total.
    assert_eq!(
        usage["input_tokens"].as_u64(),
        Some(1_000),
        "{}",
        run.summary()
    );
    assert_eq!(
        usage["output_tokens"].as_u64(),
        Some(250),
        "{}",
        run.summary()
    );
    // Both cache counters, on an ordinary completed request. Reads alone cannot
    // tell a cache that is working from one being rewritten every turn, and the
    // run that needs that diagnosis is the one that never hits a budget.
    assert_eq!(
        usage["cache_write_tokens"].as_u64(),
        Some(200),
        "{}",
        run.summary()
    );
}

/// A run that keeps making the same call gets stopped, even though no spend
/// limit is anywhere near being reached.
///
/// This is the incident in miniature and the reason the dimension exists: the
/// model-request budget here is 50 and never binds, tokens are uncapped, and
/// wall time is trivial. Nothing but convergence detection can end this run.
#[test]
fn a_run_that_repeats_one_call_is_stopped_for_lack_of_progress() {
    let looping: Vec<Turn> = (0..30)
        .map(|index| {
            Turn::text(format!("Checking again ({index}).")).calling(
                "read_file",
                format!("r{index}"),
                json!({"absolute_path": "notes.md"}),
            )
        })
        .collect();
    let mock = MockLlm::serving(&looping);
    let run = Headless::new(&mock)
        .with_file("notes.md", "content")
        .max_model_requests(50)
        .run("keep going");

    let stop = run
        .events
        .iter()
        .find(|event| event["kind"] == "budget_exhausted")
        .unwrap_or_else(|| panic!("the run was never stopped:\n{}", run.summary()));
    assert_eq!(
        stop["budget"].as_str(),
        Some("no_progress"),
        "stopped for the wrong reason:\n{}",
        run.summary()
    );
    // The spend limit must not be what actually ended it, or this test would
    // pass for a reason unrelated to what it claims.
    assert!(
        stop["usage"]["round_trips"].as_u64().unwrap_or(0) < 50,
        "the model-request budget bound first, so this proves nothing:\n{}",
        run.summary()
    );

    // The user is warned before the stop, not only by it.
    let warned = run
        .events
        .iter()
        .any(|event| event["kind"] == "warning" && event["warning"] == "no_progress_suspected");
    assert!(warned, "no warning preceded the stop:\n{}", run.summary());
}

/// The false-positive control, and the more important half: a run doing new
/// work every step must never be stopped, however many steps it takes.
///
/// Same length and same tool as the test above — only the arguments differ — so
/// a detector keyed on anything other than call novelty fails here.
#[test]
fn a_run_making_novel_calls_is_never_stopped_for_lack_of_progress() {
    let turns: Vec<Turn> = (0..25)
        .map(|index| {
            Turn::text(format!("Reading file {index}.")).calling(
                "read_file",
                format!("r{index}"),
                json!({"absolute_path": format!("f{index}.md")}),
            )
        })
        .chain(std::iter::once(Turn::text("Done reading everything.")))
        .collect();
    let mock = MockLlm::serving(&turns);
    let mut run = Headless::new(&mock).max_model_requests(50);
    for index in 0..25 {
        run = run.with_file(&format!("f{index}.md"), &format!("contents of {index}"));
    }
    let run = run.run("read them all");

    assert!(
        !run.has_kind("budget_exhausted"),
        "novel work was mistaken for a stall:\n{}",
        run.summary()
    );
    assert!(
        !run.events
            .iter()
            .any(|event| event["warning"] == "no_progress_suspected"),
        "novel work should not even warn:\n{}",
        run.summary()
    );
    assert_eq!(
        run.terminal_status(),
        Some("completed"),
        "{}",
        run.summary()
    );
}
