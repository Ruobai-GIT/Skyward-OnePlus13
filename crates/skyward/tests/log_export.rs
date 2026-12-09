#[path = "../src/log_export.rs"]
mod log_export;

use std::fs;
use std::path::Path;

fn put(root: &Path, relative: &str, contents: &[u8]) {
    let path = root.join(relative);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, contents).unwrap();
}

#[test]
fn recovery_export_includes_the_failed_wifi_session_without_a_computer() {
    let source = tempfile::tempdir().unwrap();
    let exported = tempfile::tempdir().unwrap();
    put(
        source.path(),
        "skyward/run/recovery.log",
        b"recovery session\n",
    );
    put(
        source.path(),
        "skyward/run/update_engine.log",
        b"update session\n",
    );
    put(
        source.path(),
        "skyward/run/supplicant/stdout.log",
        b"CTRL-EVENT-DISCONNECTED reason=2\n",
    );
    put(
        source.path(),
        "skyward/run/supplicant/stderr.log",
        b"WPA: 4-Way Handshake failed\n",
    );
    put(source.path(), "proc/uptime", b"69.76 80.00\n");
    put(source.path(), "sys/class/net/wlan0/operstate", b"dormant\n");
    put(
        source.path(),
        "sys/class/remoteproc/remoteproc1/name",
        b"3000000.remoteproc-adsp\n",
    );
    put(
        source.path(),
        "sys/class/remoteproc/remoteproc1/state",
        b"running\n",
    );
    put(source.path(), "sys/class/rfkill/rfkill2/type", b"wlan\n");
    put(source.path(), "sys/class/rfkill/rfkill2/soft", b"0\n");
    put(source.path(), "sys/class/rfkill/rfkill2/hard", b"0\n");
    put(
        source.path(),
        "skyward/run/supplicant/wpa_supplicant.conf",
        b"PRIVATE_CONFIGURATION_SENTINEL\n",
    );
    log_export::recovery(source.path(), |name, bytes| {
        fs::write(exported.path().join(name), bytes)?;
        Ok(())
    })
    .unwrap();
    assert_eq!(
        fs::read(exported.path().join("recovery.log")).unwrap(),
        b"recovery session\n"
    );
    assert_eq!(
        fs::read(exported.path().join("update_engine.log")).unwrap(),
        b"update session\n"
    );
    assert_eq!(
        fs::read(exported.path().join("wpa-supplicant-stdout.log")).unwrap(),
        b"CTRL-EVENT-DISCONNECTED reason=2\n"
    );
    assert_eq!(
        fs::read(exported.path().join("wpa-supplicant-stderr.log")).unwrap(),
        b"WPA: 4-Way Handshake failed\n"
    );
    let state = fs::read_to_string(exported.path().join("wlan-state.log")).unwrap();
    assert!(state.contains("3000000.remoteproc-adsp"));
    assert!(state.contains("dormant"));
    assert!(state.contains("69.76 80.00"));
    let names: Vec<_> = fs::read_dir(exported.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(names.len(), 6);
    for entry in names {
        assert!(
            !fs::read_to_string(exported.path().join(entry))
                .unwrap()
                .contains("PRIVATE_CONFIGURATION_SENTINEL")
        );
    }
    assert_eq!(
        fs::read(source.path().join("sys/class/rfkill/rfkill2/soft")).unwrap(),
        b"0\n"
    );
    assert_eq!(
        fs::read(source.path().join("sys/class/remoteproc/remoteproc1/state")).unwrap(),
        b"running\n"
    );
}

#[test]
fn recovery_export_records_missing_optional_diagnostics_and_bounds_large_logs() {
    let source = tempfile::tempdir().unwrap();
    let exported = tempfile::tempdir().unwrap();
    put(
        source.path(),
        "skyward/run/recovery.log",
        b"recovery session\n",
    );
    put(
        source.path(),
        "skyward/run/supplicant/stdout.log",
        &vec![b'x'; 300_000],
    );
    put(
        source.path(),
        "sys/class/net/wlan0/carrier",
        &vec![b'y'; 10_000],
    );
    log_export::recovery(source.path(), |name, bytes| {
        fs::write(exported.path().join(name), bytes)?;
        Ok(())
    })
    .unwrap();
    let stdout = fs::read(exported.path().join("wpa-supplicant-stdout.log")).unwrap();
    assert_eq!(&stdout[..262_144], vec![b'x'; 262_144]);
    assert_eq!(&stdout[262_144..], b"\n[TRUNCATED after 262144 bytes]\n");
    let stderr = fs::read_to_string(exported.path().join("wpa-supplicant-stderr.log")).unwrap();
    assert!(stderr.starts_with("NOT_AVAILABLE: stderr.log:"));
    let state = fs::read_to_string(exported.path().join("wlan-state.log")).unwrap();
    assert!(state.contains("[TRUNCATED after 512 bytes]"));
    assert!(!state.contains(&"y".repeat(513)));
    assert!(state.contains("/sys/class/remoteproc: NOT_AVAILABLE:"));
    assert!(!exported.path().join("update_engine.log").exists());
}

#[test]
fn manual_export_keeps_bounded_boot_and_route_evidence_without_changing_sources() {
    let source = tempfile::tempdir().unwrap();
    let exported = tempfile::tempdir().unwrap();
    put(
        source.path(),
        "skyward/run/recovery.log",
        b"recovery session\n",
    );
    put(source.path(), "proc/uptime", b"71.32 90.00\n");
    put(
        source.path(),
        "proc/sys/kernel/random/boot_id",
        b"fixture-recovery-boot-id\n",
    );
    put(
        source.path(),
        "proc/net/route",
        b"Iface Destination Gateway Flags\nwlan0 00000000 0101A8C0 0003\n",
    );
    put(
        source.path(),
        "proc/net/fib_trie",
        b"Local:\n  192.168.1.103 /32 host LOCAL\n",
    );
    let crash = vec![b'k'; 200_000];
    put(source.path(), "sys/fs/pstore/dmesg-ramoops-0", &crash);
    put(
        source.path(),
        "sys/fs/pstore/console-ramoops-0",
        b"last kernel console\n",
    );
    put(
        source.path(),
        "sys/fs/pstore/pmsg-ramoops-0",
        b"PRIVATE_PMSG_SENTINEL\n",
    );
    log_export::recovery(source.path(), |name, bytes| {
        fs::write(exported.path().join(name), bytes)?;
        Ok(())
    })
    .unwrap();
    let boot = fs::read_to_string(exported.path().join("boot-state.log")).unwrap();
    assert!(boot.contains("fixture-recovery-boot-id"));
    assert!(boot.contains("71.32 90.00"));
    assert!(boot.contains("last kernel console"));
    assert!(boot.contains("[TRUNCATED after 131072 bytes]"));
    assert!(!boot.contains("PRIVATE_PMSG_SENTINEL"));
    assert!(boot.len() < 140_000);
    let wlan = fs::read_to_string(exported.path().join("wlan-state.log")).unwrap();
    assert!(wlan.contains("wlan0 00000000 0101A8C0 0003"));
    assert!(wlan.contains("192.168.1.103 /32 host LOCAL"));
    assert_eq!(
        fs::read(source.path().join("sys/fs/pstore/dmesg-ramoops-0")).unwrap(),
        crash
    );
    assert_eq!(
        fs::read_to_string(source.path().join("proc/uptime")).unwrap(),
        "71.32 90.00\n"
    );
}

#[test]
fn boot_export_marks_availability_and_caps_crash_records_and_network_bytes() {
    let source = tempfile::tempdir().unwrap();
    let exported = tempfile::tempdir().unwrap();
    put(
        source.path(),
        "skyward/run/recovery.log",
        b"recovery session\n",
    );
    put(source.path(), "proc/sys/kernel/random/boot_id", b"");
    fs::create_dir_all(source.path().join("sys/power/boot_reason")).unwrap();
    put(source.path(), "proc/net/route", &vec![b'r'; 30_000]);
    for n in 0..6 {
        put(
            source.path(),
            &format!("sys/fs/pstore/dmesg-ramoops-{n}"),
            &vec![b'k'; 150_000],
        );
    }
    log_export::recovery(source.path(), |name, bytes| {
        fs::write(exported.path().join(name), bytes)?;
        Ok(())
    })
    .unwrap();
    let boot = fs::read_to_string(exported.path().join("boot-state.log")).unwrap();
    assert!(boot.contains("/proc/sys/kernel/random/boot_id ---\n[EMPTY]"));
    assert!(boot.contains("/proc/uptime ---\nNOT_AVAILABLE: MISSING:"));
    assert!(boot.contains("/sys/power/boot_reason ---\nNOT_AVAILABLE: UNREADABLE:"));
    assert!(boot.contains("[additional crash records omitted after 4]"));
    assert_eq!(boot.matches("[TRUNCATED after 131072 bytes]").count(), 4);
    assert!(boot.len() < 4 * 131_072 + 8_192);
    assert_eq!(
        fs::read_dir(source.path().join("sys/fs/pstore"))
            .unwrap()
            .count(),
        6
    );
    let wlan = fs::read_to_string(exported.path().join("wlan-state.log")).unwrap();
    assert!(wlan.contains("[TRUNCATED after 16384 bytes]"));
    assert!(!wlan.contains(&"r".repeat(16_385)));
}

#[test]
fn boot_export_skips_symlink_and_fifo_records_and_distinguishes_an_empty_store() {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::symlink;
    let source = tempfile::tempdir().unwrap();
    let exported = tempfile::tempdir().unwrap();
    put(
        source.path(),
        "skyward/run/recovery.log",
        b"recovery session\n",
    );
    fs::create_dir_all(source.path().join("sys/fs/pstore")).unwrap();
    let export = || {
        log_export::recovery(source.path(), |name, bytes| {
            fs::write(exported.path().join(name), bytes)?;
            Ok(())
        })
        .unwrap();
    };
    export();
    let boot = fs::read_to_string(exported.path().join("boot-state.log")).unwrap();
    assert!(boot.contains("[EMPTY_DIRECTORY]"));
    put(source.path(), "private-file", b"PRIVATE_CRASH_SENTINEL");
    symlink(
        source.path().join("private-file"),
        source.path().join("sys/fs/pstore/console-ramoops-0"),
    )
    .unwrap();
    let fifo = CString::new(
        source
            .path()
            .join("sys/fs/pstore/dmesg-ramoops-0")
            .as_os_str()
            .as_bytes(),
    )
    .unwrap();
    assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
    export();
    let boot = fs::read_to_string(exported.path().join("boot-state.log")).unwrap();
    assert!(boot.contains("/sys/fs/pstore/console-ramoops-0 ---\nNOT_AVAILABLE: UNREADABLE:"));
    assert!(boot.contains("/sys/fs/pstore/dmesg-ramoops-0 ---\nNOT_AVAILABLE: UNREADABLE:"));
    assert!(!boot.contains("PRIVATE_CRASH_SENTINEL"));
    assert_eq!(
        fs::read(source.path().join("private-file")).unwrap(),
        b"PRIVATE_CRASH_SENTINEL"
    );
}

#[test]
fn recovery_export_does_not_follow_optional_log_symlinks_or_read_a_fifo() {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::symlink;
    let source = tempfile::tempdir().unwrap();
    let exported = tempfile::tempdir().unwrap();
    put(
        source.path(),
        "skyward/run/recovery.log",
        b"recovery session\n",
    );
    put(
        source.path(),
        "skyward/run/supplicant/wpa_supplicant.conf",
        b"PRIVATE_CONFIGURATION_SENTINEL\n",
    );
    let logs = source.path().join("skyward/run/supplicant");
    symlink("wpa_supplicant.conf", logs.join("stdout.log")).unwrap();
    let fifo = CString::new(logs.join("stderr.log").as_os_str().as_bytes()).unwrap();
    // A pipe without a writer must not make the Export action wait.
    assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
    log_export::recovery(source.path(), |name, bytes| {
        fs::write(exported.path().join(name), bytes)?;
        Ok(())
    })
    .unwrap();
    for name in ["wpa-supplicant-stdout.log", "wpa-supplicant-stderr.log"] {
        let bytes = fs::read_to_string(exported.path().join(name)).unwrap();
        assert!(bytes.starts_with("NOT_AVAILABLE:"));
        assert!(!bytes.contains("PRIVATE_CONFIGURATION_SENTINEL"));
    }
}
