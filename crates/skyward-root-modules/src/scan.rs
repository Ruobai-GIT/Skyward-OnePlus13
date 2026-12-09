use crate::{Error, ErrorKind, MAX_ENTRIES, MAX_FIELD_CHARS, MAX_PROP_BYTES, Metadata};
use crate::fs::{error, io_error, open_at};
use std::fs::{File, Metadata as FileMetadata};
use std::io::Read;
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::MetadataExt;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Identity { dev: u64, ino: u64 }
impl Identity {
    pub(crate) fn of(file: &File) -> Result<Self, Error> {
        let m = file.metadata().map_err(|e| io_error(e, "directory identity"))?;
        Ok(Self { dev: m.dev(), ino: m.ino() })
    }
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Fingerprint {
    identity: Identity, len: u64, mtime: (i64, i64), ctime: (i64, i64),
}
impl Fingerprint {
    pub(crate) fn of(m: &FileMetadata) -> Self {
        Self { identity: Identity { dev: m.dev(), ino: m.ino() }, len: m.len(),
            mtime: (m.mtime(), m.mtime_nsec()), ctime: (m.ctime(), m.ctime_nsec()) }
    }
}

pub(crate) fn metadata(directory: &File, name: &str, expected: Option<&Fingerprint>) -> Result<(Metadata, Vec<String>, Fingerprint), Error> {
    const PROPERTY: &[u8] = b"module.prop";
    let fd = directory.as_raw_fd();
    let entry = crate::fs::stat_at(fd, PROPERTY)?.ok_or_else(|| {
        io_error(std::io::Error::from_raw_os_error(libc::ENOENT), "module.prop not found")
    })?;
    let invalid_type = || error(
        if expected.is_some() { ErrorKind::StaleIdentity } else { ErrorKind::InvalidMetadata },
        "module.prop is not a regular file",
    );
    match entry.st_mode & libc::S_IFMT {
        libc::S_IFLNK => return Err(error(ErrorKind::Symlink, "symbolic link module.prop")),
        libc::S_IFREG => {},
        _ => return Err(invalid_type()),
    }
    let file = open_at(fd, PROPERTY, libc::O_RDONLY | libc::O_NONBLOCK)?;
    let before = file.metadata().map_err(|e| io_error(e, "module.prop identity"))?;
    if !before.is_file() { return Err(invalid_type()); }
    let fingerprint = Fingerprint::of(&before);
    if expected.is_some_and(|expected| expected != &fingerprint) {
        return Err(error(ErrorKind::StaleIdentity, "module.prop was replaced or changed"));
    }
    let mut bytes = Vec::new();
    (&file).take((MAX_PROP_BYTES + 1) as u64).read_to_end(&mut bytes).map_err(|e| io_error(e, "read module.prop"))?;
    if bytes.len() > MAX_PROP_BYTES {
        return Err(error(ErrorKind::MetadataTooLarge, "module.prop exceeds the byte limit"));
    }
    if Fingerprint::of(&file.metadata().map_err(|e| io_error(e, "module.prop stability"))?) != fingerprint {
        return Err(error(ErrorKind::StaleIdentity, "module.prop changed while being read"));
    }
    if bytes.contains(&0) {
        return Err(error(ErrorKind::InvalidMetadata, "module.prop contains NUL"));
    }
    let text = std::str::from_utf8(&bytes).map_err(|_| error(ErrorKind::InvalidMetadata, "module.prop is not UTF-8"))?;
    let mut values: [Option<&str>; 6] = [None; 6];
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') { continue; }
        let Some((key, value)) = line.split_once('=') else { continue; };
        let index = match key.trim() {
            "id" => 0, "name" => 1, "version" => 2, "versionCode" => 3,
            "author" => 4, "description" => 5, _ => continue,
        };
        values[index] = Some(value.trim());
    }
    let mut warnings = Vec::new();
    let mut field = |index: usize, label: &str| {
        let raw = values[index].unwrap_or_default();
        let mut chars = raw.chars().filter(|c| !c.is_control());
        let text: String = chars.by_ref().take(MAX_FIELD_CHARS).collect();
        if raw.chars().any(char::is_control) {
            warnings.push(format!("{label}: control characters removed"));
        }
        if chars.next().is_some() { warnings.push(format!("{label}: truncated")); }
        if text.is_empty() { warnings.push(format!("{label}: missing, using default")); }
        text
    };
    let id = field(0, "id");
    let mut display_name = field(1, "name");
    let version = field(2, "version");
    let author = field(4, "author");
    let description = field(5, "description");
    if display_name.is_empty() { display_name = name.into(); }
    let version_code = values[3].and_then(|s| s.parse::<i64>().ok());
    if version_code.is_none() {
        warnings.push("versionCode: missing or invalid integer".into());
    }
    if values[0] != Some(name) { warnings.push("module.prop id differs from directory".into()); }
    Ok((Metadata { id, name: display_name, version, version_code, author, description },
        warnings, fingerprint))
}

pub(crate) fn entries(fd: RawFd) -> Result<Vec<Vec<u8>>, Error> {
    // SAFETY: duplicate a live fd; fdopendir takes ownership of the duplicate only.
    let duplicate = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 0) };
    if duplicate < 0 { return Err(io_error(std::io::Error::last_os_error(), "duplicate module directory")); }
    // SAFETY: duplicate is an owned directory descriptor.
    let directory = unsafe { libc::fdopendir(duplicate) };
    if directory.is_null() {
        let e = std::io::Error::last_os_error();
        // SAFETY: fdopendir failed and has not consumed duplicate.
        unsafe { libc::close(duplicate); }
        return Err(io_error(e, "enumerate module directory"));
    }
    struct Directory(*mut libc::DIR);
    impl Drop for Directory {
        fn drop(&mut self) {
            // SAFETY: this is the sole owner of the successful fdopendir result.
            unsafe { libc::closedir(self.0); }
        }
    }
    let directory = Directory(directory);
    let mut result = Vec::new();
    loop {
        // SAFETY: errno is thread-local, and readdir's return is read before the next call.
        unsafe { *errno_ptr() = 0; }
        // SAFETY: directory remains live until after this loop.
        let entry = unsafe { libc::readdir(directory.0) };
        if entry.is_null() {
            // SAFETY: errno is thread-local.
            let errno = unsafe { *errno_ptr() };
            if errno != 0 { return Err(io_error(std::io::Error::from_raw_os_error(errno), "read module directory")); }
            break;
        }
        // SAFETY: readdir initialized this entry and d_name is NUL-terminated.
        let name = unsafe { std::ffi::CStr::from_ptr((*entry).d_name.as_ptr()) }.to_bytes();
        if name == b"." || name == b".." { continue; }
        if result.len() == MAX_ENTRIES {
            return Err(error(ErrorKind::LimitExceeded, "module root has too many direct entries"));
        }
        result.push(name.to_vec());
    }
    Ok(result)
}
unsafe fn errno_ptr() -> *mut libc::c_int {
    #[cfg(target_os = "android")]
    { unsafe { libc::__errno() } }
    #[cfg(not(target_os = "android"))]
    { unsafe { libc::__errno_location() } }
}
