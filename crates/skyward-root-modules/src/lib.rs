//! Installed Root modules: bounded metadata and deferred marker changes.
//! This module never runs scripts or recursively deletes module content.
mod fs;
mod scan;
use std::os::fd::AsRawFd;
use std::path::PathBuf;

pub const SYSTEM_ROOT: &str = "/data/adb/modules";
pub const MAX_ENTRIES: usize = 1024;
pub const MAX_MODULES: usize = 512;
pub const MAX_PROP_BYTES: usize = 16 * 1024;
pub const MAX_FIELD_CHARS: usize = 512;
pub const MAX_DIRECTORY_BYTES: usize = 128;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RootModules { root: PathBuf }
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModuleKey {
    directory: String,
    root: PathBuf,
    root_identity: scan::Identity,
    module_identity: scan::Identity,
    prop: scan::Fingerprint,
}
impl ModuleKey { pub fn directory(&self) -> &str { &self.directory } }
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Metadata {
    pub id: String, pub name: String, pub version: String,
    pub version_code: Option<i64>, pub author: String, pub description: String,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Flags { pub enabled: bool, pub pending_remove: bool }
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Capability { CommonMarkers, CachedBootContent { initrc: bool, preinit: bool } }
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Module {
    pub key: ModuleKey, pub metadata: Metadata, pub flags: Flags,
    pub capability: Capability, pub warnings: Vec<String>,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScanIssue { pub entry: String, pub error: Error }
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Snapshot { pub modules: Vec<Module>, pub issues: Vec<ScanIssue>, pub read_only: bool }
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ErrorKind {
    RootMissing, NotDirectory, PermissionDenied, KeyUnavailable, ReadOnly, Symlink,
    InvalidName, InvalidMetadata, MetadataTooLarge, UnsafeMarker, LimitExceeded,
    StaleIdentity, PendingRemoval, CachedBootContent, Readback, Io,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Error {
    pub kind: ErrorKind, pub context: String, pub raw_os_error: Option<i32>,
    pub may_have_changed: bool,
}
impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:?}: {}", self.kind, self.context)
    }
}
impl std::error::Error for Error {}
fn valid_name(name: &[u8]) -> bool {
    (2..=MAX_DIRECTORY_BYTES).contains(&name.len()) && name[0].is_ascii_alphabetic()
        && name[1..].iter().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(b))
}

