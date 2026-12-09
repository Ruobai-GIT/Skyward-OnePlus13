//! Independent regressions at the frozen public filesystem seam.
//! Expectations come from R8-INTERFACES §2, not a second name/marker parser.
#![cfg(target_os = "linux")]

use skyward_root_modules::{ErrorKind, ModuleKey, RootModules};
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use tempfile::tempdir;

#[derive(Debug, PartialEq, Eq)]
struct DiskEntry {
    mode: u32,
    uid: u32,
    gid: u32,
    links: u64,
    bytes: Vec<u8>,
    target: Option<PathBuf>,
}

// Inspect regular bytes and link text, never open FIFOs or follow links.
// Parent times are excluded because creating a marker necessarily changes them.
fn inventory(root: &Path) -> BTreeMap<PathBuf, DiskEntry> {
    fn walk(base: &Path, relative: &Path, entries: &mut BTreeMap<PathBuf, DiskEntry>) {
        let path = base.join(relative);
        let metadata = fs::symlink_metadata(&path).unwrap();
        let bytes = if metadata.is_file() {
            fs::read(&path).unwrap()
        } else {
            vec![]
        };
        let target = metadata.is_symlink().then(|| fs::read_link(&path).unwrap());
        entries.insert(
            relative.to_path_buf(),
            DiskEntry {
                mode: metadata.mode(),
                uid: metadata.uid(),
                gid: metadata.gid(),
                links: metadata.nlink(),
                bytes,
                target,
            },
        );
        if metadata.is_dir() {
            for entry in fs::read_dir(&path).unwrap() {
                walk(base, &relative.join(entry.unwrap().file_name()), entries);
            }
        }
    }
    let mut entries = BTreeMap::new();
    walk(root, Path::new(""), &mut entries);
    entries
}

fn installed(root: &Path, name: impl AsRef<Path>) -> PathBuf {
    let module = root.join(name);
    fs::create_dir(&module).unwrap();
    fs::write(module.join("module.prop"), b"name=Independent fixture\n").unwrap();
    fs::write(module.join("skip_mount"), b"preserve skip_mount\n").unwrap();
    fs::write(module.join("service.sh"), b"never execute this fixture\n").unwrap();
    fs::set_permissions(module.join("service.sh"), fs::Permissions::from_mode(0o640)).unwrap();
    module
}

fn assert_write_errors(store: &RootModules, key: &ModuleKey, expected: ErrorKind) {
    for (operation, result) in [
        ("enable", store.set_enabled(key, true)),
        ("disable", store.set_enabled(key, false)),
        ("remove", store.mark_remove(key)),
    ] {
        let error = result.unwrap_err();
        println!(
            "operation={operation} kind={:?} errno={:?} changed={}",
            error.kind, error.raw_os_error, error.may_have_changed
        );
        assert_eq!(error.kind, expected, "operation={operation}");
        assert!(!error.may_have_changed, "operation={operation}");
    }
}

#[test]
fn b04_remove_symlink_never_reads_or_writes_its_external_target() {
    let fixture = tempdir().unwrap();
    let root = fixture.path().join("modules");
    fs::create_dir(&root).unwrap();
    let alpha = installed(&root, "alpha");
    installed(&root, "beta");
    let sentinel = fixture.path().join("outside-sentinel");
    fs::write(&sentinel, b"external remove target must remain intact\n").unwrap();
    fs::set_permissions(&sentinel, fs::Permissions::from_mode(0o640)).unwrap();
    let store = RootModules::at(&root);
    let key = store.scan().unwrap().modules.remove(0).key;
    symlink(&sentinel, alpha.join("remove")).unwrap();
    let before = inventory(fixture.path());

    let snapshot = store.scan().unwrap();
    assert_eq!(snapshot.modules.len(), 1);
    assert_eq!(snapshot.modules[0].key.directory(), "beta");
    assert_eq!(snapshot.issues.len(), 1);
    assert_eq!(snapshot.issues[0].entry, "alpha");
    assert_eq!(snapshot.issues[0].error.kind, ErrorKind::Symlink);
    assert!(!snapshot.issues[0].error.may_have_changed);
    assert_eq!(inventory(fixture.path()), before);
    // A key obtained before the link appeared must also fail before mutation.
    assert_write_errors(&store, &key, ErrorKind::StaleIdentity);
    assert_eq!(inventory(fixture.path()), before);
    assert_eq!(
        fs::read(&sentinel).unwrap(),
        b"external remove target must remain intact\n"
    );
}

