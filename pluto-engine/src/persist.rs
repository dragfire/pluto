//! Durable, exclusive updates to the files Pluto keeps in `~/.pluto`.
//!
//! Config, credentials, state and the model cache are all read-modify-write
//! files that two Pluto processes can reach at once. `fs::write` on any of
//! them truncates first, so a crash between the truncate and the write leaves
//! the file Pluto cannot start without empty; and two processes changing
//! different keys each write back what they read, so the later one silently
//! discards the other's change.
//!
//! Atomic rename fixes the first and not the second. This module has both:
//! [`update`] holds a lock file across read, edit, and rename, so a concurrent
//! writer waits and then re-reads. [`write_atomic`] is the rename half alone,
//! for state that is regenerated rather than merged.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

/// An exclusive lock on the sidecar of one state file.
///
/// The lock is on `<path>.lock`, not on the file itself: the file is replaced
/// by rename, so a lock held on it would be a lock on an inode that no longer
/// has the name. The sidecar is created once and never replaced.
#[derive(Debug)]
pub struct FileLock {
    #[allow(dead_code, reason = "the lock is released when the file closes")]
    file: File,
    path: PathBuf,
}

impl FileLock {
    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// Take the exclusive lock guarding `path`, blocking until it is free.
///
/// On a platform without `flock` this succeeds without locking: the caller
/// still gets atomic replacement, and the lost-update window is documented
/// rather than silently assumed away.
pub fn lock(path: &Path) -> io::Result<FileLock> {
    let lock_path = lock_path(path);
    if let Some(parent) = lock_path.parent() {
        create_private_dir(parent)?;
    }
    let file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&lock_path)?;
    #[cfg(unix)]
    {
        use std::os::unix::io::AsRawFd;
        // SAFETY: `file` owns the descriptor for the whole call.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(FileLock {
        file,
        path: lock_path,
    })
}

fn lock_path(path: &Path) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(".lock");
    path.with_file_name(name)
}

/// Read `path`, apply `edit`, and write the result back — all under the lock.
///
/// `edit` receives the current contents, or an empty string when the file does
/// not exist yet. Reading *inside* the lock is the point: a caller that read
/// first and locked second would still be merging into a stale copy.
pub fn update<E>(path: &Path, edit: impl FnOnce(&str) -> Result<String, E>) -> Result<(), E>
where
    E: From<io::Error>,
{
    let _guard = lock(path)?;
    let current = match fs::read_to_string(path) {
        Ok(current) => current,
        Err(error) if error.kind() == io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(error.into()),
    };
    let updated = edit(&current)?;
    write_atomic(path, updated.as_bytes(), preserved_mode(path))?;
    Ok(())
}

/// The mode to give the replacement, so an owner-only file stays owner-only.
///
/// A replaced file gets the temporary file's mode, not the old file's, which
/// is how an atomic write can quietly widen permissions on a config the user
/// had restricted.
#[cfg(unix)]
fn preserved_mode(path: &Path) -> Option<u32> {
    use std::os::unix::fs::PermissionsExt;
    fs::metadata(path)
        .ok()
        .map(|metadata| metadata.permissions().mode() & 0o777)
}

#[cfg(not(unix))]
fn preserved_mode(_path: &Path) -> Option<u32> {
    None
}

/// Replace `path` with `contents`, atomically and durably.
///
/// The temporary file is created in the destination directory so the rename
/// stays within one filesystem, its mode is set before the contents are
/// written rather than after, and the parent directory is fsynced after the
/// rename so the new name survives a power loss as well as the new bytes do.
pub fn write_atomic(path: &Path, contents: &[u8], mode: Option<u32>) -> io::Result<()> {
    let directory = path.parent().unwrap_or_else(|| Path::new("."));
    create_private_dir(directory)?;
    let temporary = tempfile::NamedTempFile::new_in(directory)?;
    #[cfg(unix)]
    if let Some(mode) = mode {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(temporary.path(), fs::Permissions::from_mode(mode))?;
    }
    #[cfg(not(unix))]
    let _ = mode;

    let mut file = temporary.reopen()?;
    file.write_all(contents)?;
    file.sync_all()?;
    temporary.persist(path).map_err(|error| error.error)?;
    #[cfg(unix)]
    File::open(directory).and_then(|handle| handle.sync_all())?;
    Ok(())
}

/// Create — or narrow — a directory that only its owner can enter.
///
/// `~/.pluto` holds credentials, transcripts and logs. Created with the
/// process umask it is world-readable on an ordinary system, and the files
/// beneath it are only as private as the walk to them.
pub fn create_private_dir(path: &Path) -> io::Result<()> {
    fs::create_dir_all(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // Narrowed even when the directory already exists: an install created
        // by an older version, or under a permissive umask, is exactly the
        // case that leaves credentials readable, and it is the case that
        // never gets fixed if creation is the only moment this runs.
        let mode = fs::metadata(path)?.permissions().mode() & 0o777;
        if mode & 0o077 != 0 {
            fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
        }
    }
    Ok(())
}

