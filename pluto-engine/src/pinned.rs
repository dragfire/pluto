//! Reaching a file through directories that are held open.
//!
//! A path can lead somewhere else between a check and its use. Here a canonical
//! path is walked from `/` one name at a time, no step follows a link, and the
//! last directory stays open. What is done through it happens in that directory
//! even if its path is given to another one.
//!
//! Only on Unix. Elsewhere every operation fails, so nothing is reached
//! unchecked.

use std::ffi::OsStr;
use std::fs::{File, Metadata};
use std::io;
use std::path::Path;
use std::time::SystemTime;

use crate::bounded_file::ReadError;

/// Equal for two names of one file or directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct FileId {
    device: u64,
    inode: u64,
}

#[cfg(unix)]
impl From<&Metadata> for FileId {
    fn from(metadata: &Metadata) -> Self {
        use std::os::unix::fs::MetadataExt;
        Self {
            device: metadata.dev(),
            inode: metadata.ino(),
        }
    }
}

/// A [`FileId`] that a later file cannot take over by reusing the inode, where
/// the filesystem records when a file was created.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FileIdentity {
    id: FileId,
    created: Option<SystemTime>,
}

impl FileIdentity {
    /// What is at `path` itself, without following a link there.
    #[cfg(test)]
    pub(crate) fn at(path: &Path) -> io::Result<Self> {
        Self::of(&std::fs::symlink_metadata(path)?)
    }

    #[cfg(unix)]
    pub(crate) fn of(metadata: &Metadata) -> io::Result<Self> {
        Ok(Self {
            id: FileId::from(metadata),
            created: metadata.created().ok(),
        })
    }

    #[cfg(not(unix))]
    pub(crate) fn of(_metadata: &Metadata) -> io::Result<Self> {
        Err(unsupported())
    }

    pub(crate) fn id(self) -> FileId {
        self.id
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EntryKind {
    File,
    Directory,
    /// A link, FIFO, socket, or device. Never opened.
    Other,
}

impl From<&Metadata> for EntryKind {
    fn from(metadata: &Metadata) -> Self {
        if metadata.is_file() {
            Self::File
        } else if metadata.is_dir() {
            Self::Directory
        } else {
            Self::Other
        }
    }
}

/// One name in a directory, as it is without following a link.
#[derive(Debug, Clone, Copy)]
pub(crate) struct EntryStat {
    pub(crate) id: FileId,
    pub(crate) kind: EntryKind,
    pub(crate) size: u64,
}

/// The regular file at the canonical `path`.
pub(crate) fn open_file(path: &Path) -> Result<File, ReadError> {
    let (parent, name) = split(path).map_err(|_| ReadError::NotRegularFile)?;
    PinnedDir::open(parent)
        .map_err(|error| ReadError::Io(error.kind()))?
        .open_file(name)
}

/// The directory of `path` and its name there. `/` has neither.
pub(crate) fn split(path: &Path) -> io::Result<(&Path, &OsStr)> {
    path.parent().zip(path.file_name()).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "the root directory is not a regular file",
        )
    })
}

#[cfg(unix)]
pub(crate) use unix::PinnedDir;

#[cfg(unix)]
mod unix {
    use std::ffi::{OsStr, OsString};
    use std::fs::File;
    use std::io::{self, ErrorKind};
    use std::os::fd::OwnedFd;
    use std::os::unix::ffi::{OsStrExt, OsStringExt};
    use std::path::{Component, Path};

    use rustix::fs::{AtFlags, Dir, FileType, Mode, OFlags, linkat, mkdirat, openat, statat};

    use super::{EntryKind, EntryStat, FileId, FileIdentity};
    use crate::bounded_file::ReadError;

    /// An open directory. It needs search permission only, as following a path
    /// does.
    #[derive(Debug)]
    pub(crate) struct PinnedDir(File);

    impl PinnedDir {
        /// The directory at the canonical `path`. A link anywhere in it fails.
        pub(crate) fn open(path: &Path) -> io::Result<Self> {
            let mut components = path.components();
            if components.next() != Some(Component::RootDir) {
                return Err(ErrorKind::InvalidInput.into());
            }
            let root = rustix::fs::open("/", search_only(), Mode::empty())?;
            components.try_fold(Self(root.into()), |dir, component| match component {
                Component::Normal(name) => dir.subdir(name),
                Component::Prefix(_)
                | Component::RootDir
                | Component::CurDir
                | Component::ParentDir => Err(ErrorKind::InvalidInput.into()),
            })
        }