#[test]
fn b04_linked_root_ancestor_is_rejected_for_scan_and_saved_key_writes() {
    let fixture = tempdir().unwrap();
    let ancestor = fixture.path().join("ancestor");
    let root = ancestor.join("modules");
    fs::create_dir_all(&root).unwrap();
    installed(&root, "alpha");
    let external = fixture.path().join("external");
    fs::create_dir_all(external.join("modules")).unwrap();
    let other_alpha = installed(&external.join("modules"), "alpha");
    fs::write(
        other_alpha.join("disable"),
        b"external framework annotation\n",
    )
    .unwrap();
    fs::set_permissions(
        other_alpha.join("disable"),
        fs::Permissions::from_mode(0o640),
    )
    .unwrap();
    let store = RootModules::at(&root);
    let key = store.scan().unwrap().modules.remove(0).key;

    // Keep both complete trees and replace only a middle path component.
    fs::rename(&ancestor, fixture.path().join("original-ancestor")).unwrap();
    symlink(&external, &ancestor).unwrap();
    let before = inventory(fixture.path());
    let error = store.scan().unwrap_err();
    assert_eq!(error.kind, ErrorKind::Symlink);
    assert!(!error.may_have_changed);
    assert_write_errors(&store, &key, ErrorKind::StaleIdentity);
    assert_eq!(inventory(fixture.path()), before);
    assert_eq!(
        fs::read(other_alpha.join("disable")).unwrap(),
        b"external framework annotation\n"
    );
    assert!(!other_alpha.join("remove").exists());
}

#[test]
fn b06_names_match_independent_literal_ascii_and_length_examples() {
    use std::ffi::OsString;
    use std::os::unix::ffi::{OsStrExt, OsStringExt};
    // Literal decisions from the frozen regex/2..128-byte contract. No parser.
    let cases: Vec<(OsString, bool)> = vec![
        ("Aa".into(), true),
        ("a0".into(), true),
        ("a.".into(), true),
        ("a_".into(), true),
        ("a-".into(), true),
        ("Z9._-".into(), true),
        (("a".to_owned() + &"b".repeat(126)).into(), true), // 127 bytes
        (("a".to_owned() + &"b".repeat(127)).into(), true), // 128 bytes
        ("a".into(), false),
        (("a".to_owned() + &"b".repeat(128)).into(), false), // 129 bytes
        ("0alpha".into(), false),
        ("_alpha".into(), false),
        (".alpha".into(), false),
        ("-alpha".into(), false),
        ("a b".into(), false),
        ("a\tb".into(), false),
        ("a\nb".into(), false),
        ("a+b".into(), false),
        ("a=b".into(), false),
        ("a:b".into(), false),
        ("a\\b".into(), false),
        ("éalpha".into(), false),
        ("aé".into(), false),
        ("模块".into(), false),
        (OsString::from_vec(b"a\xff".to_vec()), false),
        (OsString::from_vec(b"\xffalpha".to_vec()), false),
    ];
    for (name, accepted) in cases {
        let fixture = tempdir().unwrap();
        installed(fixture.path(), "plain");
        installed(fixture.path(), Path::new(&name));
        // Ordinary unrelated files remain ignored even with invalid-looking names.
        fs::write(
            fixture.path().join("9ordinary-file"),
            b"ignore this regular file\n",
        )
        .unwrap();
        let before = inventory(fixture.path());
        let snapshot = RootModules::at(fixture.path()).scan().unwrap();
        let bytes = name.as_os_str().as_bytes();
        println!(
            "name_bytes={bytes:?} length={} expected_accepted={accepted}",
            bytes.len()
        );
        if accepted {
            assert_eq!(snapshot.modules.len(), 2, "name={name:?}");
            assert_eq!(snapshot.modules[0].key.directory().as_bytes(), bytes);
            assert_eq!(snapshot.modules[1].key.directory(), "plain");
            assert!(snapshot.issues.is_empty(), "name={name:?}");
        } else {
            assert_eq!(snapshot.modules.len(), 1, "name={name:?}");
            assert_eq!(snapshot.modules[0].key.directory(), "plain");
            assert_eq!(snapshot.issues.len(), 1, "name={name:?}");
            assert_eq!(
                snapshot.issues[0].error.kind,
                ErrorKind::InvalidName,
                "name={name:?}"
            );
            assert!(!snapshot.issues[0].error.may_have_changed);
        }
        assert_eq!(inventory(fixture.path()), before, "name={name:?}");
    }
}

