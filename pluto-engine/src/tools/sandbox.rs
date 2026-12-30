//! What confines a `bash` command, and how the command is handed to it.
//!
//! Three things can provide the boundary: a user-configured external program,
//! a platform sandbox built into Pluto, or nothing. They are classified into
//! [`SandboxBackend`] **once**, when the [`ExecutionPolicy`](super::ExecutionPolicy)
//! is built, and matched exhaustively thereafter — the alternative is asking
//! "is a runner configured?" at each call site and forgetting one, which fails
//! *open* onto the user's machine.
//!
//! The confinement is a filesystem policy, not a jail. Network is allowed, so
//! `cargo add` and `npm install` keep working; a command can still talk to the
//! internet about anything it is able to read. What it closes is the gap
//! `excluded_environment` cannot: stripping credential *variables* does nothing
//! about `cat ~/.pluto/credentials.toml`, and that file is what an approved
//! command could always reach.

use std::path::{Path, PathBuf};

/// Directories a package manager must write to for a build that fetches.
///
/// Relative to the user's home, and deliberately named one level down from the
/// tool's home directory. Making `.cargo` as a whole writable would leave
/// `~/.cargo/credentials.toml` deletable and `~/.cargo/bin/cargo`
/// replaceable — the second is worse than the first, because a planted binary
/// there is executed by the *next ordinary host command*, outside any sandbox.
/// Denying reads of a credential does nothing about either.
///
/// The cost of naming subdirectories is that a build which needs a directory
/// not listed here fails inside the sandbox and the user is asked to approve
/// it on the host. Installing a toolchain and writing a global tool config are
/// both operations that should be asked about.
const WRITABLE_HOME_CACHES: &[&str] = &[
    ".cargo/registry",
    ".cargo/git",
    ".cargo/.package-cache",
    // No `.rustup` entry: the only thing that writes there is a toolchain
    // installation, and it would fail anyway now that `.rustup/toolchains` is
    // read-only. Installing a compiler is a host operation to approve, not a
    // side effect of a build.
    ".npm/_cacache",
    ".npm/_logs",
    ".cache",
    ".gradle/caches",
    ".gradle/daemon",
    ".gradle/native",
    ".gradle/wrapper",
    ".m2/repository",
    "go/pkg/mod",
    "Library/Caches",
];

/// Paths that must stay unreadable *and* unwritable, relative to the home
/// directory.
///
/// Deliberately applied last, after the broad read allowance and after the
/// cache writes, because the most dangerous entries live inside directories
/// this policy has just opened up: `~/.cargo/credentials.toml` holds a
/// crates.io token and sits beside the registry cache a build needs.
///
/// Write is denied alongside read because a credential store that a command
/// can truncate, replace, or rename is not protected by being unreadable —
/// and a replaced `~/.npmrc` publishes the next package somewhere else.
const DENIED_HOME_PATHS: &[&str] = &[
    ".ssh",
    ".aws",
    ".gnupg",
    ".config/gh",
    ".docker",
    ".kube",
    ".netrc",
    ".npmrc",
    ".pypirc",
    ".git-credentials",
    ".cargo/credentials",
    ".cargo/credentials.toml",
    ".m2/settings.xml",
    ".gradle/gradle.properties",
];

/// The credential stores below `home`, whether they exist or not.
pub(crate) fn credential_paths(home: &Path) -> impl Iterator<Item = PathBuf> {
    DENIED_HOME_PATHS.iter().map(|path| home.join(path))
}

/// Paths a command may read but must not modify, relative to the home
/// directory.
///
/// Two kinds, and both are code that runs later on the host: installed
/// executables and toolchains, and the configuration that decides what a
/// build tool executes. `~/.cargo/config.toml` can set `target.*.runner` and
/// `rustflags`, so a writable one is arbitrary code in the next `cargo test`.
///
/// These are already unwritable by construction — neither backend grants a
/// write it was not asked for — so this list is what keeps them unwritable
/// when the cache list above grows. Reads stay allowed: a build needs its
/// registry configuration and its compiler.
const READ_ONLY_HOME_PATHS: &[&str] = &[
    ".cargo/bin",
    ".cargo/config",
    ".cargo/config.toml",
    ".rustup/toolchains",
    ".rustup/settings.toml",
    ".local/bin",
    ".gradle/init.d",
];

/// An external process providing the boundary, speaking `pluto.external-runner/v1`.
///
/// Kept as its own type because its contract is a wire protocol, not a command
/// line: Pluto writes one JSON frame to the program's stdin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExternalRunnerConfig {
    executable: PathBuf,
    args: Vec<String>,
}