        pub(crate) fn subdir(&self, name: &OsStr) -> io::Result<Self> {
            let fd = openat(&self.0, one_name(name)?, search_only(), Mode::empty())?;
            Ok(Self(fd.into()))
        }

        pub(crate) fn create_subdir(&self, name: &OsStr) -> io::Result<()> {
            // The process umask applies, as it does to `std::fs::create_dir`.
            let mode = Mode::RWXU | Mode::RWXG | Mode::RWXO;
            Ok(mkdirat(&self.0, one_name(name)?, mode)?)
        }

        pub(crate) fn identity(&self) -> io::Result<FileIdentity> {
            FileIdentity::of(&self.0.metadata()?)
        }

        pub(crate) fn stat(&self, name: &OsStr) -> io::Result<EntryStat> {
            let stat = statat(&self.0, one_name(name)?, AtFlags::SYMLINK_NOFOLLOW)?;
            let kind = match FileType::from_raw_mode(stat.st_mode) {
                FileType::RegularFile => EntryKind::File,
                FileType::Directory => EntryKind::Directory,
                _ => EntryKind::Other,
            };
            #[allow(
                clippy::unnecessary_cast,
                reason = "the width of these fields differs between platforms"
            )]
            let id = FileId {
                device: stat.st_dev as u64,
                inode: stat.st_ino as u64,
            };
            Ok(EntryStat {
                id,
                kind,
                size: u64::try_from(stat.st_size).unwrap_or(0),
            })
        }

        /// The regular file `name`. Anything else is refused without opening
        /// it, and one swapped in at that moment without waiting on it.
        pub(crate) fn open_file(&self, name: &OsStr) -> Result<File, ReadError> {
            let io = |error: io::Error| ReadError::Io(error.kind());
            if self.stat(name).map_err(io)?.kind != EntryKind::File {
                return Err(ReadError::NotRegularFile);
            }
            let flags = OFlags::RDONLY
                | OFlags::NOFOLLOW
                | OFlags::NONBLOCK
                | OFlags::NOCTTY
                | OFlags::CLOEXEC;
            let fd = openat(&self.0, one_name(name).map_err(io)?, flags, Mode::empty())
                .map_err(|error| io(error.into()))?;
            crate::bounded_file::regular(File::from(fd))
        }

        /// Creates the file `name` for the current user only. An existing name
        /// fails, also if it is a link.
        pub(crate) fn create_file(&self, name: &OsStr) -> io::Result<File> {
            let flags =
                OFlags::RDWR | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
            let mode = Mode::RUSR | Mode::WUSR;
            Ok(openat(&self.0, one_name(name)?, flags, mode)?.into())
        }

        /// Makes the names in the directory durable. This needs read
        /// permission, as [`Self::names`] does.
        pub(crate) fn sync(&self) -> io::Result<()> {
            File::from(self.readable()?).sync_all()
        }

        fn readable(&self) -> io::Result<OwnedFd> {
            let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
            Ok(openat(&self.0, ".", flags, Mode::empty())?)
        }

        /// The names in the directory, in no particular order.
        pub(crate) fn names(&self) -> io::Result<Vec<OsString>> {
            let mut names = Vec::new();
            for entry in Dir::new(self.readable()?)? {
                let name = entry?.file_name().to_bytes().to_vec();
                if name != b"." && name != b".." {
                    names.push(OsString::from_vec(name));
                }
            }
            Ok(names)
        }

        /// Renames `from` to `to`, replacing what is there.
        pub(crate) fn replace(&self, from: &OsStr, to: &OsStr) -> io::Result<()> {
            Ok(rustix::fs::renameat(
                &self.0,
                one_name(from)?,
                &self.0,
                one_name(to)?,
            )?)
        }

        /// Renames `from` to `to`, which must not exist.
        pub(crate) fn rename_new(&self, from: &OsStr, to: &OsStr) -> io::Result<()> {
            let (from, to) = (one_name(from)?, one_name(to)?);
            #[cfg(any(target_vendor = "apple", target_os = "linux", target_os = "android"))]
            {
                use rustix::fs::{RenameFlags, renameat_with};
                use rustix::io::Errno;

                match renameat_with(&self.0, from, &self.0, to, RenameFlags::NOREPLACE) {
                    Ok(()) => return Ok(()),
                    // Not every filesystem can do this; a hard link also never
                    // replaces anything.
                    Err(error)
                        if [Errno::INVAL, Errno::NOSYS, Errno::NOTSUP, Errno::OPNOTSUPP]
                            .contains(&error) => {}
                    Err(error) => return Err(error.into()),
                }
            }
            linkat(&self.0, from, &self.0, to, AtFlags::empty())?;
            if let Err(error) = rustix::fs::unlinkat(&self.0, from, AtFlags::empty()) {
                tracing::warn!(%error, "a staged file kept its temporary name as well");
            }
            Ok(())
        }
    }

    fn one_name(name: &OsStr) -> io::Result<&OsStr> {
        let bytes = name.as_bytes();
        if bytes.is_empty() || bytes == b"." || bytes == b".." || bytes.contains(&b'/') {
            return Err(ErrorKind::InvalidInput.into());
        }
        Ok(name)
    }

    fn search_only() -> OFlags {
        #[cfg(any(target_os = "linux", target_os = "android"))]
        let search = OFlags::PATH;
        #[cfg(target_vendor = "apple")]
        let search = OFlags::from_bits_retain(libc::O_SEARCH.cast_unsigned());
        #[cfg(not(any(target_os = "linux", target_os = "android", target_vendor = "apple")))]
        let search = OFlags::RDONLY;
        search | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC
    }
}

