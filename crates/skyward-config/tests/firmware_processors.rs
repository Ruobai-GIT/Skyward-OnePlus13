use skyward_config::DeviceConfig;

/// The supplied boots enumerate ADSP as remoteproc0 and remoteproc1;
/// 3000000.remoteproc-adsp is their shared identity. These are offline
/// parsing assertions, not a claim about driver or device readiness.
#[test]
fn dodge_starts_its_named_battery_processor_independently_of_wlan() {
    let cfg = DeviceConfig::parse(include_str!("../../../devices/dodge.toml")).unwrap();
    let firmware = cfg.firmware.unwrap();
    assert_eq!(firmware.partition, "modem");
    assert_eq!(firmware.processors, ["3000000.remoteproc-adsp"]);
    let wlan = cfg.wlan.unwrap();
    assert!(wlan.experimental && wlan.permitted());
    assert!(wlan.prepare.is_empty(), "WLAN must not start a numbered processor");
    assert_eq!(wlan.prepare_wait_ms, 0);
    assert_eq!(wlan.interface_wait_ms, 60_000);
}

#[test]
fn firmware_processors_reject_empty_paths_whitespace_and_duplicates() {
    let text = include_str!("../../../devices/dodge.toml");
    let original = "processors = [\"3000000.remoteproc-adsp\"]";
    for name in ["", "../adsp", "remoteproc1/state", "adsp state"] {
        let input = text.replace(original, &format!("processors = [{name:?}]"));
        assert!(DeviceConfig::parse(&input).is_err(), "accepted invalid processor name {name:?}");
    }
    let input = text.replace(original, "processors = [\"3000000.remoteproc-adsp\", \"3000000.remoteproc-adsp\"]");
    assert!(DeviceConfig::parse(&input).is_err(), "duplicate processor requests must be rejected");
}

#[test]
fn legacy_firmware_without_processors_does_not_request_any_start() {
    let input = include_str!("../../../devices/dodge.toml")
        .replace("processors = [\"3000000.remoteproc-adsp\"]", "");
    let cfg = DeviceConfig::parse(&input).unwrap();
    assert!(cfg.firmware.unwrap().processors.is_empty());
}