fn bounded_child(test: &str, fixture: &Path, flag: &str) -> std::process::Output {
    let output = std::process::Command::new("timeout")
        .args(["--signal=KILL", "10s"])
        .arg(std::env::current_exe().unwrap())
        .args([
            "--exact",
            test,
            "--nocapture",
            "--test-threads=1",
            "--include-ignored",
        ])
        .env(flag, fixture)
        .output()
        .unwrap();
    println!(
        "bounded_child={test} status={}\n{}{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn special_marker_case(test: &str, marker: &str, fifo: bool) {
    let Ok(base) = std::env::var("SKYWARD_INDEPENDENT_SPECIAL_CHILD") else {
        let fixture = tempdir().unwrap();
        let output = bounded_child(test, fixture.path(), "SKYWARD_INDEPENDENT_SPECIAL_CHILD");
        assert!(
            output.status.success(),
            "special-marker child failed or exceeded 10 seconds"
        );
        assert!(String::from_utf8_lossy(&output.stdout).contains("special_marker_completed="));
        return;
    };
    let base = Path::new(&base);
    let root = base.join("modules");
    fs::create_dir(&root).unwrap();
    let alpha = installed(&root, "alpha");
    installed(&root, "beta");
    fs::write(
        base.join("outside-sentinel"),
        b"outside bytes remain identical\n",
    )
    .unwrap();
    fs::set_permissions(
        base.join("outside-sentinel"),
        fs::Permissions::from_mode(0o640),
    )
    .unwrap();
    let store = RootModules::at(&root);
    let key = store.scan().unwrap().modules.remove(0).key;
    let marker_path = alpha.join(marker);
    if fifo {
        use std::os::unix::ffi::OsStrExt;
        let path = std::ffi::CString::new(marker_path.as_os_str().as_bytes()).unwrap();
        // SAFETY: a valid NUL-terminated path names only this parent's temporary tree.
        assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o640) }, 0);
    } else {
        fs::create_dir(&marker_path).unwrap();
        fs::write(
            marker_path.join("retained-payload"),
            b"directory marker payload\n",
        )
        .unwrap();
        fs::set_permissions(
            marker_path.join("retained-payload"),
            fs::Permissions::from_mode(0o640),
        )
        .unwrap();
    }
    let before = inventory(base);
    let started = std::time::Instant::now();
    let snapshot = store.scan().unwrap();
    assert_eq!(snapshot.modules.len(), 1);
    assert_eq!(snapshot.modules[0].key.directory(), "beta");
    assert_eq!(snapshot.issues.len(), 1);
    assert_eq!(snapshot.issues[0].entry, "alpha");
    assert_eq!(snapshot.issues[0].error.kind, ErrorKind::UnsafeMarker);
    assert!(!snapshot.issues[0].error.may_have_changed);
    assert_write_errors(&store, &key, ErrorKind::UnsafeMarker);
    assert_eq!(inventory(base), before);
    println!(
        "special_marker_completed={marker} fifo={fifo} elapsed_ms={}",
        started.elapsed().as_millis()
    );
}

#[test]
fn b11_fifo_disable_is_bounded_and_preserves_every_existing_entry() {
    special_marker_case(
        "b11_fifo_disable_is_bounded_and_preserves_every_existing_entry",
        "disable",
        true,
    );
}

#[test]
fn b11_fifo_remove_is_bounded_and_preserves_every_existing_entry() {
    special_marker_case(
        "b11_fifo_remove_is_bounded_and_preserves_every_existing_entry",
        "remove",
        true,
    );
}

#[test]
fn b11_directory_disable_is_bounded_and_preserves_every_existing_entry() {
    special_marker_case(
        "b11_directory_disable_is_bounded_and_preserves_every_existing_entry",
        "disable",
        false,
    );
}

#[test]
fn b11_directory_remove_is_bounded_and_preserves_every_existing_entry() {
    special_marker_case(
        "b11_directory_remove_is_bounded_and_preserves_every_existing_entry",
        "remove",
        false,
    );
}

fn kernel_identity() -> Vec<String> {
    fs::read_to_string("/proc/self/status")
        .unwrap()
        .lines()
        .filter(|line| {
            ["Uid:", "Gid:", "CapEff:", "Seccomp:"]
                .iter()
                .any(|prefix| line.starts_with(prefix))
        })
        .map(str::to_owned)
        .collect()
}

