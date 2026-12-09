use anyhow::{Context, Result};
use std::fs::{self, OpenOptions};
use std::io::{self, Read};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

const SUPPLICANT_LIMIT: usize = 256 * 1024;
const STATE_LIMIT: usize = 512;
const DEVICE_LIMIT: usize = 32;
const NETWORK_LIMIT: usize = 16 * 1024;
const PSTORE_LIMIT: usize = 128 * 1024;
const PSTORE_RECORDS: usize = 4;

/// Export the recovery log set through the same writer the UI uses.
/// Optional WLAN diagnostics are bounded and describe missing inputs in place.
pub(crate) fn recovery(root: &Path, mut save: impl FnMut(&str, &[u8]) -> Result<()>) -> Result<()> {
    let path = root.join(skyward_sys::LOG.trim_start_matches('/'));
    save(
        "recovery.log",
        &fs::read(&path).with_context(|| format!("read {}", path.display()))?,
    )?;
    for (name, path) in [
        ("update_engine.log", skyward_install::ENGINE_LOG),
        ("install-script.log", skyward_install::SCRIPT_LOG),
    ] {
        let path = root.join(path.trim_start_matches('/'));
        match fs::read(&path) {
            Ok(log) => save(name, &log)?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).with_context(|| format!("read {}", path.display())),
        }
    }
    for (name, source) in [
        ("wpa-supplicant-stdout.log", "stdout.log"),
        ("wpa-supplicant-stderr.log", "stderr.log"),
    ] {
        let path = root.join("skyward/run/supplicant").join(source);
        let contents = bounded(&path, SUPPLICANT_LIMIT)
            .unwrap_or_else(|error| format!("NOT_AVAILABLE: {source}: {error}\n").into_bytes());
        save(name, &contents)?;
    }
    let mut state = b"Skyward WLAN export v2\nRead-only snapshot at export time; no network configuration or key files collected.\n".to_vec();
    for relative in [
        "proc/uptime",
        "sys/class/net/wlan0/operstate",
        "sys/class/net/wlan0/carrier",
        "sys/class/net/wlan0/flags",
        "sys/class/net/wlan0/statistics/rx_bytes",
        "sys/class/net/wlan0/statistics/tx_bytes",
    ] {
        state_file(root, Path::new(relative), &mut state);
    }
    for device in devices(root, "sys/class/remoteproc", "remoteproc", &mut state) {
        for field in ["name", "state"] {
            state_file(root, &device.join(field), &mut state);
        }
    }
    for device in devices(root, "sys/class/rfkill", "rfkill", &mut state) {
        let kind = bounded(&root.join(&device).join("type"), STATE_LIMIT);
        match kind {
            Ok(kind) if kind.strip_suffix(b"\n").unwrap_or(&kind) == b"wlan" => {
                for field in ["type", "soft", "hard"] {
                    state_file(root, &device.join(field), &mut state);
                }
            }
            Ok(_) => {}
            Err(error) => state.extend_from_slice(
                format!("\n/{}: {error}\n", device.join("type").display()).as_bytes(),
            ),
        }
    }
    for relative in [
        "proc/net/route",
        "proc/net/fib_trie",
        "proc/net/dev",
        "proc/net/wireless",
    ] {
        snapshot_file(root, Path::new(relative), NETWORK_LIMIT, &mut state);
    }
    save("wlan-state.log", &state)?;
    save("boot-state.log", &boot_state(root))
}

fn bounded(path: &Path, limit: usize) -> io::Result<Vec<u8>> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "not a regular diagnostic file",
        ));
    }
    let mut bytes = Vec::new();
    file.take((limit + 1) as u64).read_to_end(&mut bytes)?;
    if bytes.len() > limit {
        bytes.truncate(limit);
        bytes.extend_from_slice(format!("\n[TRUNCATED after {limit} bytes]\n").as_bytes());
    }
    Ok(bytes)
}

fn state_file(root: &Path, relative: &Path, state: &mut Vec<u8>) {
    snapshot_file(root, relative, STATE_LIMIT, state);
}

