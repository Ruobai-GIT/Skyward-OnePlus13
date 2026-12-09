use skyward_config::DeviceConfig;
use std::{fs, path::PathBuf};

fn devices() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../devices")
}

fn text(name: &str) -> String {
    let path = devices().join(format!("{name}.toml"));
    fs::read_to_string(&path).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
}

fn dodge() -> DeviceConfig {
    DeviceConfig::parse(&text("dodge")).expect("dodge candidate must parse")
}

// Test the public parsing seam using the shipped files, without device access.
// Literal expectations below come from the audited source configuration.
#[test]
fn dodge_preserves_source_identity_and_display() {
    let cfg = dodge();
    assert_eq!(cfg.device.codename, "OP5D0DL1");
    assert_eq!(
        skyward_config::codename(&text("dodge")).unwrap(),
        "OP5D0DL1"
    );
    assert_eq!(cfg.device.brand, "OnePlus");
    assert_eq!(cfg.device.model, "OnePlus 13");
    assert!(cfg.device.ab);
    assert_eq!(cfg.device.os_version_prop, "ro.build.display.id");
    assert_eq!(
        (cfg.display.width, cfg.display.height, cfg.display.density),
        (1440, 3168, 560)
    );
    assert_eq!(cfg.display.diagonal, Some(6.82));
    assert_eq!(cfg.display.corner_radius, 0);
}

#[test]
fn dodge_preserves_mounts_module_search_order_and_load_list() {
    let cfg = dodge();
    assert_eq!(cfg.firmware.unwrap().partition, "modem");
    assert_eq!(cfg.partitions.mounted, ["persist"]);
    assert_eq!(
        cfg.modules.sources,
        ["vendor_boot", "vendor_dlkm", "vendor", "system_dlkm"]
    );
    assert_eq!(cfg.modules.load, ["oplus_bsp_synaptics_tcm2", "nxp-nci"]);
}

#[test]
fn dodge_preserves_nfc_service_order_credentials_and_readiness() {
    let cfg = dodge();
    let expected = [
        (
            "/odm/bin/hw/vendor.oplus.hardware.nfc_aidl-service",
            "nfc",
            vec!["nfc"],
            "vendor.oplus.hardware.nfc.IOplusNfc/default",
        ),
        (
            "/odm/bin/hw/vendor.oplus.hardware.nfcExtns-service",
            "system",
            vec!["nfc", "system"],
            "vendor.oplus.hardware.nfcExtns.INfcExtns/default",
        ),
        (
            "/odm/bin/hw/android.hardware.nfc-service.nxp",
            "nfc",
            vec!["nfc", "drmrpc", "system"],
            "android.hardware.nfc.INfc/default",
        ),
    ];
    assert_eq!(cfg.services.len(), expected.len());
    for (service, (path, user, groups, ready)) in cfg.services.iter().zip(expected) {
        assert_eq!(service.path, path);
        assert_eq!(service.user.as_deref(), Some(user), "{path}");
        // The first group is the primary GID, including nfc for user system.
        assert_eq!(service.groups, groups, "{path}");
        assert_eq!(
            service.libraries,
            [
                "/system/lib64",
                "/vendor/lib64",
                "/vendor/lib64/hw",
                "/odm/lib64"
            ],
            "{path}"
        );
        assert_eq!(service.ready_service.as_deref(), Some(ready), "{path}");
        assert!(!service.oneshot, "{path}");
        assert!(service.args.is_empty(), "{path}");
        assert!(service.ready_property.is_none(), "{path}");
        assert!(service.ready_hardware_service.is_none(), "{path}");
        assert!(service.when.is_none(), "{path}");
        assert!(service.registers.is_empty(), "{path}");
        assert!(service.capabilities.is_empty(), "{path}");
    }
}

#[test]
fn dodge_preserves_nfc_node_ownership_and_octal_mode() {
    let cfg = dodge();
    assert_eq!(cfg.owners.len(), 1);
    let owner = &cfg.owners[0];
    assert_eq!(owner.user, "nfc");
    assert_eq!(owner.group, "nfc");
    assert_eq!(owner.mode, 0o660);
    assert_eq!(owner.paths, ["/dev/nq-nci"]);
}

#[test]
fn dodge_keeps_unspecified_device_features_at_their_defaults() {
    let cfg = dodge();
    assert!(cfg.device.soc.is_none());
    assert!(cfg.touch.writes.is_empty());
    assert!(cfg.logd.is_none());
    assert!(cfg.update.is_none());
    assert!(cfg.stock.is_none());
    assert!(cfg.wipe.logs.is_empty());
    assert!(cfg.backup.efs.is_empty());
    assert!(cfg.backup.data_skipped.is_empty());
}

#[test]
fn all_original_device_files_still_parse_through_the_public_interface() {
    // Explicit baseline names make deleting or skipping a fixture fail the test.
    // Parse every original file; a directory count alone would miss regressions.
    for name in [
        "annibale", "athens", "aurora", "byron", "dada", "fuxi", "haotian", "houji", "ishtar",
        "miro", "myron", "nezha", "nuwa", "pandora", "popsicle", "pudding", "shennong", "songyuan",
        "warsaw", "xuanyuan", "zorn",
    ] {
        let input = text(name);
        let cfg =
            DeviceConfig::parse(&input).unwrap_or_else(|error| panic!("{name}.toml: {error:#}"));
        assert!(
            !cfg.device.codename.is_empty(),
            "{name}.toml has no identity"
        );
        if let Some(wlan) = &cfg.wlan {
            assert_eq!(
                wlan.interface_wait_ms, 20_000,
                "{name}.toml legacy wait changed"
            );
        }
        assert_eq!(
            skyward_config::codename(&input).unwrap(),
            cfg.device.codename,
            "{name}.toml"
        );
    }
}

#[test]
fn dodge_restores_verified_haptics_and_permits_manual_wlan_with_bounded_wait() {
    let cfg = dodge();
    let wlan = cfg.wlan.unwrap();
    assert!(wlan.experimental && wlan.permitted());
    assert_eq!(wlan.enabled, Some(true));
    assert_eq!(wlan.interface_wait_ms, 60_000);
    assert!(wlan.prepare.is_empty());
    assert_eq!(wlan.prepare_wait_ms, 0);
    assert_eq!(cfg.firmware.as_ref().unwrap().processors, ["3000000.remoteproc-adsp"]);
    let h = cfg.haptics.unwrap();
    assert!(h.enabled);
    assert_eq!(h.resonance, "/sys/class/qcom-haptics/lra_frequency_hz");
    assert_eq!(h.resonance_unit, skyward_config::ResonanceUnit::Hz);
    assert_eq!(
        h.period.as_deref(),
        Some("/sys/class/qcom-haptics/t_lra_us")
    );
    assert_eq!(h.input_name.as_deref(), Some("qcom-hv-haptics"));
    assert_eq!((h.strength.lightest, h.strength.strongest), (0.25, 0.75));
}