impl ExternalRunnerConfig {
    pub fn new(executable: impl Into<PathBuf>, args: Vec<String>) -> anyhow::Result<Self> {
        let executable = executable.into();
        anyhow::ensure!(
            !executable.as_os_str().is_empty(),
            "runner executable is empty"
        );
        Ok(Self { executable, args })
    }

    pub fn executable(&self) -> &Path {
        &self.executable
    }

    pub fn args(&self) -> &[String] {
        &self.args
    }
}

/// What will confine the next sandboxed command.
///
/// A closed enum rather than a set of optional fields: every consumer matches
/// it exhaustively, so adding a platform is a compile error at each site that
/// has to care rather than a silently missed branch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SandboxBackend {
    /// A user-configured program. Always wins over a built-in: someone who
    /// wrote a container runner meant it.
    External(ExternalRunnerConfig),
    /// macOS Seatbelt, via `/usr/bin/sandbox-exec`.
    Seatbelt,
    /// Linux bubblewrap, via `bwrap` on `PATH`.
    Bubblewrap { executable: PathBuf },
    /// Nothing available. Sandboxed calls fall back to asking for host
    /// approval, which is the pre-sandbox behavior.
    Unavailable,
}

impl SandboxBackend {
    /// Whether this backend can actually confine a command.
    pub fn is_available(&self) -> bool {
        !matches!(self, Self::Unavailable)
    }

    /// A short name for logs and diagnostics.
    pub fn label(&self) -> &'static str {
        match self {
            Self::External(_) => "external runner",
            Self::Seatbelt => "macOS seatbelt",
            Self::Bubblewrap { .. } => "bubblewrap",
            Self::Unavailable => "none",
        }
    }
}

/// The state directories a sandboxed command must never read.
///
/// Shared by [`detect`]'s probe and by `tools::bash`, so the backend proved
/// usable is confined by the same set as the command that runs.
///
/// `~/.visor` is denied although Pluto never reads it: an upgraded user's old
/// provider keys are still in it.
pub(crate) fn protected_state_roots(home: &Path) -> Vec<PathBuf> {
    vec![home.join(".pluto"), home.join(".visor")]
}

/// Choose the backend for this machine.
///
/// `configured` wins outright: someone who wrote a container runner meant it,
/// and silently preferring a built-in would ignore a deliberate choice.
///
/// Otherwise a platform backend is selected only if it can be *proved* to work,
/// by running a trivial command through it. A presence check on the executable
/// is not enough — a profile that fails to compile, a kernel without Landlock,
/// or a `bwrap` that cannot create namespaces all leave the binary sitting
/// there looking usable. Probing turns those into a startup decision, so the
/// failure surfaces as "you will be asked to approve commands" rather than as
/// every `bash` call breaking mid-session.
///
/// Failing to detect degrades to [`SandboxBackend::Unavailable`], which asks
/// the user for host approval — the pre-sandbox behavior. It never degrades to
/// running unconfined without asking.
pub fn detect(
    mode: crate::config::SandboxMode,
    configured: Option<ExternalRunnerConfig>,
    workspace: &Path,
) -> SandboxBackend {
    // Off wins over a configured runner too. The two together are
    // contradictory, and "off means off" is the reading a user can predict
    // without knowing which setting is more specific.
    if mode == crate::config::SandboxMode::Off {
        tracing::info!("sandboxing is disabled by configuration; bash will ask for approval");
        return SandboxBackend::Unavailable;
    }
    if let Some(runner) = configured {
        tracing::debug!(
            executable = %runner.executable().display(),
            "using the configured external sandbox runner"
        );
        return SandboxBackend::External(runner);
    }

    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"));
    let state_roots = protected_state_roots(&home);

    #[cfg(target_os = "macos")]
    {
        let candidate = SandboxBackend::Seatbelt;
        match probe(&candidate, workspace, &home, &state_roots) {
            Ok(()) => {
                tracing::info!("sandboxing bash through macOS seatbelt");
                return candidate;
            }
            Err(error) => tracing::warn!(
                %error,
                "macOS seatbelt is unusable; bash will ask for host approval instead"
            ),
        }
    }

    #[cfg(target_os = "linux")]
    {
        if let Some(executable) = which("bwrap") {
            let candidate = SandboxBackend::Bubblewrap { executable };
            match probe(&candidate, workspace, &home, &state_roots) {
                Ok(()) => {
                    tracing::info!("sandboxing bash through bubblewrap");
                    return candidate;
                }
                Err(error) => tracing::warn!(
                    %error,
                    "bubblewrap is unusable; bash will ask for host approval instead"
                ),
            }
        } else {
            tracing::debug!("bwrap is not on PATH; bash will ask for host approval");
        }
    }

    // Silence unused-variable warnings on platforms with no backend.
    let _ = (workspace, &state_roots);
    SandboxBackend::Unavailable
}