#[test]
#[ignore = "B12 real DAC fixture: run explicitly after verifying actual host permissions"]
fn b12_effective_directory_permissions_reach_the_public_backend() {
    let Ok(base) = std::env::var("SKYWARD_INDEPENDENT_PERMISSION_CHILD") else {
        let fixture = tempdir().unwrap();
        fs::set_permissions(fixture.path(), fs::Permissions::from_mode(0o755)).unwrap();
        let unreadable = fixture.path().join("unreadable");
        let unwritable = fixture.path().join("unwritable");
        fs::create_dir(&unreadable).unwrap();
        fs::create_dir(&unwritable).unwrap();
        installed(&unreadable, "alpha");
        let alpha = installed(&unwritable, "alpha");
        fs::write(
            fixture.path().join("outside-sentinel"),
            b"B12 protected bytes\n",
        )
        .unwrap();
        fs::set_permissions(
            fixture.path().join("outside-sentinel"),
            fs::Permissions::from_mode(0o644),
        )
        .unwrap();
        let read_mode = fs::metadata(&unreadable).unwrap().permissions();
        let write_mode = fs::metadata(&alpha).unwrap().permissions();
        let before = inventory(fixture.path());
        fs::set_permissions(&unreadable, fs::Permissions::from_mode(0o0)).unwrap();
        fs::set_permissions(&alpha, fs::Permissions::from_mode(0o555)).unwrap();
        let output = bounded_child(
            "b12_effective_directory_permissions_reach_the_public_backend",
            fixture.path(),
            "SKYWARD_INDEPENDENT_PERMISSION_CHILD",
        );
        // The parent still owns the tree, even when the child's setresuid is real.
        fs::set_permissions(&unreadable, read_mode).unwrap();
        fs::set_permissions(&alpha, write_mode).unwrap();
        assert_eq!(inventory(fixture.path()), before);
        assert!(
            output.status.success(),
            "real permission fixture was not demonstrated"
        );
        assert!(String::from_utf8_lossy(&output.stdout).contains("B12_REAL_DAC_CONFIRMED"));
        return;
    };
    let base = Path::new(&base);
    println!("kernel_identity_before={:?}", kernel_identity());
    // SAFETY: this is a disposable child selected by --exact; identity changes
    // affect no parent and there are no production paths in its fixture.
    let (before_uid, before_euid) = unsafe { (libc::getuid(), libc::geteuid()) };
    // SAFETY: setresgid has no pointer parameters and applies to this child.
    let gid_status = unsafe { libc::setresgid(65534, 65534, 65534) };
    let gid_errno = if gid_status < 0 {
        std::io::Error::last_os_error().raw_os_error()
    } else {
        None
    };
    // SAFETY: setresuid has no pointer parameters and applies to this child.
    let uid_status = unsafe { libc::setresuid(65534, 65534, 65534) };
    let uid_errno = if uid_status < 0 {
        std::io::Error::last_os_error().raw_os_error()
    } else {
        None
    };
    // SAFETY: these identity queries take no parameters and cannot fail.
    let (after_uid, after_euid) = unsafe { (libc::getuid(), libc::geteuid()) };
    println!(
        "reported_uid_before={before_uid}/{before_euid} reported_uid_after={after_uid}/{after_euid} setresgid_status={gid_status} errno={gid_errno:?} setresuid_status={uid_status} errno={uid_errno:?}"
    );
    println!("kernel_identity_after={:?}", kernel_identity());

    let unreadable = base.join("unreadable");
    let alpha = base.join("unwritable/alpha");
    assert_eq!(fs::metadata(&unreadable).unwrap().mode() & 0o777, 0);
    assert_eq!(fs::metadata(&alpha).unwrap().mode() & 0o777, 0o555);
    let raw_read = fs::read_dir(&unreadable).unwrap_err();
    let raw_write = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(alpha.join("raw-create-probe"))
        .unwrap_err();
    println!(
        "real_raw_read_errno={:?} real_raw_create_errno={:?}",
        raw_read.raw_os_error(),
        raw_write.raw_os_error()
    );
    assert_eq!(raw_read.raw_os_error(), Some(libc::EACCES));
    assert_eq!(raw_write.raw_os_error(), Some(libc::EACCES));
    let scan_error = RootModules::at(&unreadable).scan().unwrap_err();
    assert_eq!(scan_error.kind, ErrorKind::PermissionDenied);
    assert_eq!(scan_error.raw_os_error, Some(libc::EACCES));
    assert!(!scan_error.may_have_changed);
    let store = RootModules::at(base.join("unwritable"));
    let key = store.scan().unwrap().modules.remove(0).key;
    let write_error = store.set_enabled(&key, false).unwrap_err();
    assert_eq!(write_error.kind, ErrorKind::PermissionDenied);
    assert_eq!(write_error.raw_os_error, Some(libc::EACCES));
    assert!(!write_error.may_have_changed);
    assert!(!alpha.join("disable").exists());
    assert!(!alpha.join("remove").exists());
    assert_eq!(
        fs::read(alpha.join("module.prop")).unwrap(),
        b"name=Independent fixture\n"
    );
    assert_eq!(
        fs::read(base.join("outside-sentinel")).unwrap(),
        b"B12 protected bytes\n"
    );
    println!(
        "B12_REAL_DAC_CONFIRMED scan={scan_error:?} write={write_error:?} prop_bytes={:?} outside_bytes={:?}",
        fs::read(alpha.join("module.prop")).unwrap(),
        fs::read(base.join("outside-sentinel")).unwrap()
    );
}