impl RootModules {
    pub fn system() -> Self { Self::at(SYSTEM_ROOT) }
    pub fn at(root: impl Into<PathBuf>) -> Self { Self { root: root.into() } }
    pub fn scan(&self) -> Result<Snapshot, Error> {
        let directory = fs::open_root(&self.root)?;
        let mut snapshot = Snapshot { modules: vec![], issues: vec![], read_only: fs::read_only(&directory)? };
        let mut entries = scan::entries(directory.as_raw_fd())?;
        entries.sort();
        for name in entries {
            let entry = String::from_utf8_lossy(&name).into_owned();
            let result = (|| {
                let Some(stat) = fs::stat_at(directory.as_raw_fd(), &name)? else { return Err(fs::error(ErrorKind::Io, "entry disappeared during scan")); };
                match stat.st_mode & libc::S_IFMT {
                    libc::S_IFLNK => return Err(fs::error(ErrorKind::Symlink, "symbolic link module")),
                    libc::S_IFDIR => {},
                    _ => return Ok(None),
                }
                if !valid_name(&name) { return Err(fs::error(ErrorKind::InvalidName, "invalid module directory name")); }
                self.read_module(&directory, &entry).map(Some)
            })();
            match result {
                Ok(Some(module)) => {
                    if snapshot.modules.len() == MAX_MODULES {
                        return Err(fs::error(ErrorKind::LimitExceeded, "valid module count exceeds the limit"));
                    }
                    snapshot.modules.push(module);
                },
                Ok(None) => {},
                Err(error) => snapshot.issues.push(ScanIssue { entry, error }),
            }
        }
        Ok(snapshot)
    }
    fn read_module(&self, root: &std::fs::File, name: &str) -> Result<Module, Error> {
        let directory = fs::open_directory(root.as_raw_fd(), name.as_bytes())?;
        self.read_open_module(root, &directory, name, None)
    }
    fn read_open_module(&self, root: &std::fs::File, directory: &std::fs::File, name: &str, expected: Option<&scan::Fingerprint>) -> Result<Module, Error> {
        let (metadata, warnings, prop) = scan::metadata(directory, name, expected)?;
        let flags = Flags { enabled: !fs::marker(directory.as_raw_fd(), b"disable")?, pending_remove: fs::marker(directory.as_raw_fd(), b"remove")? };
        let initrc = fs::stat_at(directory.as_raw_fd(), b"initrc")?.is_some();
        let preinit = fs::stat_at(directory.as_raw_fd(), b"preinit")?.is_some();
        let capability = if initrc || preinit {
            Capability::CachedBootContent { initrc, preinit }
        } else { Capability::CommonMarkers };
        Ok(Module {
            key: ModuleKey { directory: name.into(), root: self.root.clone(),
                root_identity: scan::Identity::of(root)?, module_identity: scan::Identity::of(directory)?, prop },
            metadata, warnings, flags,
            capability,
        })
    }
    fn verified(&self, key: &ModuleKey) -> Result<(std::fs::File, std::fs::File, Module), Error> {
        if self.root != key.root { return Err(fs::error(ErrorKind::StaleIdentity, "key belongs to another root")); }
        let stale = |mut e: Error| {
            if matches!(e.kind, ErrorKind::RootMissing | ErrorKind::NotDirectory | ErrorKind::Symlink)
                || e.raw_os_error == Some(libc::ENOENT) { e.kind = ErrorKind::StaleIdentity; }
            e
        };
        let root = fs::open_root(&self.root).map_err(stale)?;
        if scan::Identity::of(&root)? != key.root_identity { return Err(fs::error(ErrorKind::StaleIdentity, "root directory was replaced")); }
        let directory = fs::open_directory(root.as_raw_fd(), key.directory.as_bytes()).map_err(stale)?;
        if scan::Identity::of(&directory)? != key.module_identity { return Err(fs::error(ErrorKind::StaleIdentity, "module directory was replaced")); }
        let current = self.read_open_module(&root, &directory, &key.directory, Some(&key.prop)).map_err(stale)?;
        Ok((root, directory, current))
    }
    fn readback(&self, key: &ModuleKey, changed: bool, expected: impl FnOnce(Flags) -> bool) -> Result<Module, Error> {
        let (_, _, module) = self.verified(key).map_err(|mut error| {
            if changed {
                error.kind = ErrorKind::Readback;
                error.may_have_changed = true;
            }
            error
        })?;
        if !expected(module.flags) {
            let mut error = fs::error(ErrorKind::Readback, "marker readback differs from requested state");
            error.may_have_changed = changed;
            return Err(error);
        }
        Ok(module)
    }
    pub fn set_enabled(&self, key: &ModuleKey, enabled: bool) -> Result<Module, Error> {
        let (_root, directory, current) = self.verified(key)?;
        if current.capability != Capability::CommonMarkers {
            return Err(fs::error(ErrorKind::CachedBootContent, "module has early-boot cached content"));
        }
        if current.flags.pending_remove {
            return Err(fs::error(ErrorKind::PendingRemoval, "module is already marked for removal"));
        }
        if current.flags.enabled == enabled { return Ok(current); }
        if fs::read_only(&directory)? { return Err(fs::error(ErrorKind::ReadOnly, "module filesystem is read-only")); }
        let changed = if enabled { fs::remove_marker(&directory, b"disable")? } else { fs::create_marker(&directory, b"disable")? };
        self.readback(&current.key, changed, |flags| flags.enabled == enabled && !flags.pending_remove)
    }
    pub fn mark_remove(&self, key: &ModuleKey) -> Result<Module, Error> {
        let (_root, directory, current) = self.verified(key)?;
        if current.capability != Capability::CommonMarkers {
            return Err(fs::error(ErrorKind::CachedBootContent, "module has early-boot cached content"));
        }
        if current.flags.pending_remove { return Ok(current); }
        if fs::read_only(&directory)? { return Err(fs::error(ErrorKind::ReadOnly, "module filesystem is read-only")); }
        let changed = fs::create_marker(&directory, b"remove")?;
        self.readback(&current.key, changed, |flags| flags.pending_remove)
    }
}