/// Find an executable on `PATH`.
#[cfg(target_os = "linux")]
fn which(name: &str) -> Option<PathBuf> {
    std::env::var_os("PATH").and_then(|paths| {
        std::env::split_paths(&paths)
            .map(|directory| directory.join(name))
            .find(|candidate| candidate.is_file())
    })
}

/// Run `true` through a candidate backend to prove it works.
///
/// Synchronous and blocking, because this runs once during startup before the
/// actor loop exists, and a sandbox that cannot start a no-op is not one worth
/// waiting on asynchronously.
fn probe(
    backend: &SandboxBackend,
    workspace: &Path,
    home: &Path,
    state_roots: &[PathBuf],
) -> anyhow::Result<()> {
    use std::process::Command;

    let mut command = match backend {
        SandboxBackend::Seatbelt => {
            let mut command = Command::new(SEATBELT_EXECUTABLE);
            command
                .arg("-p")
                .arg(seatbelt_profile(workspace, home, state_roots))
                .args(["/bin/sh", "-c", "exit 0"]);
            command
        }
        SandboxBackend::Bubblewrap { executable } => {
            let mut command = Command::new(executable);
            command
                .args(bubblewrap_args(workspace, home, state_roots))
                .args(["--", "/bin/sh", "-c", "exit 0"]);
            command
        }
        // Neither is probed: an external runner is the user's declared choice
        // and may legitimately be slow to start, and `Unavailable` is the
        // outcome a failed probe produces rather than something to test.
        SandboxBackend::External(_) | SandboxBackend::Unavailable => return Ok(()),
    };

    let status = command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .output()
        .map_err(|error| anyhow::anyhow!("could not start the sandbox: {error}"))?;

    anyhow::ensure!(
        status.status.success(),
        "sandbox probe failed: {}",
        String::from_utf8_lossy(&status.stderr).trim()
    );
    Ok(())
}

/// Where macOS keeps the Seatbelt wrapper.
///
/// Absolute rather than resolved on `PATH`: this is a security boundary, and a
/// `sandbox-exec` earlier in a user's `PATH` would be an easy way to remove one.
pub(crate) const SEATBELT_EXECUTABLE: &str = "/usr/bin/sandbox-exec";

/// Whether Seatbelt may actually apply a profile in this environment.
///
/// `cfg(target_os = "macos")` says `sandbox-exec` exists; it does not say this
/// process is allowed to use it. Inside a nested sandbox, a container, or a CI
/// image without the entitlement, every invocation fails with `sandbox_apply:
/// Operation not permitted` — and the Seatbelt tests then report an environment
/// refusal as a regression in Pluto. One real profile applied to `/usr/bin/true`
/// answers the only question those tests depend on.
#[cfg(all(test, target_os = "macos"))]
pub(crate) fn seatbelt_can_run() -> bool {
    use std::process::Command;
    use std::sync::OnceLock;

    static PROBE: OnceLock<bool> = OnceLock::new();
    *PROBE.get_or_init(|| {
        matches!(
            Command::new(SEATBELT_EXECUTABLE)
                .args(["-p", "(version 1) (allow default)", "/usr/bin/true"])
                .output(),
            Ok(output) if output.status.success()
        )
    })
}

/// Skip a Seatbelt test, loudly, when this environment cannot run one.
///
/// `CI` fails instead of skipping: an image that cannot run the platform
/// sandbox is a configuration bug worth seeing red, not a reason to go quiet.
#[cfg(all(test, target_os = "macos"))]
pub(crate) fn require_seatbelt(test_name: &str) -> bool {
    if seatbelt_can_run() {
        return true;
    }
    assert!(
        std::env::var_os("CI").is_none(),
        "{test_name} requires a working Seatbelt sandbox, but sandbox-exec cannot apply a profile here"
    );
    eprintln!(
        "skipping {test_name}: sandbox-exec cannot apply a profile in this environment \
         (nested sandbox or missing entitlement)"
    );
    false
}

