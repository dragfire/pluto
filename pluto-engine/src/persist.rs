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
    ensure_directory(parent_directory(&lock_path))?;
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
    let directory = parent_directory(path);
    ensure_directory(directory)?;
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

/// The directory a file lives in, with the two shapes of "no parent"
/// normalized to `.`.
///
/// `Path::new("credentials.toml").parent()` is `Some("")`, not `None` — so an
/// `unwrap_or(".")` looks like it handles a bare relative filename and does
/// not. The empty path then reaches `fs::metadata`, which fails `NotFound`
/// however valid and writable the working directory is, and a bare filename
/// became an error in every persistence entry point. One helper, so the two
/// cases cannot drift apart again.
pub fn parent_directory(path: &Path) -> &Path {
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    }
}

/// Make sure a file's destination directory exists, without changing the
/// permissions of one that already does.
///
/// This is the *generic* half, for destinations the caller chose. Writing one
/// private file is not a mandate over the directory it lands in: routing every
/// atomic write through [`create_private_dir`] meant saving credentials to a
/// path inside a shared `0755` project directory silently narrowed that
/// directory to `0700`, revoking access to every unrelated file beside it —
/// and, through a directory symlink, to the target's contents too.
///
/// A directory this *creates* is narrowed, because then it is ours and nothing
/// else is in it yet. Provisioning Pluto's own roots stays an explicit call to
/// [`create_private_dir`] at the places that own them.
pub fn ensure_directory(directory: &Path) -> io::Result<()> {
    match fs::metadata(directory) {
        Ok(metadata) if metadata.is_dir() => Ok(()),
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::NotADirectory,
            format!("{} is not a directory", directory.display()),
        )),
        Err(error) if error.kind() == io::ErrorKind::NotFound => create_private_dir(directory),
        Err(error) => Err(error),
    }
}

