//! Exclusive creation in a pinned destination directory.
//!
//! Names are literal single Unix entries. No operation overwrites or recursively
//! creates parents. All metadata reads/writes use pinned descriptors. On an error
//! after creation, the empty entry is retained and the error says it may remain;
//! there is deliberately no pathname cleanup that could remove a replacement.
//!
//! `mkdirat` does not return an FD. We compare a no-follow `fstatat` observation
//! with the opened directory FD before modifying it, and check the name again
//! after initialization. This detects replacements after the first observation,
//! but cannot prove identity against a same-privilege adversary replacing it
//! between `mkdirat` and that observation. This is not atomic mkdir-and-open.
//! Namespace changes after the final observation also remain possible. `Created`
//! reports the submitted path, which may be stale if its parent was renamed.
use crate::{Keeps, Ownership};
use anyhow::{Context, Result};
use std::ffi::{CString, OsStr};
use std::fs::File;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CreateKind {
    File,
    Folder,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Created {
    pub path: PathBuf,
    pub kind: CreateKind,
}

pub fn create_entry(
    into: &Path,
    name: &OsStr,
    kind: CreateKind,
    ownership: Ownership,
) -> Result<Created> {
    anyhow::ensure!(into.is_absolute(), "destination must be absolute");
    let bytes = name.as_bytes();
    anyhow::ensure!(
        !bytes.is_empty()
            && bytes != b"."
            && bytes != b".."
            && !bytes.contains(&b'/')
            && !bytes.contains(&0),
        "name must be one nonempty literal entry"
    );
    anyhow::ensure!(bytes.len() <= 255, "name exceeds 255 bytes");
    anyhow::ensure!(
        !bytes.iter().any(|b| *b < 32 || *b == 127),
        "name contains a display control character"
    );
    if let Some(name) = name.to_str() {
        anyhow::ensure!(
            !name.chars().any(char::is_control),
            "name contains a display control character"
        );
    }
    let path = CString::new(into.as_os_str().as_bytes())?;
    let parent = unsafe {
        libc::open(
            path.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
        )
    };
    if parent < 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    let parent = unsafe { File::from_raw_fd(parent) };
    #[cfg(test)]
    checkpoint(Stage::ParentPinned)?;
    let policy = Policy::read(&parent, ownership, kind)?;
    let name_c = CString::new(name.as_bytes())?;
    let max = unsafe { libc::fpathconf(parent.as_raw_fd(), libc::_PC_NAME_MAX) };
    anyhow::ensure!(
        max <= 0 || bytes.len() <= max as usize,
        "name exceeds destination NAME_MAX"
    );
    let partial = || {
        format!(
            "{} was created but initialization or identity verification failed; empty entry may remain; inspect before retrying",
            into.join(name).display()
        )
    };
    let mut observed = None;
    let fd = if kind == CreateKind::Folder {
        if unsafe { libc::mkdirat(parent.as_raw_fd(), name_c.as_ptr(), 0o700) } != 0 {
            return Err(creation_error(into.join(name)));
        }
        let stat = inspect_at(&parent, &name_c).with_context(partial)?;
        anyhow::ensure!(
            stat.st_mode & libc::S_IFMT == libc::S_IFDIR,
            "{}",
            partial()
        );
        observed = Some((stat.st_dev, stat.st_ino));
        #[cfg(test)]
        checkpoint(Stage::FolderObserved).with_context(partial)?;
        unsafe {
            libc::openat(
                parent.as_raw_fd(),
                name_c.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC | libc::O_NOFOLLOW,
            )
        }
    } else {
        unsafe {
            libc::openat(
                parent.as_raw_fd(),
                name_c.as_ptr(),
                libc::O_CREAT | libc::O_EXCL | libc::O_WRONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW,
                0o600,
            )
        }
    };
    if fd < 0 {
        if kind == CreateKind::Folder {
            return Err(std::io::Error::last_os_error()).with_context(partial);
        }
        return Err(creation_error(into.join(name)));
    }
    let file = unsafe { File::from_raw_fd(fd) };
    let metadata = file.metadata().with_context(partial)?;
    let identity = (metadata.dev(), metadata.ino());
    anyhow::ensure!(
        observed.is_none_or(|expected| expected == identity),
        "{}: directory identity changed",
        partial()
    );
    let initialized = (|| -> Result<()> {
        #[cfg(test)]
        checkpoint(Stage::ChildPinned)?;
        policy.apply(&file)?;
        let current = inspect_at(&parent, &name_c)?;
        anyhow::ensure!(
            (current.st_dev, current.st_ino) == identity,
            "new entry identity changed"
        );
        Ok(())
    })();
    initialized.with_context(partial)?;
    Ok(Created {
        path: into.join(name),
        kind,
    })
}

fn inspect_at(parent: &File, name: &CString) -> Result<libc::stat> {
    let mut stat = unsafe { std::mem::zeroed() };
    syscall(unsafe {
        libc::fstatat(
            parent.as_raw_fd(),
            name.as_ptr(),
            &mut stat,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    })
    .context("inspect new entry without following links")?;
    Ok(stat)
}

struct Policy {
    keeps: Keeps,
    owner: Option<(u32, u32)>,
    label: Option<Vec<u8>>,
    mode: u32,
}
impl Policy {
    fn read(parent: &File, ownership: Ownership, kind: CreateKind) -> Result<Self> {
        let keeps = keeps_fd(parent)?;
        let metadata = parent.metadata().context("inspect pinned destination")?;
        let own = ownership != Ownership::Kept;
        anyhow::ensure!(
            !own || keeps.owner,
            "destination filesystem keeps no owners to give new entries"
        );
        let mode = if ownership == Ownership::Shared {
            metadata.mode()
                & if kind == CreateKind::File {
                    0o666
                } else {
                    0o777
                }
        } else if kind == CreateKind::File {
            0o600
        } else {
            0o700
        };
        Ok(Self {
            keeps,
            owner: own.then_some((metadata.uid(), metadata.gid())),
            label: if own && keeps.xattrs {
                label_fd(parent)?
            } else {
                None
            },
            mode,
        })
    }
    fn apply(&self, file: &File) -> Result<()> {
        if let Some(label) = &self.label {
            set_label_fd(file, label)?;
        }
        if let Some((uid, gid)) = self.owner {
            syscall(unsafe { libc::fchown(file.as_raw_fd(), uid, gid) })
                .context("give new entry its owner")?;
        }
        // Also clear inherited setgid on directories, including Kept without a source.
        if self.keeps.mode {
            syscall(unsafe { libc::fchmod(file.as_raw_fd(), self.mode as libc::mode_t) })
                .context("give new entry its permissions")?;
        }
        Ok(())
    }
}
fn syscall(result: libc::c_int) -> std::io::Result<()> {
    if result < 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}
#[cfg(target_os = "android")]
fn keeps_fd(parent: &File) -> Result<Keeps> {
    let mut stat: libc::statfs = unsafe { std::mem::zeroed() };
    syscall(unsafe { libc::fstatfs(parent.as_raw_fd(), &mut stat) })
        .context("inspect pinned destination filesystem")?;
    let native = ![
        libc::MSDOS_SUPER_MAGIC as u64,
        0x2011_bab0,
        libc::FUSE_SUPER_MAGIC as u64,
        0x5dca_2df5,
    ]
    .contains(&(stat.f_type as u64));
    Ok(Keeps {
        owner: native,
        mode: native,
        xattrs: native,
    })
}
#[cfg(not(target_os = "android"))]
fn keeps_fd(_parent: &File) -> Result<Keeps> {
    Ok(Keeps {
        owner: true,
        mode: true,
        xattrs: false,
    })
}
#[cfg(target_os = "android")]
fn label_fd(parent: &File) -> Result<Option<Vec<u8>>> {
    let mut label = vec![0u8; 256];
    let length = unsafe {
        libc::fgetxattr(
            parent.as_raw_fd(),
            c"security.selinux".as_ptr(),
            label.as_mut_ptr().cast(),
            label.len(),
        )
    };
    if length < 0 {
        return Err(std::io::Error::last_os_error())
            .context("read pinned destination SELinux label");
    }
    label.truncate(length as usize);
    Ok(Some(label))
}
#[cfg(not(target_os = "android"))]
fn label_fd(_parent: &File) -> Result<Option<Vec<u8>>> {
    Ok(None)
}
#[cfg(target_os = "android")]
fn set_label_fd(file: &File, label: &[u8]) -> Result<()> {
    syscall(unsafe {
        libc::fsetxattr(
            file.as_raw_fd(),
            c"security.selinux".as_ptr(),
            label.as_ptr().cast(),
            label.len(),
            0,
        )
    })
    .context("give new entry its SELinux label")
}
#[cfg(not(target_os = "android"))]
fn set_label_fd(_file: &File, _label: &[u8]) -> Result<()> {
    Ok(())
}

fn creation_error(path: PathBuf) -> anyhow::Error {
    let error = std::io::Error::last_os_error();
    if error.kind() == std::io::ErrorKind::AlreadyExists {
        crate::Taken(path).into()
    } else {
        anyhow::Error::new(error).context(format!("create {}", path.display()))
    }
}

#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stage {
    ParentPinned,
    FolderObserved,
    ChildPinned,
}
#[cfg(test)]
type Hook = Box<dyn FnMut(Stage) -> Result<()>>;
#[cfg(test)]
thread_local! { static HOOK: std::cell::RefCell<Option<Hook>> = std::cell::RefCell::new(None); }
#[cfg(test)]
fn checkpoint(stage: Stage) -> Result<()> {
    HOOK.with(|hook| match hook.borrow_mut().as_mut() {
        Some(hook) => hook(stage),
        None => Ok(()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::bail;
    use std::fs;
    use std::os::unix::fs::MetadataExt;
    use std::sync::atomic::{AtomicUsize, Ordering};
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    fn temp() -> PathBuf {
        let root = std::env::var_os("SKYWARD_CREATE_TEST_ROOT")
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                    .join("../../.work/qa/r11-browser-files-t2-20261127-v1/temp")
            });
        fs::create_dir_all(&root).unwrap();
        loop {
            let path = root.join(format!(
                "{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            match fs::create_dir(&path) {
                Ok(()) => return path,
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => panic!("create QA scratch directory: {error}"),
            }
        }
    }
    #[test]
    fn structural_and_display_names_are_validated_before_io() {
        let into = temp();
        for name in [
            "",
            ".",
            "..",
            "../escape",
            "/absolute",
            "a/b",
            "a\0b",
            "line\nbreak",
            "tab\tname",
            "\u{7f}",
        ] {
            assert!(
                create_entry(&into, OsStr::new(name), CreateKind::File, Ownership::Kept).is_err(),
                "accepted {name:?}"
            );
        }
        assert!(
            create_entry(
                &into,
                OsStr::new(&"x".repeat(256)),
                CreateKind::File,
                Ownership::Kept
            )
            .is_err()
        );
        assert!(
            create_entry(
                Path::new("relative"),
                OsStr::new("x"),
                CreateKind::File,
                Ownership::Kept
            )
            .is_err()
        );
        assert_eq!(fs::read_dir(&into).unwrap().count(), 0);
    }
    #[test]
    fn taken_entries_and_symlink_targets_remain_unchanged() {
        use std::os::unix::fs::symlink;
        let into = temp();
        fs::write(into.join("file"), b"original").unwrap();
        fs::create_dir(into.join("dir")).unwrap();
        symlink("file", into.join("link")).unwrap();
        symlink("absent", into.join("dangling")).unwrap();
        for name in ["file", "dir", "link", "dangling"] {
            let before = fs::symlink_metadata(into.join(name)).unwrap();
            for kind in [CreateKind::File, CreateKind::Folder] {
                let error =
                    create_entry(&into, OsStr::new(name), kind, Ownership::Shared).unwrap_err();
                assert!(
                    error.downcast_ref::<crate::Taken>().is_some(),
                    "{name}: {error:#}"
                );
            }
            let after = fs::symlink_metadata(into.join(name)).unwrap();
            assert_eq!(
                (before.dev(), before.ino(), before.mode()),
                (after.dev(), after.ino(), after.mode())
            );
        }
        assert_eq!(fs::read(into.join("file")).unwrap(), b"original");
        assert!(!into.join("absent").exists());
    }
    #[test]
    fn unicode_spaces_dotfiles_and_byte_names_are_preserved() {
        for name in [
            OsStr::new(" 中文 & 名称 "),
            OsStr::new(".hidden"),
            OsStr::from_bytes(b"byte-\xff"),
        ] {
            let into = temp();
            let made = create_entry(&into, name, CreateKind::File, Ownership::Kept).unwrap();
            assert_eq!(made.path.file_name(), Some(name));
            assert_eq!(
                fs::read_dir(into)
                    .unwrap()
                    .next()
                    .unwrap()
                    .unwrap()
                    .file_name(),
                name
            );
        }
    }
    #[test]
    fn ownership_modes_strip_privilege_and_file_execute_bits() {
        use std::os::unix::fs::PermissionsExt;
        for (ownership, file_mode, folder_mode) in [
            (Ownership::Kept, 0o600, 0o700),
            (Ownership::Folder, 0o600, 0o700),
            (Ownership::Shared, 0o640, 0o750),
        ] {
            let into = temp();
            fs::set_permissions(&into, fs::Permissions::from_mode(0o6750)).unwrap();
            let parent = fs::metadata(&into).unwrap();
            for (name, kind, expected) in [
                ("file", CreateKind::File, file_mode),
                ("dir", CreateKind::Folder, folder_mode),
            ] {
                let made = create_entry(&into, OsStr::new(name), kind, ownership).unwrap();
                let actual = fs::metadata(made.path).unwrap();
                assert_eq!(actual.mode() & 0o7777, expected);
                if ownership != Ownership::Kept {
                    assert_eq!((actual.uid(), actual.gid()), (parent.uid(), parent.gid()));
                }
            }
        }
    }
    fn set_hook(hook: impl FnMut(Stage) -> Result<()> + 'static) {
        HOOK.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
    }
    fn clear_hook() {
        HOOK.with(|slot| *slot.borrow_mut() = None);
    }
    #[test]
    fn race_parent_rename_does_not_redirect_creation() {
        for kind in [CreateKind::File, CreateKind::Folder] {
            let root = temp();
            let into = root.join("parent");
            let moved = root.join("moved");
            fs::create_dir(&into).unwrap();
            let (a, b) = (into.clone(), moved.clone());
            set_hook(move |stage| {
                if stage == Stage::ParentPinned {
                    fs::rename(&a, &b)?;
                    fs::create_dir(&a)?;
                }
                Ok(())
            });
            let made = create_entry(&into, OsStr::new("new"), kind, Ownership::Folder);
            clear_hook();
            assert_eq!(made.unwrap().path, into.join("new"));
            assert!(moved.join("new").exists());
            assert!(!into.join("new").exists());
        }
    }
    #[test]
    fn race_folder_replacement_is_detected_without_touching_it() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        for link in [false, true] {
            let into = temp();
            let target = into.join("target");
            fs::create_dir(&target).unwrap();
            fs::set_permissions(&target, fs::Permissions::from_mode(0o751)).unwrap();
            let root = into.clone();
            set_hook(move |stage| {
                if stage == Stage::FolderObserved {
                    fs::rename(root.join("new"), root.join("original"))?;
                    if link {
                        symlink("target", root.join("new"))?;
                    } else {
                        fs::create_dir(root.join("new"))?;
                        fs::set_permissions(root.join("new"), fs::Permissions::from_mode(0o711))?;
                    }
                }
                Ok(())
            });
            let result = create_entry(
                &into,
                OsStr::new("new"),
                CreateKind::Folder,
                Ownership::Shared,
            );
            clear_hook();
            assert!(result.is_err(), "replacement accepted");
            assert!(format!("{:#}", result.unwrap_err()).contains("may remain"));
            assert!(into.join("original").is_dir());
            assert_eq!(fs::metadata(&target).unwrap().mode() & 0o7777, 0o751);
            if !link {
                assert_eq!(
                    fs::metadata(into.join("new")).unwrap().mode() & 0o7777,
                    0o711
                );
            } else {
                assert!(fs::symlink_metadata(into.join("new")).unwrap().is_symlink());
            }
        }
    }
    #[test]
    fn race_metadata_uses_child_fd_and_reports_partial_failure() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        for fail in [false, true] {
            let into = temp();
            fs::set_permissions(&into, fs::Permissions::from_mode(0o750)).unwrap();
            let target = into.join("target");
            fs::write(&target, b"untouched").unwrap();
            fs::set_permissions(&target, fs::Permissions::from_mode(0o604)).unwrap();
            let root = into.clone();
            set_hook(move |stage| {
                if stage == Stage::ChildPinned {
                    if fail {
                        bail!("injected metadata EIO");
                    }
                    fs::rename(root.join("new"), root.join("original"))?;
                    symlink("target", root.join("new"))?;
                }
                Ok(())
            });
            let result = create_entry(
                &into,
                OsStr::new("new"),
                CreateKind::File,
                Ownership::Shared,
            );
            clear_hook();
            if fail {
                let error = format!("{:#}", result.unwrap_err());
                assert!(
                    error.contains("was created")
                        && error.contains("may remain")
                        && error.contains("injected metadata EIO"),
                    "{error}"
                );
                assert_eq!(fs::metadata(into.join("new")).unwrap().len(), 0);
            } else {
                assert!(format!("{:#}", result.unwrap_err()).contains("identity changed"));
                assert_eq!(
                    fs::metadata(into.join("original")).unwrap().mode() & 0o7777,
                    0o640
                );
                assert_eq!(fs::metadata(&target).unwrap().mode() & 0o7777, 0o604);
                assert_eq!(fs::read(target).unwrap(), b"untouched");
            }
        }
    }
    #[test]
    fn empty_folder_is_created_exclusively() {
        let into = temp();
        let made = create_entry(
            &into,
            OsStr::new("folder"),
            CreateKind::Folder,
            Ownership::Kept,
        )
        .unwrap();
        assert_eq!(
            made,
            Created {
                path: into.join("folder"),
                kind: CreateKind::Folder
            }
        );
        assert!(fs::metadata(&made.path).unwrap().is_dir());
        assert_eq!(fs::read_dir(&made.path).unwrap().count(), 0);
        assert_eq!(fs::metadata(&made.path).unwrap().mode() & 0o7777, 0o700);
    }
    #[test]
    fn empty_file_is_created_exclusively() {
        let into = temp();
        let made = create_entry(
            &into,
            OsStr::new("empty"),
            CreateKind::File,
            Ownership::Kept,
        )
        .unwrap();
        assert_eq!(
            made,
            Created {
                path: into.join("empty"),
                kind: CreateKind::File
            }
        );
        let metadata = fs::metadata(&made.path).unwrap();
        assert!(metadata.is_file());
        assert_eq!(metadata.len(), 0);
        assert_eq!(metadata.mode() & 0o7777, 0o600);
        assert_eq!(fs::read(&made.path).unwrap(), b"");
    }
}
