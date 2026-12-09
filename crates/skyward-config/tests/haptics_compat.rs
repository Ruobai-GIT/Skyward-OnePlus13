use skyward_config::DeviceConfig;

fn parse(extra: &str) -> DeviceConfig {
    DeviceConfig::parse(&format!(
        "[device]\ncodename='fixture'\n[haptics]\nresonance='/sys/class/qcom-haptics/lra_frequency_hz'\nstrength={{lightest=0.25,strongest=0.75}}\n{extra}"
    ))
    .unwrap()
}

#[test]
fn haptics_old_configuration_retains_its_units_and_optional_fields() {
    let haptics = parse("").haptics.unwrap();
    assert!(haptics.enabled);
    assert_eq!(haptics.period, None);
    assert_eq!(haptics.input_name, None);
    assert_eq!(haptics.resonance_unit, skyward_config::ResonanceUnit::TenthsHz);
}

#[test]
fn haptics_can_explicitly_describe_hz_and_microsecond_period_file() {
    let haptics = parse("enabled=false\nresonance_unit='hz'\nperiod='/sys/class/qcom-haptics/t_lra_us'\ninput_name='qcom-hv-haptics'\n").haptics.unwrap();
    assert!(!haptics.enabled);
    assert_eq!(haptics.resonance_unit, skyward_config::ResonanceUnit::Hz);
    assert_eq!(haptics.period.as_deref(), Some("/sys/class/qcom-haptics/t_lra_us"));
    assert_eq!(haptics.input_name.as_deref(), Some("qcom-hv-haptics"));
    for bad in ["period='relative/file'", "period='/sys/../period'", "input_name=''", "resonance_unit='microseconds'"] {
        assert!(DeviceConfig::parse(&format!("[device]\ncodename='x'\n[haptics]\nresonance='/sys/frequency'\nstrength={{lightest=0.25,strongest=0.75}}\n{bad}\n")).is_err(), "{bad}");
    }
}