#[cfg(not(unix))]
fn unsupported() -> io::Error {
    io::ErrorKind::Unsupported.into()
}

/// Cannot be made here, because these platforms have no checked way to do it.
#[cfg(not(unix))]
#[derive(Debug)]
pub(crate) struct PinnedDir(std::convert::Infallible);

#[cfg(not(unix))]
impl PinnedDir {
    pub(crate) fn open(_path: &Path) -> io::Result<Self> {
        Err(unsupported())
    }

    pub(crate) fn subdir(&self, _name: &OsStr) -> io::Result<Self> {
        match self.0 {}
    }

    pub(crate) fn create_subdir(&self, _name: &OsStr) -> io::Result<()> {
        match self.0 {}
    }

    pub(crate) fn identity(&self) -> io::Result<FileIdentity> {
        match self.0 {}
    }

    pub(crate) fn stat(&self, _name: &OsStr) -> io::Result<EntryStat> {
        match self.0 {}
    }

    pub(crate) fn open_file(&self, _name: &OsStr) -> Result<File, ReadError> {
        match self.0 {}
    }

    pub(crate) fn create_file(&self, _name: &OsStr) -> io::Result<File> {
        match self.0 {}
    }

    pub(crate) fn sync(&self) -> io::Result<()> {
        match self.0 {}
    }

    pub(crate) fn names(&self) -> io::Result<Vec<std::ffi::OsString>> {
        match self.0 {}
    }

    pub(crate) fn replace(&self, _from: &OsStr, _to: &OsStr) -> io::Result<()> {
        match self.0 {}
    }

