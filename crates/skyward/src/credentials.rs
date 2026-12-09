//! A user0-only credential Module; callers decide when an unlock succeeded.
//! Storage is permission-protected plaintext, not hardware-backed encryption.
//! One writer owns this store. An existing staging entry is left untouched.

use anyhow::{Context, Result, ensure};
use std::ffi::{CStr, CString};
use std::fmt;
use std::fs::{File, Permissions};
use std::io::{ErrorKind, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};

const ENTRY: &CStr = c"user0.v1";
const STAGING: &CStr = c"user0.v1.new";
const MAGIC: &[u8; 8] = b"SWCRED\0\x01";
const HEADER_BYTES: usize = 16;
const MAX_CREDENTIAL_BYTES: usize = 4096;
const MAX_FILE_BYTES: usize = HEADER_BYTES + MAX_CREDENTIAL_BYTES;
const DIRECTORY_FLAGS: i32 =
    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;

pub(crate) struct Secret(String);

impl Secret {
    pub(crate) fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("Secret([REDACTED])")
    }
}

/// The same filesystem Interface backs Android and ordinary host fixtures.
/// `directory` is a dedicated private folder under an existing parent.
pub(crate) struct Store {
    directory: PathBuf,
}

impl Store {
    pub(crate) fn at(directory: &Path) -> Self {
        Self {
            directory: directory.to_owned(),
        }
    }

    pub(crate) fn read(&self) -> Result<Option<Secret>> {
        let Some(directory) = self.open_directory(false)? else {
            return Ok(None);
        };
        if !check_entry(&directory, ENTRY)? {
            return Ok(None);
        }
        // NONBLOCK keeps a raced-in FIFO from blocking before fstat checks it.
        let file = opened(unsafe {
            libc::openat(
                directory.as_raw_fd(),
                ENTRY.as_ptr(),
                libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK,
            )
        })
        .context("open owner credential")?;
        check_file(&file)?;
        ensure!(
            file.metadata().context("inspect owner credential")?.len() <= MAX_FILE_BYTES as u64,
            "owner credential file exceeds its limit"
        );
        let mut bytes = Vec::new();
        file.take((MAX_FILE_BYTES + 1) as u64)
            .read_to_end(&mut bytes)
            .context("read owner credential")?;
        ensure!(
            bytes.len() >= HEADER_BYTES && bytes.len() <= MAX_FILE_BYTES,
            "invalid owner credential file size"
        );
        ensure!(
            &bytes[..8] == MAGIC && bytes[8..12] == [0; 4],
            "invalid owner credential format"
        );
        let size =
            u32::from_le_bytes(bytes[12..16].try_into().expect("checked header size")) as usize;
        ensure!(
            size == bytes.len() - HEADER_BYTES,
            "invalid owner credential payload size"
        );
        let text = std::str::from_utf8(&bytes[HEADER_BYTES..])
            .map_err(|_| anyhow::anyhow!("invalid owner credential encoding"))?;
        validate_input(text)?;
        Ok(Some(Secret(text.to_owned())))
    }

    /// Call only after a successful manual owner unlock and an enabled remember choice.
    pub(crate) fn write(&self, credential: &str) -> Result<()> {
        validate_input(credential)?;
        let directory = self
            .open_directory(true)?
            .context("owner credential folder missing")?;
        check_entry(&directory, ENTRY)?;
        let mut file = opened(unsafe {
            libc::openat(
                directory.as_raw_fd(),
                STAGING.as_ptr(),
                libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                0o600,
            )
        })
        .context("create owner credential staging file")?;
        let mut renamed = false;
        let result = (|| -> Result<()> {
            file.set_permissions(Permissions::from_mode(0o600))
                .context("protect owner credential staging file")?;
            file.write_all(MAGIC)
                .context("write owner credential format")?;
            file.write_all(&0u32.to_le_bytes())
                .context("write owner credential owner")?;
            file.write_all(&(credential.len() as u32).to_le_bytes())
                .context("write owner credential length")?;
            file.write_all(credential.as_bytes())
                .context("write owner credential payload")?;
            file.sync_all()
                .context("sync owner credential staging file")?;
            check_entry(&directory, ENTRY)?;
            let moved = unsafe {
                libc::renameat(
                    directory.as_raw_fd(),
                    STAGING.as_ptr(),
                    directory.as_raw_fd(),
                    ENTRY.as_ptr(),
                )
            };
            syscall(moved).context("replace owner credential")?;
            renamed = true;
            directory.sync_all().context("sync owner credential folder")
        })();
        if !renamed {
            // Only an entry exclusively created by this operation is removed.
            unsafe {
                libc::unlinkat(directory.as_raw_fd(), STAGING.as_ptr(), 0);
            }
        }
        result
    }

