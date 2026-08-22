//! Restart coverage for the binding between a session and the directory it ran
//! in.
//!
//! The bug being guarded: `~/.pluto/pluto.db` is global to the machine, so
//! `--resume` picking the "latest" session offered one recorded in a main
//! checkout to a process launched from a git worktree beside it — restoring a
//! transcript about one working set while every tool acted on another.
//!
//! This needs real processes rather than a unit test on the selector: what is
//! wrong is only observable *across a restart*, where the second process reads
//! a store the first one wrote. It needs a terminal because a session is born
//! by prompting, and nothing else writes one into the shared store.

#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::time::Duration;

pub mod support;

use support::{IsolatedHome, LaunchSpec, TmuxSession};

const TIMEOUT: Duration = Duration::from_secs(20);

/// Two checkouts of one project: a main clone and a worktree beside it.
///
/// Plain directories on purpose. Nothing in Pluto consults git, and the
/// contract asserted here is that these are two workspaces on path alone — a
/// worktree must not be collapsed into the checkout it was created from.
struct Checkouts {
    _root: tempfile::TempDir,
    main: PathBuf,
    worktree: PathBuf,
}

impl Checkouts {
    fn create() -> Self {
        let root = tempfile::tempdir().expect("create checkout root");
        let main = root.path().join("pluto");
        let worktree = root.path().join("worktrees/pluto-feat");
        std::fs::create_dir_all(&main).expect("create main checkout");
        std::fs::create_dir_all(&worktree).expect("create worktree");
        Self {
            _root: root,
            main,
            worktree,
        }
    }
}

fn launch(home: IsolatedHome, workspace: &Path, args: &[&str]) -> TmuxSession {
    TmuxSession::start(
        home,
        LaunchSpec {
            binary: Path::new(env!("CARGO_BIN_EXE_pluto")),
            args: args.iter().map(|arg| (*arg).to_string()).collect(),
            workspace,
            width: 100,
            height: 30,
            linger_after_exit: true,
        },
    )
    .expect("launch Pluto")
}

fn quit(session: &TmuxSession) {
    session.send_ctrl_c().unwrap();
    session.capture_until(TIMEOUT, |pane| pane.contains("Press Ctrl+C again to exit"));
    session.send_ctrl_c().unwrap();
    assert_eq!(session.wait_for_exit(TIMEOUT).unwrap(), 0);
}

/// Records a session in `workspace` by doing the only thing that records one:
/// prompting. The mock config points at an unreachable provider, so the turn
/// fails — but the user's message is durable before the provider is dialed,
/// which is all this needs.
fn record_session(home: &IsolatedHome, workspace: &Path, prompt: &str) {
    let session = launch(home.clone(), workspace, &[]);
    // Never type before the composer is editable.
    session.capture_until(TIMEOUT, |pane| pane.contains("│ ❯"));
    session.send_text(prompt).unwrap();
    session.send_enter().unwrap();
    // The prompt is durable once it is on screen as a transcript block.
    session.capture_until(TIMEOUT, |pane| pane.contains(prompt));
    quit(&session);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn resume_in_a_worktree_does_not_reach_into_the_main_checkout() {
    if !support::require_tmux("tmux worktree resume scope") {
        return;
    }
    let home = IsolatedHome::mock_playback();
    let checkouts = Checkouts::create();

    record_session(&home, &checkouts.main, "work in the main checkout");

    // Second process, different directory, same `~/.pluto/pluto.db`.
    let resumed = launch(home, &checkouts.worktree, &["--resume"]);
    resumed.permit_failure("Error:");

    let pane = resumed.capture_until(TIMEOUT, |pane| {
        pane.contains("no previous session to resume")
    });
    assert!(
        !pane.contains("work in the main checkout"),
        "a session recorded in another checkout was restored here:\n{pane}"
    );
}

/// The positive half, and the one that fails against the original defect: the
/// worktree's session is written *second*, so it is globally the most recent.
/// An unscoped "latest" hands it to the main checkout.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn resume_restores_the_session_from_this_checkout_not_the_newest_on_the_machine() {
    if !support::require_tmux("tmux worktree resume selection") {
        return;
    }
    let home = IsolatedHome::mock_playback();
    let checkouts = Checkouts::create();

    record_session(&home, &checkouts.main, "prompt from the main checkout");
    record_session(&home, &checkouts.worktree, "prompt from the worktree");

    let resumed = launch(home, &checkouts.main, &["--resume"]);
    let pane = resumed.capture_until(TIMEOUT, |pane| {
        pane.contains("prompt from the main checkout") || pane.contains("prompt from the worktree")
    });

    assert!(
        pane.contains("prompt from the main checkout"),
        "the main checkout's own session was not the one resumed:\n{pane}"
    );
    assert!(
        !pane.contains("prompt from the worktree"),
        "a newer session from a different checkout was resumed here:\n{pane}"
    );

    // The restored session must be idle and ready, not mid-turn: resuming
    // replays a transcript, it does not restart the work in it.
    let pane = resumed.capture_until(TIMEOUT, |pane| pane.contains("│ ❯"));
    assert!(
        pane.contains("│ ❯"),
        "the composer is not available after a resume:\n{pane}"
    );
    quit(&resumed);
}

/// Cross-checkout resume by id stays possible — it is reported, not blocked.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_session_listing_names_the_checkout_each_session_came_from() {
    if !support::require_tmux("tmux session listing workspaces") {
        return;
    }
    let home = IsolatedHome::mock_playback();
    let checkouts = Checkouts::create();

    record_session(&home, &checkouts.main, "prompt from the main checkout");
    record_session(&home, &checkouts.worktree, "prompt from the worktree");

    let listing = std::process::Command::new(env!("CARGO_BIN_EXE_pluto"))
        .arg("--sessions")
        .current_dir(&checkouts.main)
        .env("HOME", home.path())
        .env_remove("PLUTO_UI_EXPERIMENTS")
        .env("PLUTO_TEST_API_KEY", "test-key")
        .output()
        .expect("run pluto --sessions");
    let listing = String::from_utf8_lossy(&listing.stdout);

    assert!(
        listing.contains(&checkouts.main.display().to_string()),
        "the main checkout must be named in the listing:\n{listing}"
    );
    assert!(
        listing.contains(&checkouts.worktree.display().to_string()),
        "the worktree must be named in the listing, and not collapsed into the \
         checkout it came from:\n{listing}"
    );
}
