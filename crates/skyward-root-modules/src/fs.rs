use crate::{Error, ErrorKind};
use std::ffi::CString;
use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path};

pub(crate) fn error(kind: ErrorKind, context: impl Into<String>) -> Error {
    Error { kind, context: context.into().chars().take(512).collect(), raw_os_error: None, may_have_changed: false }
}
pub(crate) fn io_error(e: io::Error, context: &str) -> Error {
    let kind = match e.raw_os_error() {
        Some(libc::EACCES | libc::EPERM) => ErrorKind::PermissionDenied,
        Some(libc::EROFS) => ErrorKind::ReadOnly,
        Some(libc::ENOKEY) => ErrorKind::KeyUnavailable,
        Some(libc::ELOOP) => ErrorKind::Symlink,
        Some(libc::ENOTDIR) => ErrorKind::NotDirectory,
        _ => ErrorKind::Io,
    };
    let mut result = error(kind, context);
    result.raw_os_error = e.raw_os_error();
    result
}
pub(crate) fn c_name(name: &[u8]) -> Result<CString, Error> {
    CString::new(name).map_err(|_| error(ErrorKind::InvalidName, "NUL in path"))
}
pub(crate) fn open_at(parent: RawFd, name: &[u8], flags: i32) -> Result<File, Error> {
    let name = c_name(name)?;
    // SAFETY: name is NUL-terminated; successful fd ownership is transferred once.
    let fd = unsafe { libc::openat(parent, name.as_ptr(), flags | libc::O_CLOEXEC | libc::O_NOFOLLOW, 0o600) };
    if fd < 0 { return Err(io_error(io::Error::last_os_error(), "open relative entry")); }
    // SAFETY: fd is a new descriptor returned by openat.
    Ok(unsafe { File::from_raw_fd(fd) })
}
pub(crate) fn stat_at(parent: RawFd, name: &[u8]) -> Result<Option<libc::stat>, Error> {
    let name = c_name(name)?;
    let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
    // SAFETY: pointers name live buffers; AT_SYMLINK_NOFOLLOW inspects the entry itself.
    let status = unsafe { libc::fstatat(parent, name.as_ptr(), stat.as_mut_ptr(), libc::AT_SYMLINK_NOFOLLOW) };
    if status < 0 {
        let e = io::Error::last_os_error();
        if e.raw_os_error() == Some(libc::ENOENT) { return Ok(None); }
        return Err(io_error(e, "stat relative entry"));
    }
    // SAFETY: fstatat initialized stat on success.
    Ok(Some(unsafe { stat.assume_init() }))
}
pub(crate) fn open_directory(parent: RawFd, name: &[u8]) -> Result<File, Error> {
    if stat_at(parent, name)?.is_some_and(|s| s.st_mode & libc::S_IFMT == libc::S_IFLNK) {
        return Err(error(ErrorKind::Symlink, "symbolic link directory"));
    }
    open_at(parent, name, libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NONBLOCK)
}
pub(crate) fn open_root(path: &Path) -> Result<File, Error> {
    if !path.is_absolute() || path.components().any(|p| matches!(p, Component::ParentDir | Component::Prefix(_))) {
        return Err(error(ErrorKind::InvalidName, "module root must be an absolute path without parent components"));
    }
    let mut directory = File::open("/").map_err(|e| io_error(e, "open filesystem root"))?;
    for part in path.components() {
        if let Component::Normal(name) = part {
            directory = open_directory(directory.as_raw_fd(), name.as_bytes()).map_err(|mut e| {
                if e.raw_os_error == Some(libc::ENOENT) { e.kind = ErrorKind::RootMissing; }
                e
            })?;
        }
    }
    Ok(directory)
}
pub(crate) fn marker(parent: RawFd, name: &[u8]) -> Result<bool, Error> {
    let Some(stat) = stat_at(parent, name)? else { return Ok(false); };
    if stat.st_mode & libc::S_IFMT == libc::S_IFLNK { return Err(error(ErrorKind::Symlink, "symbolic link marker")); }
    if stat.st_mode & libc::S_IFMT != libc::S_IFREG || stat.st_nlink != 1 {
        return Err(error(ErrorKind::UnsafeMarker, "marker must be a single-link regular file"));
    }
    Ok(true)
}
pub(crate) fn remove_marker(directory: &File, name: &[u8]) -> Result<bool, Error> {
    if !marker(directory.as_raw_fd(), name)? { return Ok(false); }
    let name = c_name(name)?;
    // SAFETY: directory is a live anchor and name is a fixed validated marker name.
    if unsafe { libc::unlinkat(directory.as_raw_fd(), name.as_ptr(), 0) } < 0 {
        let e = io::Error::last_os_error();
        if e.raw_os_error() == Some(libc::ENOENT) { return Ok(false); }
        return Err(io_error(e, "remove marker"));
    }
    directory.sync_all().map_err(|e| { let mut e = io_error(e, "sync marker directory"); e.may_have_changed = true; e })?;
    Ok(true)
}

pub(crate) fn create_marker(directory: &File, name: &[u8]) -> Result<bool, Error> {
    if marker(directory.as_raw_fd(), name)? { return Ok(false); }
    let file = match open_at(directory.as_raw_fd(), name, libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NONBLOCK) {
        Ok(file) => file,
        Err(e) if e.raw_os_error == Some(libc::EEXIST) => {
            if marker(directory.as_raw_fd(), name)? { return Ok(false); }
            return Err(error(ErrorKind::Io, "marker changed concurrently"));
        },
        Err(e) => return Err(e),
    };
    let changed = |mut error: Error| { error.may_have_changed = true; error };
    // SAFETY: file is the exclusively created marker. Force exact mode despite umask.
    if unsafe { libc::fchmod(file.as_raw_fd(), 0o600) } < 0 {
        return Err(changed(io_error(io::Error::last_os_error(), "set new marker mode")));
    }
    file.sync_all().map_err(|e| changed(io_error(e, "sync new marker")))?;
    directory.sync_all().map_err(|e| changed(io_error(e, "sync marker directory")))?;
    Ok(true)
}

pub(crate) fn read_only(directory: &File) -> Result<bool, Error> {
    let mut info = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: descriptor is live and the output buffer has the ABI-defined size.
    if unsafe { libc::fstatvfs(directory.as_raw_fd(), info.as_mut_ptr()) } < 0 {
        return Err(io_error(io::Error::last_os_error(), "stat module filesystem"));
    }
    // SAFETY: fstatvfs initialized info on success.
    Ok(unsafe { info.assume_init() }.f_flag & libc::ST_RDONLY != 0)
}