    pub(crate) fn forget(&self) -> Result<()> {
        let Some(directory) = self.open_directory(false)? else {
            return Ok(());
        };
        if !check_entry(&directory, ENTRY)? {
            return Ok(());
        }
        syscall(unsafe { libc::unlinkat(directory.as_raw_fd(), ENTRY.as_ptr(), 0) })
            .context("remove owner credential")?;
        directory.sync_all().context("sync owner credential folder")
    }

    fn open_directory(&self, create: bool) -> Result<Option<File>> {
        let leaf = self
            .directory
            .file_name()
            .context("invalid owner credential folder")?;
        let parent = self
            .directory
            .parent()
            .context("invalid owner credential parent")?;
        let Some(parent) = walk_directory(parent)? else {
            ensure!(!create, "owner credential parent missing");
            return Ok(None);
        };
        let leaf = CString::new(leaf.as_bytes())
            .map_err(|_| anyhow::anyhow!("invalid owner credential folder"))?;
        let mut opened_directory =
            opened(unsafe { libc::openat(parent.as_raw_fd(), leaf.as_ptr(), DIRECTORY_FLAGS) });
        let mut created = false;
        if opened_directory
            .as_ref()
            .is_err_and(|error| error.kind() == ErrorKind::NotFound)
        {
            if !create {
                return Ok(None);
            }
            let made = syscall(unsafe { libc::mkdirat(parent.as_raw_fd(), leaf.as_ptr(), 0o700) });
            match made {
                Ok(()) => created = true,
                Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error).context("make owner credential folder"),
            }
            opened_directory =
                opened(unsafe { libc::openat(parent.as_raw_fd(), leaf.as_ptr(), DIRECTORY_FLAGS) });
        }
        let directory = opened_directory.context("open owner credential folder")?;
        if created {
            directory
                .set_permissions(Permissions::from_mode(0o700))
                .context("protect owner credential folder")?;
            parent.sync_all().context("sync owner credential parent")?;
        }
        let metadata = directory
            .metadata()
            .context("inspect owner credential folder")?;
        ensure!(
            metadata.is_dir()
                && metadata.uid() == unsafe { libc::geteuid() }
                && metadata.mode() & 0o7777 == 0o700,
            "owner credential folder is not private"
        );
        Ok(Some(directory))
    }
}

fn validate_input(credential: &str) -> Result<()> {
    ensure!(
        !credential.is_empty() && credential.len() <= MAX_CREDENTIAL_BYTES,
        "invalid owner credential length"
    );
    ensure!(
        !credential.as_bytes().contains(&0),
        "invalid owner credential encoding"
    );
    Ok(())
}

/// Walk existing ancestors by descriptor; no ancestor or leaf follows a link.
fn walk_directory(path: &Path) -> Result<Option<File>> {
    let anchor = if path.is_absolute() { c"/" } else { c"." };
    let mut directory = opened(unsafe { libc::open(anchor.as_ptr(), DIRECTORY_FLAGS) })
        .context("open owner credential parent anchor")?;
    for part in path.components() {
        let name = match part {
            Component::RootDir | Component::CurDir => continue,
            Component::Normal(name) => CString::new(name.as_bytes())
                .map_err(|_| anyhow::anyhow!("invalid owner credential parent"))?,
            _ => anyhow::bail!("invalid owner credential parent"),
        };
        match opened(unsafe { libc::openat(directory.as_raw_fd(), name.as_ptr(), DIRECTORY_FLAGS) })
        {
            Ok(next) => directory = next,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error).context("open owner credential parent"),
        }
    }
    Ok(Some(directory))
}

fn opened(fd: i32) -> std::io::Result<File> {
    if fd < 0 {
        Err(std::io::Error::last_os_error())
    } else {
        // open/openat returned a fresh descriptor, now owned exactly once.
        Ok(unsafe { File::from_raw_fd(fd) })
    }
}