fn snapshot_file(root: &Path, relative: &Path, limit: usize, state: &mut Vec<u8>) {
    state.extend_from_slice(format!("\n--- /{} ---\n", relative.display()).as_bytes());
    match bounded(&root.join(relative), limit) {
        Ok(bytes) if bytes.is_empty() => state.extend_from_slice(b"[EMPTY]\n"),
        Ok(bytes) => state.extend_from_slice(&bytes),
        Err(error) => state.extend_from_slice(unavailable(&error).as_bytes()),
    }
    state.push(b'\n');
}

fn unavailable(error: &io::Error) -> String {
    let kind = if error.kind() == io::ErrorKind::NotFound {
        "MISSING"
    } else {
        "UNREADABLE"
    };
    format!("NOT_AVAILABLE: {kind}: {error}\n")
}

/// Existing recovery-time files only. Never mount, clear, or unlink pstore.
/// Stored records can be older than the preceding boot and need correlation.
fn boot_state(root: &Path) -> Vec<u8> {
    let mut state = b"Skyward boot export v1\nRead-only recovery-time snapshot; stored records alone do not establish a reboot cause.\nStored records can predate the previous boot. No mount, clear or unlink was performed.\n".to_vec();
    for relative in [
        "proc/sys/kernel/random/boot_id",
        "proc/uptime",
        "sys/power/boot_reason",
        "sys/module/qpnp_power_on/parameters/pon_reason",
    ] {
        state_file(root, Path::new(relative), &mut state);
    }
    state.extend_from_slice(b"\n--- /sys/fs/pstore (dmesg/console-ramoops only) ---\n");
    let entries = match fs::read_dir(root.join("sys/fs/pstore")) {
        Ok(entries) => entries,
        Err(error) => {
            state.extend_from_slice(unavailable(&error).as_bytes());
            return state;
        }
    };
    let mut records = Vec::new();
    let mut scanned = 0;
    for entry in entries.take(DEVICE_LIMIT + 1) {
        if scanned == DEVICE_LIMIT {
            state.extend_from_slice(b"[additional directory entries omitted after 32]\n");
            break;
        }
        scanned += 1;
        match entry {
            Ok(entry) => {
                let name = entry.file_name();
                let text = name.to_string_lossy();
                if text.starts_with("dmesg-ramoops-") || text.starts_with("console-ramoops-") {
                    records.push(Path::new("sys/fs/pstore").join(name));
                }
            }
            Err(error) => state.extend_from_slice(unavailable(&error).as_bytes()),
        }
    }
    records.sort();
    if records.is_empty() {
        state.extend_from_slice(if scanned == 0 {
            b"[EMPTY_DIRECTORY]\n"
        } else {
            b"[NO_SUPPORTED_RECORDS]\n"
        });
    }
    if records.len() > PSTORE_RECORDS {
        state.extend_from_slice(b"[additional crash records omitted after 4]\n");
        records.truncate(PSTORE_RECORDS);
    }
    for relative in records {
        snapshot_file(root, &relative, PSTORE_LIMIT, &mut state);
    }
    state
}

fn devices(root: &Path, relative: &str, prefix: &str, state: &mut Vec<u8>) -> Vec<PathBuf> {
    let entries = match fs::read_dir(root.join(relative)) {
        Ok(entries) => entries,
        Err(error) => {
            state.extend_from_slice(format!("\n/{relative}: NOT_AVAILABLE: {error}\n").as_bytes());
            return Vec::new();
        }
    };
    let mut found = Vec::new();
    for entry in entries.take(DEVICE_LIMIT + 1) {
        match entry {
            Ok(entry) if entry.file_name().to_string_lossy().starts_with(prefix) => {
                found.push(Path::new(relative).join(entry.file_name()));
            }
            Ok(_) => {}
            Err(error) => state.extend_from_slice(format!("\n/{relative}: {error}\n").as_bytes()),
        }
    }
    found.sort();
    if found.len() > DEVICE_LIMIT {
        found.truncate(DEVICE_LIMIT);
        state
            .extend_from_slice(format!("\n/{relative}: [additional entries omitted]\n").as_bytes());
    }
    found
}