/// Owner-only, for files that hold credentials or conversation content.
pub const OWNER_ONLY: u32 = 0o600;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_update_reads_under_the_lock_and_replaces_atomically() {
        let directory = tempfile::tempdir().expect("temp dir");
        let path = directory.path().join("config.toml");
        fs::write(&path, "a = 1\n").expect("seed");

        update::<io::Error>(&path, |current| {
            assert_eq!(current, "a = 1\n");
            Ok(format!("{current}b = 2\n"))
        })
        .expect("update");

        assert_eq!(fs::read_to_string(&path).unwrap(), "a = 1\nb = 2\n");
    }

    #[test]
    fn an_absent_file_edits_from_empty() {
        let directory = tempfile::tempdir().expect("temp dir");
        let path = directory.path().join("absent.toml");

        update::<io::Error>(&path, |current| {
            assert!(current.is_empty());
            Ok("created = true\n".to_string())
        })
        .expect("update");

        assert_eq!(fs::read_to_string(&path).unwrap(), "created = true\n");
    }

    /// A failed edit must leave the original in place — the truncate-first
    /// write could not offer that.
    #[test]
    fn a_failed_edit_leaves_the_original() {
        let directory = tempfile::tempdir().expect("temp dir");
        let path = directory.path().join("config.toml");
        fs::write(&path, "keep = true\n").expect("seed");

        let outcome = update::<io::Error>(&path, |_| Err(io::Error::other("the edit failed")));

        assert!(outcome.is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "keep = true\n");
    }

    /// R16. An atomic replacement gives the file the *temporary* file's mode
    /// unless it is told otherwise, which silently widens a config the user
    /// restricted.
    #[cfg(unix)]
    #[test]
    fn a_restricted_file_stays_restricted_across_an_update() {
        use std::os::unix::fs::PermissionsExt;

        let directory = tempfile::tempdir().expect("temp dir");
        let path = directory.path().join("config.toml");
        fs::write(&path, "a = 1\n").expect("seed");
        fs::set_permissions(&path, fs::Permissions::from_mode(OWNER_ONLY)).expect("restrict");

        update::<io::Error>(&path, |current| Ok(format!("{current}b = 2\n"))).expect("update");

        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, OWNER_ONLY, "mode was {mode:o}");
    }

    #[cfg(unix)]
    #[test]
    fn a_state_directory_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;

        let directory = tempfile::tempdir().expect("temp dir");
        let nested = directory.path().join("pluto/state");

        create_private_dir(&nested).expect("create");

        let mode = fs::metadata(&nested).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700, "mode was {mode:o}");
    }

    /// Two *processes* changing different keys: the second must see the
    /// first, not write back over it. `flock` is per open file description,
    /// so threads in one process would be a weaker test than this — separate
    /// processes are the case the lock exists for.
    #[test]
    fn two_processes_changing_different_keys_do_not_lose_either() {
        let directory = tempfile::tempdir().expect("temp dir");
        let path = directory.path().join("config.toml");
        fs::write(&path, "").expect("seed");
        // Each child appends its own key, holding the lock for long enough
        // that an unlocked implementation would interleave read and write.
        let program = format!(
            r#"
import fcntl, os, sys, time
path = {path:?}
key = sys.argv[1]
lock = open(path + ".lock", "a+")
fcntl.flock(lock, fcntl.LOCK_EX)
current = open(path).read()
open(path + "." + key + ".held", "w").close()
time.sleep(0.3)
temporary = path + "." + key + ".tmp"
open(temporary, "w").write(current + key + " = 1\n")
os.rename(temporary, path)
fcntl.flock(lock, fcntl.LOCK_UN)
"#,
            path = path.to_string_lossy()
        );

        let children: Vec<_> = ["alpha", "beta", "gamma"]
            .iter()
            .map(|key| {
                std::process::Command::new("python3")
                    .arg("-c")
                    .arg(&program)
                    .arg(key)
                    .spawn()
                    .expect("spawn writer")
            })
            .collect();
        // Wait until a child has actually taken the lock and read the file,
        // then contend with it. Without this the update would finish before
        // any child had started and the test would pass with no lock at all.
        let held = path.with_extension("toml.alpha.held");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !held.exists() {
            assert!(
                std::time::Instant::now() < deadline,
                "no writer took the lock"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        update::<io::Error>(&path, |current| Ok(format!("{current}delta = 1\n"))).expect("update");
        for mut child in children {
            assert!(child.wait().expect("writer").success());
        }

        let written = fs::read_to_string(&path).unwrap();
        for key in ["alpha", "beta", "gamma", "delta"] {
            assert!(
                written.contains(&format!("{key} = 1")),
                "{key} was lost: {written:?}"
            );
        }
        assert_eq!(written.lines().count(), 4, "{written:?}");
    }

    /// The same property within one process, which is the common case: two
    /// windows of the same session persisting different preferences.
    #[test]
    fn concurrent_updates_do_not_lose_each_other() {
        let directory = tempfile::tempdir().expect("temp dir");
        let path = directory.path().join("config.toml");
        fs::write(&path, "").expect("seed");

        let writers: Vec<_> = (0..8)
            .map(|index| {
                let path = path.clone();
                std::thread::spawn(move || {
                    update::<io::Error>(&path, |current| Ok(format!("{current}key{index} = 1\n")))
                        .expect("update");
                })
            })
            .collect();
        for writer in writers {
            writer.join().expect("writer");
        }

        let written = fs::read_to_string(&path).unwrap();
        for index in 0..8 {
            assert!(
                written.contains(&format!("key{index} = 1")),
                "key{index} was lost: {written:?}"
            );
        }
    }
}