fn syscall(result: i32) -> std::io::Result<()> {
    if result < 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn check_entry(directory: &File, name: &CStr) -> Result<bool> {
    let mut metadata = std::mem::MaybeUninit::<libc::stat>::uninit();
    let status = unsafe {
        libc::fstatat(
            directory.as_raw_fd(),
            name.as_ptr(),
            metadata.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if status < 0 {
        let error = std::io::Error::last_os_error();
        if error.kind() == ErrorKind::NotFound {
            return Ok(false);
        }
        return Err(error).context("inspect owner credential entry");
    }
    let metadata = unsafe { metadata.assume_init() };
    ensure!(
        metadata.st_mode & libc::S_IFMT == libc::S_IFREG && metadata.st_nlink == 1,
        "owner credential entry is not an unlinked regular file"
    );
    ensure!(
        metadata.st_uid == unsafe { libc::geteuid() } && metadata.st_mode & 0o7777 == 0o600,
        "owner credential file is not private"
    );
    Ok(true)
}

fn check_file(file: &File) -> Result<()> {
    let metadata = file.metadata().context("inspect open owner credential")?;
    ensure!(
        metadata.is_file() && metadata.nlink() == 1,
        "owner credential entry is not an unlinked regular file"
    );
    ensure!(
        metadata.uid() == unsafe { libc::geteuid() } && metadata.mode() & 0o7777 == 0o600,
        "owner credential file is not private"
    );
    Ok(())
}

#[cfg(target_os = "android")]
const DIRECTORY: &str = "/metadata/skyward-credentials";

#[cfg(target_os = "android")]
pub(crate) fn read() -> Result<Option<Secret>> {
    crate::settings::with_metadata(|| Store::at(Path::new(DIRECTORY)).read())
}

#[cfg(target_os = "android")]
pub(crate) fn write(credential: &str) -> Result<()> {
    writable_metadata(|| Store::at(Path::new(DIRECTORY)).write(credential))
}

#[cfg(target_os = "android")]
pub(crate) fn forget() -> Result<()> {
    writable_metadata(|| Store::at(Path::new(DIRECTORY)).forget())
}

#[cfg(target_os = "android")]
fn writable_metadata<T>(work: impl FnOnce() -> Result<T>) -> Result<T> {
    crate::settings::with_metadata(|| {
        skyward_vab::metadata_writable(true)?;
        let done = work();
        // Restore read-only even when the store operation failed.
        let restored = skyward_vab::metadata_writable(false);
        let value = done?;
        restored?;
        Ok(value)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::symlink;

    // On-disk fixtures are literal specifications, not encoded by implementation helpers.
    fn fixture_file(directory: &Path, bytes: &[u8]) {
        fs::create_dir_all(directory).unwrap();
        fs::set_permissions(directory, Permissions::from_mode(0o700)).unwrap();
        let file = directory.join("user0.v1");
        fs::write(&file, bytes).unwrap();
        fs::set_permissions(&file, Permissions::from_mode(0o600)).unwrap();
    }

    #[test]
    fn private_permissions_and_complete_replacement_are_part_of_the_interface() {
        let temporary = tempfile::tempdir().unwrap();
        let directory = temporary.path().join("owner");
        let store = Store::at(&directory);
        let maximum = "X".repeat(4096);
        store.write(&maximum).unwrap();
        assert_eq!(store.read().unwrap().unwrap().expose(), maximum);
        assert_eq!(
            fs::symlink_metadata(&directory)
                .unwrap()
                .permissions()
                .mode()
                & 0o7777,
            0o700
        );
        let path = directory.join("user0.v1");
        assert_eq!(
            fs::symlink_metadata(&path).unwrap().permissions().mode() & 0o7777,
            0o600
        );
        assert_eq!(fs::metadata(&path).unwrap().len(), 4112);
        // Keeping the former inode open proves replacement, rather than in-place truncation.
        let mut former = File::open(&path).unwrap();
        store.write("new").unwrap();
        let mut previous_bytes = Vec::new();
        former.read_to_end(&mut previous_bytes).unwrap();
        assert_eq!(previous_bytes.len(), 4112);
        assert_eq!(store.read().unwrap().unwrap().expose(), "new");
        assert_eq!(
            fs::read(&path).unwrap(),
            b"SWCRED\0\x01\0\0\0\0\x03\0\0\0new"
        );
        assert!(!directory.join("user0.v1.new").exists());
    }

    #[test]
    fn unsafe_links_and_nonregular_entries_leave_originals_intact() {
        let temporary = tempfile::tempdir().unwrap();
        for kind in ["symlink", "dangling", "hardlink", "directory", "fifo"] {
            let directory = temporary.path().join(kind);
            fs::create_dir(&directory).unwrap();
            fs::set_permissions(&directory, Permissions::from_mode(0o700)).unwrap();
            let original = temporary.path().join(format!("{kind}-original"));
            fs::write(&original, b"original-must-stay").unwrap();
            fs::set_permissions(&original, Permissions::from_mode(0o600)).unwrap();
            let entry = directory.join("user0.v1");
            match kind {
                "symlink" => symlink(&original, &entry).unwrap(),
                "dangling" => symlink(temporary.path().join("absent-original"), &entry).unwrap(),
                "hardlink" => fs::hard_link(&original, &entry).unwrap(),
                "directory" => fs::create_dir(&entry).unwrap(),
                "fifo" => {
                    let name = CString::new(entry.as_os_str().as_bytes()).unwrap();
                    assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
                }
                _ => unreachable!(),
            }
            let before = fs::symlink_metadata(&entry).unwrap();
            let store = Store::at(&directory);
            assert!(store.read().is_err(), "read should reject {kind}");
            assert!(
                store.write("new-value").is_err(),
                "write should reject {kind}"
            );
            assert!(store.forget().is_err(), "forget should reject {kind}");
            assert_eq!(fs::read(&original).unwrap(), b"original-must-stay");
            assert_eq!(fs::symlink_metadata(&entry).unwrap().ino(), before.ino());
        }
        let original_folder = temporary.path().join("original-folder");
        fs::create_dir(&original_folder).unwrap();
        fs::set_permissions(&original_folder, Permissions::from_mode(0o700)).unwrap();
        let linked_folder = temporary.path().join("linked-folder");
        symlink(&original_folder, &linked_folder).unwrap();
        let linked_store = Store::at(&linked_folder);
        assert!(linked_store.read().is_err());
        assert!(linked_store.write("new-value").is_err());
        assert!(linked_store.forget().is_err());
        let linked_ancestor = Store::at(&linked_folder.join("owner"));
        assert!(linked_ancestor.write("new-value").is_err());
        assert_eq!(fs::read_dir(&original_folder).unwrap().count(), 0);
    }

    #[test]
    fn malformed_files_are_bounded_reported_and_never_rewritten_by_read() {
        let temporary = tempfile::tempdir().unwrap();
        // Magic, owner, length and payload bytes are an independent v1 fixture.
        let valid = b"SWCRED\0\x01\0\0\0\0\x03\0\0\0pin".to_vec();
        let mut cases = vec![
            Vec::new(),
            b"reference-raw-sentinel".to_vec(),
            b"SKYC1legacy-sentinel".to_vec(),
            valid[..15].to_vec(),
            b"SWCRED\0\x01\0\0\0\0\0\0\0\0".to_vec(),
            b"SWCRED\0\x01\0\0\0\0\x01\0\0\0\xff".to_vec(),
            b"SWCRED\0\x01\0\0\0\0\x01\0\0\0\0".to_vec(),
            b"L".repeat(4113),
        ];
        let mut future = valid.clone();
        future[7] = 2;
        cases.push(future);
        let mut other_user = valid.clone();
        other_user[8] = 10;
        cases.push(other_user);
        let mut wrong_length = valid.clone();
        wrong_length[12] = 4;
        cases.push(wrong_length);
        let mut enormous_length = valid.clone();
        enormous_length[12..16].fill(0xff);
        cases.push(enormous_length);
        let mut trailing = valid.clone();
        trailing.push(1);
        cases.push(trailing);
        for (index, bytes) in cases.into_iter().enumerate() {
            let directory = temporary.path().join(format!("malformed-{index}"));
            fixture_file(&directory, &bytes);
            let store = Store::at(&directory);
            let error = store.read().expect_err("malformed bytes must fail");
            let diagnostic = format!("{error:#} {error:?}");
            assert!(!diagnostic.contains("sentinel"));
            assert_eq!(fs::read(directory.join("user0.v1")).unwrap(), bytes);
        }
        let directory = temporary.path().join("valid-fixture");
        fixture_file(&directory, &valid);
        assert_eq!(
            Store::at(&directory).read().unwrap().unwrap().expose(),
            "pin"
        );
    }

    #[test]
    fn staging_collisions_never_truncate_previous_or_unrelated_files() {
        let temporary = tempfile::tempdir().unwrap();
        for kind in ["file", "symlink", "directory"] {
            let directory = temporary.path().join(kind);
            let store = Store::at(&directory);
            store.write("previous-owner-value").unwrap();
            let original = fs::read(directory.join("user0.v1")).unwrap();
            let unrelated = temporary.path().join(format!("{kind}-unrelated"));
            fs::write(&unrelated, b"leave-this-alone").unwrap();
            let staging = directory.join("user0.v1.new");
            match kind {
                "file" => fs::write(&staging, b"stale-not-ours").unwrap(),
                "symlink" => symlink(&unrelated, &staging).unwrap(),
                "directory" => fs::create_dir(&staging).unwrap(),
                _ => unreachable!(),
            }
            let before = fs::symlink_metadata(&staging).unwrap();
            assert!(store.write("replacement").is_err());
            assert_eq!(
                store.read().unwrap().unwrap().expose(),
                "previous-owner-value"
            );
            assert_eq!(fs::read(directory.join("user0.v1")).unwrap(), original);
            assert_eq!(fs::read(&unrelated).unwrap(), b"leave-this-alone");
            assert_eq!(fs::symlink_metadata(&staging).unwrap().ino(), before.ino());
            if kind == "file" {
                assert_eq!(fs::read(staging).unwrap(), b"stale-not-ours");
            }
        }
    }

    #[test]
    fn permissive_existing_folder_or_file_is_rejected_without_chmod_or_rewrite() {
        let temporary = tempfile::tempdir().unwrap();
        let directory = temporary.path().join("owner");
        let store = Store::at(&directory);
        store.write("previous-owner-value").unwrap();
        fs::set_permissions(&directory, Permissions::from_mode(0o755)).unwrap();
        assert!(store.read().is_err());
        assert!(store.write("replacement").is_err());
        assert!(store.forget().is_err());
        assert_eq!(
            fs::metadata(&directory).unwrap().permissions().mode() & 0o7777,
            0o755
        );
        fs::set_permissions(&directory, Permissions::from_mode(0o700)).unwrap();
        let entry = directory.join("user0.v1");
        let original = fs::read(&entry).unwrap();
        fs::set_permissions(&entry, Permissions::from_mode(0o644)).unwrap();
        assert!(store.read().is_err());
        assert!(store.write("replacement").is_err());
        assert!(store.forget().is_err());
        assert_eq!(fs::read(&entry).unwrap(), original);
        assert_eq!(
            fs::metadata(&entry).unwrap().permissions().mode() & 0o7777,
            0o644
        );
    }

    #[test]
    fn owner_credential_survives_reopen_and_forget_is_idempotent() {
        let temporary = tempfile::tempdir().unwrap();
        let directory = temporary.path().join("owner");
        let store = Store::at(&directory);
        assert!(store.read().unwrap().is_none());
        store.write("unicode-凭据 42").unwrap();
        assert_eq!(
            Store::at(&directory).read().unwrap().unwrap().expose(),
            "unicode-凭据 42"
        );
        store.write("replacement-73").unwrap();
        assert_eq!(store.read().unwrap().unwrap().expose(), "replacement-73");
        store.forget().unwrap();
        assert!(store.read().unwrap().is_none());
        store.forget().unwrap();
    }

    #[test]
    fn invalid_input_keeps_the_last_successful_credential_and_exposes_no_secret() {
        let temporary = tempfile::tempdir().unwrap();
        let directory = temporary.path().join("owner");
        let store = Store::at(&directory);
        store.write("previous-owner-value").unwrap();
        for invalid in [
            String::new(),
            "S".repeat(4097),
            "invalid\0sentinel".to_owned(),
        ] {
            let error = store
                .write(&invalid)
                .expect_err("invalid input must fail before replacement");
            let diagnostic = format!("{error:#} {error:?}");
            assert!(!diagnostic.contains("previous-owner-value"));
            assert!(!diagnostic.contains("sentinel"));
            if !invalid.is_empty() {
                assert!(!diagnostic.contains(&invalid));
            }
            assert_eq!(
                store.read().unwrap().unwrap().expose(),
                "previous-owner-value"
            );
        }
        assert_eq!(
            format!("{:?}", store.read().unwrap().unwrap()),
            "Secret([REDACTED])"
        );
        let fresh = Store::at(&temporary.path().join("fresh"));
        assert!(fresh.write("").is_err());
        assert!(fresh.read().unwrap().is_none());
    }
}
