//! Directory steps that never follow a symlink. Each step is relative to an open
//! directory, so a path a user swaps for a symlink after a check cannot redirect a
//! root agent's `mkdir` or `chown` out of the tree. For trees a user can write: the
//! managed homes (`session::home`). Opens use `O_NOFOLLOW`, as every other open of a
//! user-reachable path in the agent does.

use std::ffi::{CString, OsStr};
use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

/// Opens `path` as a directory. Its last component must not be a symlink; the
/// components above it are the caller's (agent-owned) path.
pub(crate) fn open_dir(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)
}

/// Opens the one entry `name` of `dir` as a directory. A symlink there fails with
/// `ELOOP`, any other non-directory with `ENOTDIR`.
pub(crate) fn open_dir_at(dir: &File, name: &OsStr) -> io::Result<File> {
    openat_dir(dir, name, libc::O_RDONLY | libc::O_NOFOLLOW)
}

/// [`open_dir_at`] for passing through: an `O_PATH` handle, which like a path lookup
/// needs no read permission on the directory. [`read_dir`] and the `_at` steps take it.
pub(crate) fn path_dir_at(dir: &File, name: &OsStr) -> io::Result<File> {
    openat_dir(dir, name, libc::O_RDONLY)
}

fn openat_dir(dir: &File, name: &OsStr, mode: libc::c_int) -> io::Result<File> {
    let name = entry_name(name)?;
    // SAFETY: `dir` is an open descriptor and `name` a NUL-terminated string, both
    // alive for the call; the returned descriptor is owned by the new File.
    let fd = unsafe {
        libc::openat(
            dir.as_raw_fd(),
            name.as_ptr(),
            mode | libc::O_DIRECTORY | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd` was just returned by openat and nothing else owns it.
    Ok(unsafe { File::from_raw_fd(fd) })
}

/// Makes the one entry `name` of `dir`.
pub(crate) fn mkdir_at(dir: &File, name: &OsStr, mode: libc::mode_t) -> io::Result<()> {
    let name = entry_name(name)?;
    // SAFETY: as in `open_dir_at`; mkdirat never follows a symlink at `name`.
    if unsafe { libc::mkdirat(dir.as_raw_fd(), name.as_ptr(), mode) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Opens the one entry `name` of `dir` if it is a regular file, returning `None`
/// for anything else, a symlink included.
///
/// No symlink is followed at any component; what is read is the inode that was
/// checked as a regular file (reopened through `/proc/self/fd/<fd>`, never by
/// re-resolving `name`), and a post-open `fstat` check refuses anything else.
/// Fails closed with an error if `/proc/self/fd` cannot be opened.
pub(crate) fn open_file_at(dir: &File, name: &OsStr) -> io::Result<Option<File>> {
    open_file_at_with_hook(dir, name, "/proc/self/fd", |_| {})
}

fn open_file_at_with_hook<F>(
    dir: &File,
    name: &OsStr,
    proc_fd_dir: &str,
    after_type_check: F,
) -> io::Result<Option<File>>
where
    F: FnOnce(&File),
{
    let name = entry_name(name)?;
    // SAFETY: `dir` is an open descriptor and `name` a NUL-terminated string, both
    // alive for the call; the returned descriptor is owned by `handle`.
    let path_fd = unsafe {
        libc::openat(
            dir.as_raw_fd(),
            name.as_ptr(),
            libc::O_PATH | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if path_fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `path_fd` was just returned by openat and nothing else owns it.
    let handle = unsafe { File::from_raw_fd(path_fd) };
    if !handle.metadata()?.is_file() {
        return Ok(None);
    }
    after_type_check(&handle);
    let proc_path = CString::new(format!("{proc_fd_dir}/{}", handle.as_raw_fd()))
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    // SAFETY: `proc_path` is a NUL-terminated path pointing to `handle`, which stays
    // open for the duration of the call; the returned descriptor is owned by `file`.
    // Omit `O_NOFOLLOW`: `/proc/self/fd/<fd>` is a magic symlink that resolves
    // directly to the inode pinned by `handle` without re-resolving `name`.
    let fd = unsafe {
        libc::open(
            proc_path.as_ptr(),
            libc::O_RDONLY | libc::O_NONBLOCK | libc::O_CLOEXEC | libc::O_NOCTTY,
        )
    };
    if fd < 0 {
        let err = io::Error::last_os_error();
        // `name` already resolved via `O_PATH | O_NOFOLLOW` to a regular file; a
        // missing or unresolvable `/proc/self/fd/<fd>` must never look like an
        // absent entry (`NotFound`) or symlink (`ELOOP`) to callers that skip those.
        if err.kind() == io::ErrorKind::NotFound || matches!(err.raw_os_error(), Some(libc::ELOOP))
        {
            return Err(io::Error::other(format!(
                "cannot reopen checked inode via {proc_fd_dir}: {err}"
            )));
        }
        return Err(err);
    }
    // SAFETY: `fd` was just returned by open and nothing else owns it.
    let file = unsafe { File::from_raw_fd(fd) };
    if !file.metadata()?.is_file() {
        return Ok(None);
    }
    Ok(Some(file))
}

/// Lists the open directory `dir` through its own descriptor (`/proc/self/fd`),
/// never re-resolving its path.
pub(crate) fn read_dir(dir: &File) -> io::Result<std::fs::ReadDir> {
    std::fs::read_dir(format!("/proc/self/fd/{}", dir.as_raw_fd()))
}

/// Whether the open directory `dir` has no entries, read through its own descriptor.
pub(crate) fn is_empty(dir: &File) -> io::Result<bool> {
    Ok(read_dir(dir)?.next().is_none())
}

/// True for the errors an `O_NOFOLLOW | O_DIRECTORY` open gives on a symlink or a
/// non-directory.
pub(crate) fn is_symlink_or_not_dir(e: &io::Error) -> bool {
    matches!(e.raw_os_error(), Some(libc::ELOOP) | Some(libc::ENOTDIR))
}

/// One plain entry name: no separator, not `.` or `..`.
fn entry_name(name: &OsStr) -> io::Result<CString> {
    let bytes = name.as_bytes();
    if bytes.is_empty() || bytes == b"." || bytes == b".." || bytes.contains(&b'/') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not a single directory entry name",
        ));
    }
    CString::new(bytes).map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_symlinked_entry_is_never_opened_or_made_through() {
        let d = tempfile::tempdir().unwrap();
        let outside = d.path().join("outside");
        std::fs::create_dir(&outside).unwrap();
        std::fs::create_dir(d.path().join("real")).unwrap();
        std::os::unix::fs::symlink(&outside, d.path().join("link")).unwrap();
        let dir = open_dir(d.path()).unwrap();

        assert!(open_dir_at(&dir, OsStr::new("real")).is_ok());
        let e = open_dir_at(&dir, OsStr::new("link")).unwrap_err();
        assert!(is_symlink_or_not_dir(&e), "{e}");
        assert!(path_dir_at(&dir, OsStr::new("real")).is_ok());
        let e = path_dir_at(&dir, OsStr::new("link")).unwrap_err();
        assert!(is_symlink_or_not_dir(&e), "{e}");
        assert!(mkdir_at(&dir, OsStr::new("link"), 0o755).is_err());
        assert!(open_dir(&d.path().join("link")).is_err());
        assert!(open_dir_at(&dir, OsStr::new("../x")).is_err());
        assert!(std::fs::read_dir(&outside).unwrap().next().is_none());
    }

    #[test]
    fn open_file_at_reopens_the_checked_inode_not_the_name() {
        use std::io::Read;
        use std::os::unix::fs::MetadataExt;

        let d = tempfile::tempdir().unwrap();
        let target = d.path().join("target");
        let replacement = d.path().join("replacement");
        std::fs::write(&target, b"checked-original").unwrap();
        std::fs::write(&replacement, b"swapped-in").unwrap();
        let dir = open_dir(d.path()).unwrap();

        // Direct open_file_at returns the same (st_dev, st_ino) as the checked file.
        let direct_meta = std::fs::symlink_metadata(&target).unwrap();
        let direct = open_file_at(&dir, OsStr::new("target")).unwrap().unwrap();
        let direct_opened = direct.metadata().unwrap();
        assert_eq!(
            (direct_opened.dev(), direct_opened.ino()),
            (direct_meta.dev(), direct_meta.ino())
        );

        // If `target` is atomically replaced in the window between the O_PATH type check
        // and reopening, the reopened fd must still refer to the checked O_PATH inode,
        // never the replacement resolved by name.
        let mut checked_inode = None;
        let mut file =
            open_file_at_with_hook(&dir, OsStr::new("target"), "/proc/self/fd", |path_handle| {
                let m = path_handle.metadata().unwrap();
                checked_inode = Some((m.dev(), m.ino()));
                std::fs::rename(&replacement, &target).unwrap();
            })
            .unwrap()
            .unwrap();
        let opened = file.metadata().unwrap();
        assert_eq!(
            Some((opened.dev(), opened.ino())),
            checked_inode,
            "opened fd must match the O_PATH fd's (st_dev, st_ino)"
        );
        let mut body = String::new();
        file.read_to_string(&mut body).unwrap();
        assert_eq!(body, "checked-original");
    }

    #[test]
    fn open_file_at_fails_closed_when_proc_fd_is_unavailable() {
        let d = tempfile::tempdir().unwrap();
        let target = d.path().join("target");
        std::fs::write(&target, b"hello").unwrap();
        let dir = open_dir(d.path()).unwrap();
        let missing_proc = d.path().join("no-proc-fd");
        let missing_proc_str = missing_proc.to_str().unwrap();

        let err = open_file_at_with_hook(&dir, OsStr::new("target"), missing_proc_str, |_| {})
            .expect_err("must fail closed when /proc/self/fd is unavailable");
        assert_ne!(
            err.kind(),
            io::ErrorKind::NotFound,
            "missing /proc must not be reported as NotFound (callers treat NotFound as absent file): {err}"
        );
        assert_ne!(
            err.raw_os_error(),
            Some(libc::ELOOP),
            "missing /proc must not be reported as ELOOP: {err}"
        );
    }

    #[test]
    fn open_file_at_returns_none_for_non_regular_entries() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("real"), b"ok").unwrap();
        std::fs::create_dir(d.path().join("subdir")).unwrap();
        std::os::unix::fs::symlink(d.path().join("real"), d.path().join("link")).unwrap();
        let fifo = d.path().join("pipe");
        let fifo_c = CString::new(fifo.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(fifo_c.as_ptr(), 0o600) }, 0);

        let dir = open_dir(d.path()).unwrap();
        assert!(open_file_at(&dir, OsStr::new("subdir")).unwrap().is_none());
        assert!(open_file_at(&dir, OsStr::new("link")).unwrap().is_none());
        assert!(open_file_at(&dir, OsStr::new("pipe")).unwrap().is_none());
        assert_eq!(
            open_file_at(&dir, OsStr::new("absent")).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
    }
}
