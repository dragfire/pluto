//! Reading a discovered file without following a swapped link or waiting on it.

use std::fs::File;
use std::io::{ErrorKind, Read};
use std::path::Path;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReadError {
    NotRegularFile,
    Io(ErrorKind),
}

fn io(error: std::io::Error) -> ReadError {
    ReadError::Io(error.kind())
}

/// The regular file at `relative` below `root`. No component of `relative` may
/// be a link, so one swapped in after the path was checked is refused.
#[cfg(unix)]
pub(crate) fn open_beneath(root: &Path, relative: &Path) -> Result<File, ReadError> {
    use std::ffi::CString;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::OpenOptionsExt;

    let mut handle: OwnedFd = File::options()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(root)
        .map_err(io)?
        .into();
    let mut components = relative.components().peekable();
    while let Some(component) = components.next() {
        let name = CString::new(component.as_os_str().as_bytes())
            .map_err(|_| ReadError::Io(ErrorKind::InvalidInput))?;
        let kind = if components.peek().is_some() {
            libc::O_DIRECTORY
        } else {
            libc::O_NONBLOCK
        };
        // SAFETY: `handle` is an open descriptor and `name` is NUL-terminated.
        let next = unsafe {
            libc::openat(
                handle.as_raw_fd(),
                name.as_ptr(),
                libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC | kind,
            )
        };
        if next < 0 {
            return Err(io(std::io::Error::last_os_error()));
        }
        // SAFETY: `openat` returned a new descriptor that nothing else owns.
        handle = unsafe { OwnedFd::from_raw_fd(next) };
    }
    regular(File::from(handle))
}

#[cfg(not(unix))]
pub(crate) fn open_beneath(root: &Path, relative: &Path) -> Result<File, ReadError> {
    regular(File::open(root.join(relative)).map_err(io)?)
}

pub(crate) fn regular(file: File) -> Result<File, ReadError> {
    if file.metadata().map_err(io)?.is_file() {
        Ok(file)
    } else {
        Err(ReadError::NotRegularFile)
    }
}

/// At most one byte past `max_bytes` of the regular file at `target`, which
/// must be canonical: a final component that is a link is refused.
pub(crate) fn read_prefix(target: &Path, max_bytes: usize) -> Result<Vec<u8>, ReadError> {
    let mut options = File::options();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW);
    }
    let file = regular(options.open(target).map_err(io)?)?;
    let mut bytes = Vec::new();
    file.take((max_bytes as u64).saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(io)?;
    Ok(bytes)
}
