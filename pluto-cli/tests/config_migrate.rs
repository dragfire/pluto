//! The upgrade path a first launch advertises has to be one the next process
//! can actually walk.
//!
//! F03: startup writes the default `~/.pluto/config.toml` and *then* prints
//! "run `pluto config migrate`". Migration keyed off the config merely
//! existing, so the launch that recommended the command was the launch that
//! made it refuse. These drive real processes against an isolated `HOME`,
//! because that is the boundary the defect lives on: every step in isolation
//! looked right, and the failure was only visible across two invocations.

use std::path::Path;
use std::process::{Command, Output};

use tempfile::TempDir;

/// A legacy config with values distinguishable from every default, so
/// "imported" cannot be satisfied by the template that was already there.
const LEGACY: &str = "default_model = \"openrouter/review-legacy-model\"\n\
                      log_level = \"trace\"\n\
                      \n\
                      [tools]\n\
                      approval = \"auto_approve\"\n";

struct Install {
    home: TempDir,
    workspace: TempDir,
}

impl Install {
    /// A fresh machine: no `~/.pluto` at all, and a `pluto.toml` in the
    /// working directory left over from the older layout.
    fn with_legacy_config() -> Self {
        let home = TempDir::new().expect("home");
        let workspace = TempDir::new().expect("workspace");
        std::fs::write(workspace.path().join("pluto.toml"), LEGACY).expect("legacy config");
        Self { home, workspace }
    }

    /// One `pluto` invocation, in its own process, against this install.
    fn run(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_pluto"))
            .args(args)
            .current_dir(self.workspace.path())
            .env("HOME", self.home.path())
            // Otherwise the developer's own key leaks in and a run that should
            // stop at configuration gets further than the test intends.
            .env_remove("OPENROUTER_API_KEY")
            .output()
            .expect("pluto should be runnable")
    }

    fn config(&self) -> std::path::PathBuf {
        self.home.path().join(".pluto").join("config.toml")
    }
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

/// Provoke the startup path that samples the legacy file and writes the
/// default config. `run` needs a model it has not got, so it stops right
/// after — which is exactly the first-launch ordering under test: the config
/// is created and the notice printed before anything else can fail.
fn first_launch(install: &Install) -> Output {
    let output = install.run(&["run"]);
    assert!(
        install.config().exists(),
        "startup should have written the default config: {}",
        stderr(&output)
    );
    output
}

#[test]
fn the_migration_a_first_launch_advertises_can_be_run_by_the_next_process() {
    let install = Install::with_legacy_config();

    let launch = first_launch(&install);
    let notice = stderr(&launch);
    assert!(
        notice.contains("pluto config migrate"),
        "first launch should point at the migration: {notice}"
    );

    // Second process: the review the notice promises. It must show the legacy
    // settings, not refuse because the first process wrote a config.
    let review = install.run(&["config", "migrate"]);
    let shown = stdout(&review);
    assert!(
        review.status.success(),
        "review refused: {}{shown}",
        stderr(&review)
    );
    assert!(
        shown.contains("tools.approval = \"auto_approve\""),
        "the review should show what the import would grant: {shown}"
    );
    assert!(
        shown.contains("Re-run with --yes"),
        "the review should say how to accept: {shown}"
    );
    // Showing is not importing.
    assert_eq!(
        std::fs::read_to_string(install.config()).expect("config"),
        pluto_cli::config::DEFAULT_CONFIG,
        "an unconfirmed review must not import"
    );

    // Third process: the confirmed import.
    let confirmed = install.run(&["config", "migrate", "--yes"]);
    assert!(
        confirmed.status.success(),
        "confirmed migration failed: {}{}",
        stderr(&confirmed),
        stdout(&confirmed)
    );
    assert_eq!(
        std::fs::read_to_string(install.config()).expect("config"),
        LEGACY,
        "the legacy values should now be the global config"
    );
}

#[test]
fn a_config_the_user_has_edited_is_never_overwritten_by_a_migration() {
    let install = Install::with_legacy_config();
    first_launch(&install);

    // The user picked a model in the TUI, or opened the file and typed. Either
    // way the config is now theirs, and the legacy import would discard it.
    let edited = format!(
        "{}\ndefault_model = \"openrouter/review-chosen-model\"\n",
        pluto_cli::config::DEFAULT_CONFIG
    );
    std::fs::write(install.config(), &edited).expect("edit the config");

    let refused = install.run(&["config", "migrate", "--yes"]);
    assert!(
        !refused.status.success(),
        "migrating over an edited config must fail: {}",
        stdout(&refused)
    );
    let message = stderr(&refused);
    assert!(
        message.contains("already has settings"),
        "the refusal should say why: {message}"
    );
    assert!(
        message.contains("by hand"),
        "the refusal should say what to do instead: {message}"
    );
    assert_eq!(
        std::fs::read_to_string(install.config()).expect("config"),
        edited,
        "the refusal must leave the user's config untouched"
    );

    // And a later launch stops nagging: the migration is genuinely closed now,
    // so pointing at it would be the F03 shape in reverse.
    let relaunch = install.run(&["run"]);
    assert!(
        !stderr(&relaunch).contains("pluto config migrate"),
        "an edited config should end the migration notice: {}",
        stderr(&relaunch)
    );
}

/// The no-legacy case still reports the right reason. Collapsing both
/// conditions into one `None` is what told a user standing next to their
/// `pluto.toml` that there was nothing to migrate.
#[test]
fn a_missing_legacy_file_is_reported_as_such_not_as_an_existing_config() {
    let home = TempDir::new().expect("home");
    let workspace = TempDir::new().expect("workspace");
    let install = Install { home, workspace };
    assert!(!Path::new(&install.workspace.path().join("pluto.toml")).exists());

    let output = install.run(&["config", "migrate"]);
    let message = stderr(&output);
    assert!(!output.status.success(), "{}", stdout(&output));
    assert!(message.contains("no pluto.toml"), "{message}");
}
