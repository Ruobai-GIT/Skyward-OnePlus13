use skyward_config::DeviceConfig;

fn config(extra: &str) -> skyward_config::Wlan {
    DeviceConfig::parse(&format!(
        "[device]\ncodename = \"fixture\"\n[wlan]\nmodules = []\ninterface = \"wlan0\"\nsupplicant = \"/vendor/bin/hw/wpa_supplicant\"\nservice = \"android.hardware.wifi.supplicant.ISupplicant/default\"\nprobe = \"http://example.test/\"\n{extra}"
    ))
    .unwrap()
    .wlan
    .unwrap()
}

#[test]
fn experimental_wlan_requires_an_independent_opt_in() {
    let legacy = config("");
    assert!(legacy.permitted());
    assert!(!legacy.unblock);
    assert!(legacy.module_dirs.is_empty());
    assert!(legacy.prepare.is_empty());
    assert_eq!(legacy.prepare_wait_ms, 0);
    assert_eq!(legacy.interface_wait_ms, 20_000);

    let experiment = config("experimental = true\n");
    assert!(!experiment.permitted());
    assert!(
        experiment
            .require_enabled()
            .unwrap_err()
            .to_string()
            .contains("WIFI_EXPERIMENTAL")
    );
    assert!(config("experimental = true\nenabled = true\n").permitted());
    assert!(!config("experimental = true\nenabled = false\n").permitted());
}

#[test]
fn wlan_specific_setup_and_library_order_survive_public_parsing() {
    let wlan = config(
        "experimental = true\nenabled = true\nunblock = true\nmodule_dirs = [\"/system_dlkm/lib/modules\"]\nprepare = [{ path = \"/sys/class/remoteproc/remoteproc1/state\", value = \"start\" }]\nprepare_wait_ms = 2000\nlibraries = [\"/system/lib64\", \"/vendor/lib64\"]\n",
    );
    assert!(wlan.require_enabled().is_ok());
    assert!(wlan.unblock);
    assert_eq!(wlan.module_dirs, ["/system_dlkm/lib/modules"]);
    assert_eq!(wlan.prepare[0].value, "start");
    assert_eq!(wlan.prepare_wait_ms, 2000);
    assert_eq!(wlan.libraries, ["/system/lib64", "/vendor/lib64"]);
}

#[test]
fn interface_wait_is_bounded_without_changing_the_legacy_default() {
    for wait in [1_000, 20_000, 60_000, 120_000] {
        assert_eq!(
            config(&format!("interface_wait_ms = {wait}\n")).interface_wait_ms,
            wait
        );
    }
    for wait in [0, 999, 120_001, u64::MAX] {
        let source = format!(
            "[device]\ncodename='x'\n[wlan]\nmodules=[]\ninterface='wlan0'\nsupplicant='/a'\nservice='a/b'\nprobe='http://example.test/'\ninterface_wait_ms={wait}\n"
        );
        assert!(
            DeviceConfig::parse(&source).is_err(),
            "accepted wait {wait}"
        );
    }
}