    pub(crate) fn rename_new(&self, _from: &OsStr, _to: &OsStr) -> io::Result<()> {
        match self.0 {}
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::{PermissionsExt, symlink};

    fn root() -> (tempfile::TempDir, std::path::PathBuf) {
        let directory = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(directory.path()).unwrap();
        (directory, root)
    }

    #[test]
    fn a_link_anywhere_in_the_path_is_refused() {
        let (_directory, root) = root();
        std::fs::create_dir_all(root.join("real/inner")).unwrap();
        std::fs::write(root.join("real/inner/file"), "content").unwrap();
        symlink(root.join("real"), root.join("link")).unwrap();
        symlink(root.join("real/inner/file"), root.join("real/inner/alias")).unwrap();

        assert!(open_file(&root.join("real/inner/file")).is_ok());
        assert!(open_file(&root.join("link/inner/file")).is_err());
        assert!(open_file(&root.join("real/inner/alias")).is_err());
        assert!(PinnedDir::open(&root.join("link")).is_err());
        assert!(PinnedDir::open(&root.join("link/inner")).is_err());
    }

    #[test]
    fn a_fifo_and_a_directory_are_not_files() {
        let (_directory, root) = root();
        let fifo = root.join("fifo");
        let name = CString::new(fifo.as_os_str().as_bytes()).unwrap();
        // SAFETY: `name` is NUL-terminated and outlives the call.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);

        for path in [&fifo, &root] {
            assert_eq!(open_file(path).unwrap_err(), ReadError::NotRegularFile);
        }
    }

    #[test]
    fn a_directory_that_may_only_be_searched_still_leads_to_its_files() {
        let (_directory, root) = root();
        let dir = root.join("dir");
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join("file"), "content").unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o300)).unwrap();

        let opened = open_file(&dir.join("file"));

        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(opened.is_ok(), "{opened:?}");
    }

    #[test]
    fn an_open_directory_keeps_leading_to_the_same_files_after_a_swap() {
        let (_directory, root) = root();
        let dir = root.join("dir");
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join("staged"), "content").unwrap();
        std::fs::create_dir(root.join("victim")).unwrap();
        let pinned = PinnedDir::open(&dir).unwrap();

        std::fs::rename(&dir, root.join("moved")).unwrap();
        symlink(root.join("victim"), &dir).unwrap();
        pinned
            .rename_new(OsStr::new("staged"), OsStr::new("file"))
            .unwrap();

        assert!(root.join("moved/file").exists());
        assert!(!root.join("victim/file").exists());
    }

    #[test]
    fn a_new_name_never_replaces_and_a_replacement_does() {
        let (_directory, root) = root();
        std::fs::write(root.join("staged"), "staged").unwrap();
        std::fs::write(root.join("taken"), "taken").unwrap();
        let pinned = PinnedDir::open(&root).unwrap();
        let (staged, taken) = (OsStr::new("staged"), OsStr::new("taken"));

        let error = pinned.rename_new(staged, taken).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(
            std::fs::read_to_string(root.join("taken")).unwrap(),
            "taken"
        );

        pinned.replace(staged, taken).unwrap();
        assert_eq!(
            std::fs::read_to_string(root.join("taken")).unwrap(),
            "staged"
        );
    }

    #[test]
    fn a_created_file_is_private_and_never_opens_an_existing_name() {
        let (_directory, root) = root();
        std::fs::write(root.join("taken"), "taken").unwrap();
        symlink(root.join("missing"), root.join("link")).unwrap();
        let pinned = PinnedDir::open(&root).unwrap();

        let staged = pinned.create_file(OsStr::new("staged")).unwrap();
        let mode = staged.metadata().unwrap().permissions().mode();
        assert_eq!(mode & 0o077, 0, "{mode:o}");

        for name in ["taken", "link"] {
            let error = pinned.create_file(OsStr::new(name)).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::AlreadyExists, "{name}");
        }
        assert!(!root.join("missing").exists());
    }

    #[test]
    fn a_name_is_never_a_path() {
        let (_directory, root) = root();
        std::fs::create_dir(root.join("dir")).unwrap();
        std::fs::write(root.join("dir/file"), "content").unwrap();
        let pinned = PinnedDir::open(&root.join("dir")).unwrap();

        for name in ["", ".", "..", "../dir", "a/b", "/"] {
            let error = pinned.stat(OsStr::new(name)).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput, "{name:?}");
        }
    }

    #[test]
    fn a_second_name_has_the_same_id_and_a_replacement_another_identity() {
        let (_directory, root) = root();
        let file = root.join("file");
        std::fs::write(&file, "one").unwrap();
        std::fs::hard_link(&file, root.join("other")).unwrap();
        let before = FileIdentity::at(&file).unwrap();
        assert_eq!(before, FileIdentity::at(&root.join("other")).unwrap());

        std::fs::write(&file, "changed in place").unwrap();
        assert_eq!(before, FileIdentity::at(&file).unwrap());

        std::fs::write(root.join("new"), "two").unwrap();
        std::fs::rename(root.join("new"), &file).unwrap();
        assert_ne!(before, FileIdentity::at(&file).unwrap());
    }
}
