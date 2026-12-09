#![cfg(target_os = "linux")]

use skyward_root_modules::{ErrorKind, RootModules};
use std::process::Command;
use tempfile::tempdir;

mod common;

// Real kernel errno restrictions in a fresh child. No production replacement
// executor, uid emulation, mount changes, or dependency outside libc is used.
fn restrict(syscall: libc::c_long, create_only: bool, errno: i32) {
    let instruction = |code, jt, jf, k| libc::sock_filter { code, jt, jf, k };
    let mut filter = vec![
        instruction(0x20, 0, 0, 0), // load seccomp_data.nr
        instruction(0x15, 0, if create_only { 3 } else { 1 }, syscall as u32),
    ];
    if create_only {
        filter.push(instruction(0x20, 0, 0, 32)); // args[2]: openat flags
        filter.push(instruction(0x45, 0, 1, libc::O_CREAT as u32));
    }
    filter.push(instruction(0x06, 0, 0, 0x0005_0000 | errno as u32));
    filter.push(instruction(0x06, 0, 0, 0x7fff_0000));
    let program = libc::sock_fprog {
        len: filter.len() as u16,
        filter: filter.as_mut_ptr(),
    };
    // SAFETY: both prctl operations apply only to this disposable test thread;
    // program points to initialized BPF instructions alive for the whole call.
    unsafe {
        assert_eq!(libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0), 0);
        assert_eq!(libc::prctl(libc::PR_SET_SECCOMP, 2, &program), 0);
    }
}

fn child(test: &str, case: &str) {
    let sandbox = tempdir().unwrap();
    let output = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", test, "--nocapture"])
        .env("SKYWARD_ROOT_FAULT_TMP", sandbox.path())
        .env("SKYWARD_ROOT_FAULT_CHILD", case)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    println!("child={case} status={}\n{stdout}{stderr}", output.status);
    assert!(output.status.success(), "child {case} failed");
    assert!(stdout.contains("kernel_errno="), "child did not exercise the kernel restriction");
}

#[test]
fn kernel_errno_before_write_is_typed_and_leaves_files_intact() {
    let Ok(case) = std::env::var("SKYWARD_ROOT_FAULT_CHILD") else {
        for case in ["scan-eacces", "create-eperm", "create-erofs", "create-enokey"] {
            child("kernel_errno_before_write_is_typed_and_leaves_files_intact", case);
        }
        return;
    };
    let root = tempdir().unwrap();
    let module = root.path().join("alpha");
    std::fs::create_dir(&module).unwrap();
    std::fs::write(module.join("module.prop"), b"id=alpha\nname=Alpha\n").unwrap();
    std::fs::write(module.join("sentinel"), b"unchanged").unwrap();
    let store = RootModules::at(root.path());
    let key = store.scan().unwrap().modules.remove(0).key;
    let before = common::protected_tree(root.path(), &[]);
    let (errno, expected) = match case.as_str() {
        "scan-eacces" => (libc::EACCES, ErrorKind::PermissionDenied),
        "create-eperm" => (libc::EPERM, ErrorKind::PermissionDenied),
        "create-erofs" => (libc::EROFS, ErrorKind::ReadOnly),
        "create-enokey" => (libc::ENOKEY, ErrorKind::KeyUnavailable),
        _ => panic!("unknown case"),
    };
    restrict(libc::SYS_openat, case != "scan-eacces", errno);
    let error = if case == "scan-eacces" {
        store.scan().unwrap_err()
    } else {
        store.set_enabled(&key, false).unwrap_err()
    };
    println!("kernel_errno={:?} kind={:?} uid={} changed={}", error.raw_os_error, error.kind,
        // SAFETY: getuid takes no arguments and has no failure mode.
        unsafe { libc::getuid() }, error.may_have_changed);
    assert_eq!(error.kind, expected);
    assert_eq!(error.raw_os_error, Some(errno));
    assert!(!error.may_have_changed);
    if case != "scan-eacces" {
        assert_eq!(common::protected_tree(root.path(), &[]), before);
    }
    // An openat-denied child exits without cleanup; the parent-created harness
    // process has no real module path and only this disposable temporary tree.
}

#[test]
fn sync_failure_after_marker_changes_reports_uncertain_disk_state() {
    let Ok(case) = std::env::var("SKYWARD_ROOT_FAULT_CHILD") else {
        for case in ["disable", "enable", "remove"] {
            child("sync_failure_after_marker_changes_reports_uncertain_disk_state", case);
        }
        return;
    };
    let root = tempdir().unwrap();
    let module = root.path().join("alpha");
    std::fs::create_dir(&module).unwrap();
    std::fs::write(module.join("module.prop"), b"id=alpha\n").unwrap();
    std::fs::write(module.join("sentinel"), b"do not touch").unwrap();
    if case == "enable" { std::fs::write(module.join("disable"), b"previous").unwrap(); }
    let store = RootModules::at(root.path());
    let key = store.scan().unwrap().modules.remove(0).key;
    let target = if case == "remove" { "remove" } else { "disable" };
    let excluded = format!("alpha/{target}");
    let before = common::protected_tree(root.path(), &[&excluded]);
    restrict(libc::SYS_fsync, false, libc::EIO);
    let error = match case.as_str() {
        "disable" => store.set_enabled(&key, false),
        "enable" => store.set_enabled(&key, true),
        "remove" => store.mark_remove(&key),
        _ => panic!("unknown case"),
    }.unwrap_err();
    println!("kernel_errno={:?} kind={:?} changed={}", error.raw_os_error, error.kind, error.may_have_changed);
    assert_eq!(error.raw_os_error, Some(libc::EIO));
    assert!(error.may_have_changed);
    assert_eq!(module.join(target).exists(), case != "enable");
    if case != "enable" { assert_eq!(std::fs::read(module.join(target)).unwrap(), b""); }
    assert_eq!(common::protected_tree(root.path(), &[&excluded]), before);
}

#[test]
fn readback_must_match_the_requested_enabled_state() {
    let Ok(_) = std::env::var("SKYWARD_ROOT_FAULT_CHILD") else {
        child("readback_must_match_the_requested_enabled_state", "unlink-enoent");
        return;
    };
    let root = tempdir().unwrap();
    let module = root.path().join("alpha");
    std::fs::create_dir(&module).unwrap();
    std::fs::write(module.join("module.prop"), b"id=alpha\n").unwrap();
    std::fs::write(module.join("disable"), b"still present").unwrap();
    let store = RootModules::at(root.path());
    let key = store.scan().unwrap().modules.remove(0).key;
    let before = common::protected_tree(root.path(), &[]);
    restrict(libc::SYS_unlinkat, false, libc::ENOENT);
    let result = store.set_enabled(&key, true);
    println!("kernel_errno={} result={result:?}", libc::ENOENT);
    let error = result.unwrap_err();
    assert_eq!(error.kind, ErrorKind::Readback);
    assert!(!error.may_have_changed);
    assert_eq!(common::protected_tree(root.path(), &[]), before);
}