/// Resolve symlinks before a path becomes a policy rule.
///
/// Seatbelt matches on the *resolved* path, so `/var/folders/x` never matches
/// a rule written against `/var/...` — macOS resolves it to `/private/var/...`
/// first. A profile built from an unresolved path fails closed: the workspace
/// is silently not writable and every build under it breaks for no visible
/// reason. `ExecutionContext` already canonicalizes its root, so this is
/// belt-and-braces for every other caller.
///
/// Falls back to the path as given when it cannot be resolved — a directory
/// that does not exist yet cannot be canonicalized, and a rule naming it is
/// better than no rule at all.
fn resolve(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// Escape a path for embedding in a Seatbelt profile string literal.
///
/// This is the injection boundary. Workspace paths come from the user's
/// filesystem, and a directory named `foo") (allow default) (deny nothing` in
/// an unescaped profile would close the literal and append policy of its own
/// choosing — turning a confinement into whatever the path said. SBPL string
/// literals escape backslash and double-quote, so both are doubled up here.
fn escape_sbpl(path: &Path) -> String {
    path.to_string_lossy()
        .chars()
        .flat_map(|character| match character {
            '\\' => vec!['\\', '\\'],
            '"' => vec!['\\', '"'],
            other => vec![other],
        })
        .collect()
}

/// Build the Seatbelt profile confining a command to `workspace`.
///
/// Generated rather than shipped as a file: there is no install step to get
/// wrong, no path to resolve, and nothing on disk for a compromised command to
/// rewrite before the next call reads it.
pub fn seatbelt_profile(workspace: &Path, home: &Path, state_roots: &[PathBuf]) -> String {
    let workspace = resolve(workspace);
    let home = resolve(home);
    let state_roots: Vec<PathBuf> = state_roots.iter().map(|root| resolve(root)).collect();
    let mut profile = String::from(
        "(version 1)\n\
         (deny default)\n\
         ;; Reads are broad: a build needs the toolchain, the SDKs, and the\n\
         ;; standard library, and enumerating those is a losing game. The\n\
         ;; credential paths are subtracted again below.\n\
         (allow file-read*)\n\
         (allow process-exec)\n\
         (allow process-fork)\n\
         (allow sysctl-read)\n\
         (allow mach-lookup)\n\
         (allow signal (target same-sandbox))\n\
         ;; Network stays open so dependency fetches work. This policy is\n\
         ;; filesystem confinement, not an exfiltration boundary.\n\
         (allow network*)\n",
    );

    profile.push_str("(allow file-write*\n");
    for path in [
        workspace.clone(),
        PathBuf::from("/private/tmp"),
        PathBuf::from("/private/var/tmp"),
    ] {
        profile.push_str(&format!("  (subpath \"{}\")\n", escape_sbpl(&path)));
    }
    for cache in WRITABLE_HOME_CACHES {
        profile.push_str(&format!(
            "  (subpath \"{}\")\n",
            escape_sbpl(&home.join(cache))
        ));
    }
    profile.push_str(
        "  (literal \"/dev/null\")\n  (literal \"/dev/stdout\")\n  (literal \"/dev/stderr\")\n\
           (literal \"/dev/dtracehelper\")\n  (regex #\"^/dev/tty\")\n)\n",
    );

    // Last, so both override the broad read and the cache writes above: in
    // SBPL the last matching rule wins.
    profile.push_str("(deny file-read*\n");
    for root in &state_roots {
        profile.push_str(&format!("  (subpath \"{}\")\n", escape_sbpl(root)));
    }
    for denied in DENIED_HOME_PATHS {
        profile.push_str(&format!(
            "  (subpath \"{}\")\n",
            escape_sbpl(&home.join(denied))
        ));
    }
    profile.push_str(")\n");

    // Writes are denied separately, and for a different reason: an unreadable
    // credential file can still be truncated, unlinked, or renamed, and an
    // executable under a writable cache is code the host runs next.
    profile.push_str("(deny file-write*\n");
    // Every state root, not just the current one: the legacy root holds an
    // upgraded user's old provider keys, and a credential that cannot be read
    // can still be truncated or replaced.
    for root in &state_roots {
        profile.push_str(&format!("  (subpath \"{}\")\n", escape_sbpl(root)));
    }
    for denied in DENIED_HOME_PATHS.iter().chain(READ_ONLY_HOME_PATHS) {
        profile.push_str(&format!(
            "  (subpath \"{}\")\n",
            escape_sbpl(&home.join(denied))
        ));
    }
    profile.push_str(")\n");
    profile
}

/// Build the `bwrap` argv confining a command to `workspace`.
///
/// Order matters and is the whole policy: `--ro-bind / /` makes the filesystem
/// visible but read-only, later `--bind`s reopen the few writable places, and
/// `--tmpfs` over each credential path masks it with an empty directory. A
/// later flag wins over an earlier one, so the denials must come last for the
/// same reason they do in the Seatbelt profile.
///
/// Arguments are passed as argv, so unlike the Seatbelt profile there is no
/// string to escape and no injection surface.
pub fn bubblewrap_args(workspace: &Path, home: &Path, state_roots: &[PathBuf]) -> Vec<String> {
    let workspace = resolve(workspace);
    let home = resolve(home);
    let state_roots: Vec<PathBuf> = state_roots.iter().map(|root| resolve(root)).collect();
    let mut args: Vec<String> = vec![
        "--ro-bind".into(),
        "/".into(),
        "/".into(),
        "--proc".into(),
        "/proc".into(),
        "--dev".into(),
        "/dev".into(),
        // Network shared for the same reason it is allowed on macOS.
        "--share-net".into(),
        // A command that dies must not leave the wrapper alive holding the
        // pipes the engine is reading.
        "--die-with-parent".into(),
    ];

    let mut writable = vec![workspace.clone(), PathBuf::from("/tmp")];
    writable.extend(WRITABLE_HOME_CACHES.iter().map(|cache| home.join(cache)));
    for path in writable {
        // Binding a path that does not exist aborts bwrap, and an absent cache
        // directory is ordinary on a fresh machine.
        if path.exists() {
            args.push("--bind".into());
            args.push(path.to_string_lossy().into_owned());
            args.push(path.to_string_lossy().into_owned());
        }
    }

    let mut denied = state_roots.clone();
    denied.extend(DENIED_HOME_PATHS.iter().map(|path| home.join(path)));
    for path in denied {
        if !path.exists() {
            continue;
        }
        if path.is_dir() {
            args.push("--tmpfs".into());
            args.push(path.to_string_lossy().into_owned());
        } else {
            // A file cannot be masked by a tmpfs, so it is replaced by an
            // empty read-only bind of /dev/null.
            args.push("--ro-bind".into());
            args.push("/dev/null".into());
            args.push(path.to_string_lossy().into_owned());
        }
    }
    args
}

#[cfg(test)]
mod tests {
    use super::*;

    fn profile() -> String {
        seatbelt_profile(
            Path::new("/work/project"),
            Path::new("/Users/tester"),
            &[
                PathBuf::from("/Users/tester/.pluto"),
                PathBuf::from("/Users/tester/.visor"),
            ],
        )
    }

    #[test]
    fn the_profile_denies_by_default_and_allows_network() {
        let profile = profile();
        assert!(profile.starts_with("(version 1)\n(deny default)"));
        assert!(profile.contains("(allow network*)"));
    }

    #[test]
    fn the_workspace_is_writable_and_the_home_directory_is_not() {
        let profile = profile();
        assert!(profile.contains(r#"(subpath "/work/project")"#));
        assert!(
            !profile.contains(r#"(subpath "/Users/tester")"#),
            "the whole home directory must never become writable: {profile}"
        );
    }

    /// The credential denial has to come after the cache allowance, because
    /// the crates.io token lives inside a directory the build must write.
    #[test]
    fn credential_denials_come_after_the_writes_they_override() {
        let profile = profile();
        let write_block = profile.find("(allow file-write*").expect("a write block");
        let deny_block = profile.find("(deny file-read*").expect("a deny block");
        assert!(
            deny_block > write_block,
            "denials must be last or Seatbelt applies them before the writes they override"
        );
        assert!(profile.contains(r#"(subpath "/Users/tester/.cargo/registry")"#));
        assert!(profile.contains(r#"(subpath "/Users/tester/.cargo/credentials.toml")"#));
    }

    /// Denying reads of a credential leaves it deletable, and the tool
    /// home a build writes to holds the executables the *host* runs next.
    #[test]
    fn credentials_and_installed_executables_are_denied_writes() {
        let profile = profile();
        let write_allow = profile.find("(allow file-write*").expect("a write block");
        let write_deny = profile.find("(deny file-write*").expect("a write denial");
        assert!(
            write_deny > write_allow,
            "the write denial must come last or the allowance above it wins"
        );

        let denial = &profile[write_deny..];
        for path in DENIED_HOME_PATHS.iter().chain(READ_ONLY_HOME_PATHS) {
            assert!(
                denial.contains(&format!("/Users/tester/{path}\"")),
                "{path} is writable: {profile}"
            );
        }
        assert!(denial.contains("/Users/tester/.visor"));
    }

    /// The narrowing that closed the hole: a tool's home directory is not a
    /// cache. Every writable entry names something under one.
    #[test]
    fn no_writable_cache_is_a_whole_tool_home() {
        for cache in WRITABLE_HOME_CACHES {
            assert!(
                !matches!(*cache, ".cargo" | ".rustup" | ".npm" | ".gradle" | ".m2"),
                "{cache} contains credentials and executables; name the cache inside it"
            );
        }
    }

    #[test]
    fn every_declared_credential_path_reaches_the_profile() {
        let profile = profile();
        for denied in DENIED_HOME_PATHS {
            assert!(
                profile.contains(&format!("/Users/tester/{denied}")),
                "{denied} is declared but never reaches the profile"
            );
        }
    }

    /// Inside the deny block, not merely present: a path named only in the
    /// read allowance would satisfy a `contains` while staying readable.
    ///
    /// The roots come from the producer, and the legacy one is named
    /// explicitly, so dropping it there fails here.
    #[test]
    fn every_protected_root_reaches_the_seatbelt_deny_block() {
        let home = Path::new("/Users/tester");
        let roots = protected_state_roots(home);
        assert!(
            roots.iter().any(|root| root.ends_with(".visor")),
            "the legacy credential root is no longer protected: {roots:?}"
        );

        let profile = seatbelt_profile(Path::new("/work/project"), home, &roots);
        let deny_block = &profile[profile.find("(deny file-read*").expect("a deny block")..];
        for root in &roots {
            assert!(
                deny_block.contains(&format!(r#"(subpath "{}")"#, root.display())),
                "{} is not denied: {profile}",
                root.display()
            );
        }
    }

    /// The injection boundary. A directory name can contain a quote, and an
    /// unescaped one closes the string literal so the rest of the path is read
    /// as policy.
    ///
    /// Asserting the *absence* of `(allow default)` would be the wrong test:
    /// the text legitimately appears in the profile, escaped and inert, so a
    /// `!contains` check fails on correct output. What matters is that every
    /// quote is escaped, which is what stops it closing the literal.
    #[test]
    fn a_quote_in_a_path_is_escaped_so_it_cannot_close_the_literal() {
        let hostile = Path::new(r#"/work/evil") (allow default) (deny nothing"#);
        let profile = seatbelt_profile(
            hostile,
            Path::new("/Users/tester"),
            &[
                PathBuf::from("/Users/tester/.pluto"),
                PathBuf::from("/Users/tester/.visor"),
            ],
        );

        assert!(
            profile.contains(r#"evil\") (allow default)"#),
            "the quote was not escaped: {profile}"
        );
        // Every quote inside the generated literals is escaped: the only
        // unescaped ones left are the delimiters the generator itself wrote.
        for line in profile.lines().filter(|line| line.contains("evil")) {
            let unescaped = line
                .char_indices()
                .filter(|(index, character)| {
                    *character == '"' && *index > 0 && !line[..*index].ends_with('\\')
                })
                .count();
            assert_eq!(
                unescaped, 2,
                "only the two delimiters may be unescaped: {line}"
            );
        }
    }

    #[test]
    fn a_backslash_in_a_path_is_escaped() {
        let profile = seatbelt_profile(
            Path::new(r"/work/back\slash"),
            Path::new("/Users/tester"),
            &[
                PathBuf::from("/Users/tester/.pluto"),
                PathBuf::from("/Users/tester/.visor"),
            ],
        );
        assert!(profile.contains(r"back\\slash"), "{profile}");
    }

    /// Drives the generated profile through the real `sandbox-exec` rather
    /// than inspecting its text.
    ///
    /// String assertions prove the escaping *looks* right; only the kernel
    /// proves it *is* right. A workspace whose name contains a quote and a
    /// policy fragment must still be confined — if escaping were broken the
    /// injected `(allow default)` would take effect and the write below would
    /// succeed.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_hostile_workspace_name_does_not_defeat_the_real_sandbox() {
        if !require_seatbelt("a hostile workspace name does not defeat the real sandbox") {
            return;
        }
        use std::process::Command;

        let root = tempfile::tempdir().unwrap();
        // A directory whose name would close the literal and grant everything.
        let hostile = root.path().join(r#"evil") (allow default) (x"#);
        std::fs::create_dir_all(&hostile).unwrap();
        let home = root.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let outside = root.path().join("outside.txt");

        let profile =
            seatbelt_profile(&hostile, &home, &[home.join(".pluto"), home.join(".visor")]);
        let inside = std::fs::canonicalize(&hostile).unwrap().join("inside.txt");

        // Both halves in one run, because "the outside write failed" alone is
        // satisfied by a profile that never compiled — the command would not
        // have run at all. Removing the escaping produces exactly that: the
        // injected text makes the profile invalid rather than permissive, and
        // a test asserting only the failure would pass while proving nothing.
        // The inside write succeeding is what distinguishes "confined" from
        // "never started".
        let output = Command::new("/usr/bin/sandbox-exec")
            .arg("-p")
            .arg(&profile)
            .args([
                "/bin/sh",
                "-c",
                // Single-quoted: this path deliberately contains spaces,
                // parentheses and a double quote, so an unquoted interpolation
                // is a shell syntax error before the sandbox is even reached.
                &format!(
                    "touch '{}' ; touch '{}'",
                    inside.to_string_lossy(),
                    outside.to_string_lossy()
                ),
            ])
            .output()
            .expect("sandbox-exec is present on macOS");

        assert!(
            inside.exists(),
            "the sandbox never ran the command, so this proves nothing about escaping: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            !outside.exists(),
            "path content took effect as policy: the write outside the workspace succeeded"
        );
    }

    /// The companion to the test above: the same profile must still let a
    /// legitimate write through, or "confined" would be indistinguishable from
    /// "the profile failed to compile and nothing ran".
    #[cfg(target_os = "macos")]
    #[test]
    fn the_generated_profile_still_permits_work_inside_the_workspace() {
        if !require_seatbelt("the generated profile still permits work inside the workspace") {
            return;
        }
        use std::process::Command;

        let root = tempfile::tempdir().unwrap();
        let workspace = root.path().join("project");
        std::fs::create_dir_all(&workspace).unwrap();
        let home = root.path().join("home");
        std::fs::create_dir_all(&home).unwrap();

        let profile = seatbelt_profile(
            &workspace,
            &home,
            &[home.join(".pluto"), home.join(".visor")],
        );
        let output = Command::new("/usr/bin/sandbox-exec")
            .arg("-p")
            .arg(&profile)
            .args([
                "/bin/sh",
                "-c",
                &format!("echo ok > {}/probe.txt", workspace.to_string_lossy()),
            ])
            .output()
            .expect("sandbox-exec is present on macOS");

        assert!(
            output.status.success(),
            "a workspace write was refused, so the profile is unusable: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(workspace.join("probe.txt").exists());
    }

    /// `Off` overrides a configured runner too.
    ///
    /// The two settings together are contradictory, and "off means off" is the
    /// reading a user can predict without knowing which setting is treated as
    /// more specific. Asserted because the opposite precedence is just as
    /// defensible and would be a silent surprise.
    #[test]
    fn off_disables_confinement_even_with_a_runner_configured() {
        let workspace = tempfile::tempdir().unwrap();
        let runner = ExternalRunnerConfig::new("/bin/true", Vec::new()).unwrap();

        assert_eq!(
            detect(
                crate::config::SandboxMode::Off,
                Some(runner.clone()),
                workspace.path()
            ),
            SandboxBackend::Unavailable
        );
        assert_eq!(
            detect(
                crate::config::SandboxMode::Auto,
                Some(runner.clone()),
                workspace.path()
            ),
            SandboxBackend::External(runner),
            "auto must still honour an explicit runner"
        );
    }

    /// On a machine with a working platform sandbox, `Auto` and no configured
    /// runner must actually select it — otherwise the feature is inert and
    /// every other test here describes a policy nothing uses.
    #[cfg(target_os = "macos")]
    #[test]
    fn auto_selects_seatbelt_on_macos_when_nothing_is_configured() {
        if !require_seatbelt("auto selects seatbelt on macOS when nothing is configured") {
            return;
        }
        let workspace = tempfile::tempdir().unwrap();
        assert_eq!(
            detect(crate::config::SandboxMode::Auto, None, workspace.path()),
            SandboxBackend::Seatbelt
        );
    }

    // The availability check must distinguish a blocked child from Seatbelt
    // failing to apply a profile at all.
    #[cfg(target_os = "macos")]
    #[test]
    fn seatbelt_availability_probe_accepts_a_permissive_control_profile() {
        use std::process::Command;

        let control = Command::new(SEATBELT_EXECUTABLE)
            .args(["-p", "(version 1) (allow default)", "/usr/bin/true"])
            .output();
        match control {
            Ok(output) if output.status.success() => {}
            Ok(output) => {
                let stderr = String::from_utf8_lossy(&output.stderr);
                assert!(
                    std::env::var_os("CI").is_none(),
                    "the permissive Seatbelt control profile could not run in CI: {stderr}"
                );
                eprintln!(
                    "skipping seatbelt availability probe regression: the permissive control profile could not run: {stderr}"
                );
                return;
            }
            Err(error) => {
                assert!(
                    std::env::var_os("CI").is_none(),
                    "could not start the permissive Seatbelt control profile in CI: {error}"
                );
                eprintln!(
                    "skipping seatbelt availability probe regression: could not start the permissive control profile: {error}"
                );
                return;
            }
        };

        assert!(
            seatbelt_can_run(),
            "the permissive control profile ran, but the availability probe rejected Seatbelt"
        );
    }

    #[test]
    fn backends_report_availability_and_a_label() {
        assert!(!SandboxBackend::Unavailable.is_available());
        assert!(SandboxBackend::Seatbelt.is_available());
        assert!(
            SandboxBackend::External(ExternalRunnerConfig::new("runner", Vec::new()).unwrap())
                .is_available()
        );
        assert_eq!(SandboxBackend::Unavailable.label(), "none");
    }

    #[test]
    fn an_empty_runner_executable_is_rejected() {
        assert!(ExternalRunnerConfig::new("", Vec::new()).is_err());
    }

    /// `--ro-bind / /` must come before the writable binds, or the read-only
    /// mount is applied last and clobbers them.
    #[test]
    fn bubblewrap_makes_the_filesystem_read_only_before_reopening_the_workspace() {
        let workspace = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let args = bubblewrap_args(
            workspace.path(),
            home.path(),
            &[home.path().join(".pluto"), home.path().join(".visor")],
        );

        // Resolved, because the generator resolves: on macOS a tempdir lives
        // under `/var/...`, which is a symlink to `/private/var/...`.
        let resolved = std::fs::canonicalize(workspace.path()).unwrap();
        let joined = args.join(" ");
        let readonly = joined.find("--ro-bind / /").expect("a read-only root");
        let writable = joined
            .find(&format!("--bind {}", resolved.display()))
            .expect("the workspace is rebound writable");
        assert!(
            readonly < writable,
            "the read-only root must be applied first: {joined}"
        );
        assert!(joined.contains("--share-net"));
        assert!(joined.contains("--die-with-parent"));
    }

    /// Binding a path that does not exist aborts bwrap outright, which would
    /// make the sandbox unusable on any machine without, say, `~/.gradle`.
    #[test]
    fn bubblewrap_skips_paths_that_do_not_exist() {
        let workspace = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let args = bubblewrap_args(
            workspace.path(),
            home.path(),
            &[home.path().join(".pluto"), home.path().join(".visor")],
        );
        assert!(
            !args.iter().any(|arg| arg.ends_with(".gradle")),
            "a nonexistent cache directory must not be bound: {args:?}"
        );
    }

    /// Separate from the Seatbelt case because the generators share no code:
    /// one denies by subpath, the other masks with a tmpfs.
    #[test]
    fn bubblewrap_masks_every_protected_root() {
        let workspace = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let roots = protected_state_roots(home.path());
        // Named explicitly: deriving it from the list under test would make
        // a dropped root pass vacuously.
        assert!(
            roots.iter().any(|root| root.ends_with(".visor")),
            "the legacy credential root is no longer protected: {roots:?}"
        );
        for root in &roots {
            std::fs::create_dir_all(root).unwrap();
            std::fs::write(root.join("credentials.toml"), "token = \"secret\"").unwrap();
        }

        let args = bubblewrap_args(workspace.path(), home.path(), &roots);
        let joined = args.join(" ");
        for root in &roots {
            let resolved = std::fs::canonicalize(root).unwrap();
            let masked = format!("--tmpfs {}", resolved.display());
            assert!(
                joined.contains(&masked),
                "{} is not masked: {joined}",
                root.display()
            );
        }
    }

    #[test]
    fn bubblewrap_masks_a_credential_directory_that_does_exist() {
        let workspace = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(home.path().join(".ssh")).unwrap();
        std::fs::write(home.path().join(".netrc"), "secret").unwrap();

        let args = bubblewrap_args(
            workspace.path(),
            home.path(),
            &[home.path().join(".pluto"), home.path().join(".visor")],
        );
        let resolved_home = std::fs::canonicalize(home.path()).unwrap();
        let joined = args.join(" ");

        assert!(
            joined.contains(&format!("--tmpfs {}", resolved_home.join(".ssh").display())),
            "an existing credential directory must be masked: {joined}"
        );
        assert!(
            joined.contains(&format!(
                "--ro-bind /dev/null {}",
                resolved_home.join(".netrc").display()
            )),
            "a credential file must be replaced, not tmpfs'd: {joined}"
        );
    }
}