/// Create — or narrow — a directory that only its owner can enter.
///
/// `~/.pluto` holds credentials, transcripts and logs. Created with the
/// process umask it is world-readable on an ordinary system, and the files
/// beneath it are only as private as the walk to them.
///
/// Call this on a directory Pluto owns — `~/.pluto`, the log root — and not as
/// a side effect of writing a file somewhere: it changes the mode of a
/// directory that already exists, which is only defensible when the directory
/// is ours. [`write_atomic`] and [`lock`] therefore do not call it on a
/// destination's existing parent.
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

    /// F04. Writing one private file is not authority over the directory it
    /// lands in. Routing every atomic write through `create_private_dir`
    /// narrowed an existing, caller-owned `0755` directory to `0700` and
    /// revoked access to every unrelated file beside the one being written.
    #[cfg(unix)]
    #[test]
    fn writing_into_a_shared_directory_leaves_its_mode_alone() {
        use std::os::unix::fs::PermissionsExt;

        let directory = tempfile::tempdir().expect("temp dir");
        let shared = directory.path().join("shared");
        fs::create_dir(&shared).expect("create");
        fs::set_permissions(&shared, fs::Permissions::from_mode(0o755)).expect("share");
        let sibling = shared.join("someone-elses.txt");
        fs::write(&sibling, "not ours\n").expect("sibling");

        write_atomic(&shared.join("ours.toml"), b"a = 1\n", Some(OWNER_ONLY)).expect("write");

        let mode = fs::metadata(&shared).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o755, "the parent was narrowed to {mode:o}");
        // The point of the narrowing was to protect the file; the file is
        // still protected, by its own mode.
        let file_mode = fs::metadata(shared.join("ours.toml"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(file_mode, OWNER_ONLY, "file mode was {file_mode:o}");
        assert_eq!(fs::read_to_string(&sibling).unwrap(), "not ours\n");
    }

    /// The same through `lock`, which took the same shortcut on the sidecar's
    /// parent — so merely *contending* for a file narrowed its directory.
    #[cfg(unix)]
    #[test]
    fn locking_in_a_shared_directory_leaves_its_mode_alone() {
        use std::os::unix::fs::PermissionsExt;

        let directory = tempfile::tempdir().expect("temp dir");
        let shared = directory.path().join("shared");
        fs::create_dir(&shared).expect("create");
        fs::set_permissions(&shared, fs::Permissions::from_mode(0o755)).expect("share");

        let guard = lock(&shared.join("config.toml")).expect("lock");
        drop(guard);

        let mode = fs::metadata(&shared).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o755, "the parent was narrowed to {mode:o}");
    }

    /// A directory symlink broadened the same unintended change to whatever it
    /// pointed at — a directory the caller may not own at all.
    #[cfg(unix)]
    #[test]
    fn writing_through_a_directory_symlink_leaves_the_target_alone() {
        use std::os::unix::fs::PermissionsExt;

        let directory = tempfile::tempdir().expect("temp dir");
        let target = directory.path().join("target");
        fs::create_dir(&target).expect("create");
        fs::set_permissions(&target, fs::Permissions::from_mode(0o755)).expect("share");
        let link = directory.path().join("link");
        std::os::unix::fs::symlink(&target, &link).expect("symlink");

        write_atomic(&link.join("ours.toml"), b"a = 1\n", Some(OWNER_ONLY)).expect("write");

        let mode = fs::metadata(&target).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o755, "the symlink target was narrowed to {mode:o}");
    }

    /// A directory this creates *is* ours, and nothing else is in it yet, so
    /// it starts owner-only. Preserving an existing parent's mode must not
    /// turn into leaving a fresh state directory world-readable.
    #[cfg(unix)]
    #[test]
    fn a_directory_created_for_a_write_starts_owner_only() {
        use std::os::unix::fs::PermissionsExt;

        let directory = tempfile::tempdir().expect("temp dir");
        let fresh = directory.path().join("fresh");

        write_atomic(&fresh.join("state.toml"), b"a = 1\n", None).expect("write");

        let mode = fs::metadata(&fresh).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700, "mode was {mode:o}");
    }

    /// F05. `Path::new("bare.toml").parent()` is `Some("")`, not `None`, so
    /// the `unwrap_or(".")` never fired and the empty path reached
    /// `fs::metadata`, which fails `NotFound` however writable the working
    /// directory is. Every persistence entry point rejected a bare relative
    /// filename; absolute-path fixtures could not see it.
    #[test]
    fn bare_and_dotted_relative_names_are_writable() {
        let directory = tempfile::tempdir().expect("temp dir");
        let nested = directory.path().join("nested");
        fs::create_dir(&nested).expect("create");
        let guard = WorkingDirectory::set(directory.path());

        for name in ["bare.toml", "./dotted.toml", "nested/deeper.toml"] {
            let path = Path::new(name);
            write_atomic(path, b"written = true\n", None)
                .unwrap_or_else(|error| panic!("write_atomic({name}): {error}"));
            assert_eq!(fs::read_to_string(path).unwrap(), "written = true\n");

            update::<io::Error>(path, |current| Ok(format!("{current}locked = true\n")))
                .unwrap_or_else(|error| panic!("update({name}): {error}"));
            assert_eq!(
                fs::read_to_string(path).unwrap(),
                "written = true\nlocked = true\n"
            );
        }

        drop(guard);
    }

    /// Normalizing the empty parent must not turn into a chmod of the working
    /// directory — the two halves of F05's fix, checked together because
    /// fixing one alone is what would introduce the other.
    #[cfg(unix)]
    #[test]
    fn a_bare_relative_name_does_not_narrow_the_working_directory() {
        use std::os::unix::fs::PermissionsExt;

        let directory = tempfile::tempdir().expect("temp dir");
        fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o755)).expect("share");
        let guard = WorkingDirectory::set(directory.path());

        write_atomic(Path::new("bare.toml"), b"a = 1\n", Some(OWNER_ONLY)).expect("write");

        let mode = fs::metadata(directory.path()).unwrap().permissions().mode() & 0o777;
        drop(guard);
        assert_eq!(
            mode, 0o755,
            "the working directory was narrowed to {mode:o}"
        );
    }

    /// The process-wide working directory, restored on drop. Tests that use it
    /// hold the same lock, because `set_current_dir` is not per-thread and two
    /// of them running at once would each see the other's directory.
    struct WorkingDirectory {
        previous: PathBuf,
        _guard: std::sync::MutexGuard<'static, ()>,
    }

    impl WorkingDirectory {
        fn set(next: &Path) -> Self {
            static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
            let guard = LOCK
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let previous = std::env::current_dir().expect("cwd");
            // Canonicalized because macOS hands out `/var/...` temp dirs that
            // are really `/private/var/...`, and a later comparison against
            // `current_dir` would otherwise fail on the symlink, not the code.
            let next = fs::canonicalize(next).expect("canonicalize");
            std::env::set_current_dir(&next).expect("set cwd");
            Self {
                previous,
                _guard: guard,
            }
        }
    }

    impl Drop for WorkingDirectory {
        fn drop(&mut self) {
            let _ = std::env::set_current_dir(&self.previous);
        }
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
