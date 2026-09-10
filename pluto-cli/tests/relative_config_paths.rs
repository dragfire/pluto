//! F05, at the CLI's config-creation entry point.
//!
//! `Path::new("config.toml").parent()` is `Some("")`, not `None`, so the
//! `"."` fallback never ran and the empty path reached `fs::metadata`, which
//! fails `NotFound` however writable the working directory is. Every fixture
//! for `ensure_config_file` passed an absolute path, so none of them could
//! see it.
//!
//! Its own test binary because it moves the *process* working directory, and
//! `pluto-cli`'s lib tests run in parallel in one process where several build
//! an `ExecutionContext` from `current_dir()`. Coordinating that with a mutex
//! would only cover the tests that opted in.

use std::path::Path;

use tempfile::TempDir;
use pluto_cli::config::ensure_config_file;

/// Restores the working directory even if the assertions panic, so a failure
/// here cannot leave the rest of the binary running somewhere unexpected.
struct WorkingDirectory(std::path::PathBuf);

impl WorkingDirectory {
    fn set(next: &Path) -> Self {
        let previous = std::env::current_dir().expect("cwd");
        std::env::set_current_dir(next).expect("set cwd");
        Self(previous)
    }
}

impl Drop for WorkingDirectory {
    fn drop(&mut self) {
        let _ = std::env::set_current_dir(&self.0);
    }
}

#[test]
fn relative_config_names_are_created_rather_than_erroring() {
    let directory = TempDir::new().expect("tempdir");
    std::fs::create_dir(directory.path().join("nested")).expect("nested");
    let _cwd = WorkingDirectory::set(directory.path());

    for name in ["bare.toml", "./dotted.toml", "nested/deeper.toml"] {
        let created = ensure_config_file(name)
            .unwrap_or_else(|error| panic!("ensure_config_file({name}): {error:#}"));
        assert!(created, "{name} should have been created");
        assert!(Path::new(name).exists(), "{name} is missing");
        // Second call on the same path is the already-exists branch, not a
        // second write.
        assert!(!ensure_config_file(name).expect("second call"), "{name}");
    }
}

/// The absolute case still works — the normalization must not be a fix that
/// only moves the failure.
#[test]
fn an_absolute_config_path_is_still_created() {
    let directory = TempDir::new().expect("tempdir");
    let path = directory.path().join("deep").join("config.toml");

    assert!(ensure_config_file(&path).expect("create"));
    assert!(path.exists());
}
