//! Configuration and optional-hardware seam shared by the UI and diagnostics.
use anyhow::{Context, Result, ensure};
use skyward_config::{Haptics, ResonanceUnit};
use crate::waveform::{RATE, TICKS_RATE};
use std::fs;

/// Normalize only the explicitly configured unit; file names do not set units.
/// Cap allocation before building either custom sample buffer.
const MAX_WAVEFORM_SAMPLES: f32 = 2_000_000.0;
// This is an application-level sampling invariant, not a claim about the
// target motor. A click must contain at least four samples at RATE.
const MIN_ROUNDED_CLICK_SAMPLES: f32 = 4.0;
// Four digital samples per synthesized resonant cycle. This is a waveform
// representation limit, not a claim about the motor's physical range.
const MIN_SAMPLES_PER_CYCLE: f32 = 4.0;

/// Normalize the configured frequency; use the optional microsecond period
/// only if the primary frequency file cannot be read or parsed.
pub(crate) fn motor_hz(cfg: &Haptics) -> Result<f32> {
    let primary = (|| -> Result<f32> {
        let text = fs::read_to_string(&cfg.resonance)
            .with_context(|| format!("read {}", cfg.resonance))?;
        let value: u32 = text.split_whitespace().next().and_then(|n| n.parse().ok())
            .with_context(|| format!("{} holds {text:?}", cfg.resonance))?;
        ensure!(value > 0, "{} says the motor swings at 0 Hz", cfg.resonance);
        Ok(match cfg.resonance_unit {
            ResonanceUnit::TenthsHz => value as f32 / 10.0,
            ResonanceUnit::Hz => value as f32,
        })
    })();
    let hz = match primary {
        Ok(hz) => hz,
        Err(primary_error) => match &cfg.period {
            None => return Err(primary_error),
            Some(path) => {
                let text = fs::read_to_string(path)
                    .with_context(|| format!("primary frequency failed ({primary_error:#}); read microsecond period {path}"))?;
                let micros: u32 = text.split_whitespace().next().and_then(|n| n.parse().ok())
                    .with_context(|| format!("microsecond period {path} holds {text:?}"))?;
                ensure!(micros > 0, "microsecond period {path} is zero");
                1_000_000.0 / micros as f32
            }
        },
    };
    ensure!(hz.is_finite() && hz > 0.0, "motor frequency {hz} Hz is not finite and positive");
    let click_samples = (3.5 * 8_000.0 / hz).round();
    ensure!(click_samples >= MIN_ROUNDED_CLICK_SAMPLES, "motor frequency {hz} Hz would produce fewer than {MIN_ROUNDED_CLICK_SAMPLES} click samples");
    let samples_per_cycle = RATE as f32 / hz;
    ensure!(
        TICKS_RATE as f32 / hz >= MIN_SAMPLES_PER_CYCLE,
        "motor frequency {hz} Hz leaves fewer than {MIN_SAMPLES_PER_CYCLE} samples per synthesized tick cycle",
    );
    ensure!(
        cfg.click.is_some() || samples_per_cycle >= MIN_SAMPLES_PER_CYCLE,
        "motor frequency {hz} Hz leaves fewer than {MIN_SAMPLES_PER_CYCLE} samples per synthesized click cycle",
    );
    // `waveform::ticks` scales the 67.3 ms pattern by TICKS_HZ / hz.
    let tick_samples = 67.3 * 172.7 * 24_000.0 / 1_000.0 / hz;
    ensure!(click_samples <= MAX_WAVEFORM_SAMPLES && tick_samples <= MAX_WAVEFORM_SAMPLES,
        "motor frequency {hz} Hz exceeds the bounded waveform sample budget");
    Ok(hz)
}

/// A disabled or unavailable optional motor never prevents the recovery UI from opening.
pub(crate) fn optional<T>(enabled: bool, open: impl FnOnce() -> Result<T>) -> Option<T> {
    if !enabled { return None; }
    match open() {
        Ok(motor) => Some(motor),
        Err(error) => {
            eprintln!("optional haptics unavailable: {error:#}");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use skyward_config::DeviceConfig;
    use std::fs;

    fn config(path: &std::path::Path, extra: &str) -> skyward_config::Haptics {
        DeviceConfig::parse(&format!("[device]\ncodename='fixture'\n[haptics]\nresonance='{}'\nstrength={{lightest=0.25,strongest=0.75}}\n{extra}", path.display())).unwrap().haptics.unwrap()
    }

    #[test]
    fn optional_haptics_gate_skips_opening_and_degrades_errors() {
        use std::cell::Cell;
        let calls = Cell::new(0);
        assert_eq!(optional(false, || {
            calls.set(calls.get() + 1);
            Ok::<_, anyhow::Error>(7)
        }), None);
        assert_eq!(calls.get(), 0, "disabled haptics never open a device");
        assert_eq!(optional(true, || Ok::<_, anyhow::Error>(7)), Some(7));
        assert_eq!(optional(true, || Err::<u8, _>(anyhow::anyhow!("missing motor"))), None);
    }

    #[test]
    fn frequency_units_preserve_legacy_and_honor_explicit_hertz() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("frequency");
        fs::write(&file, "131\n").unwrap();
        assert_eq!(motor_hz(&config(&file, "")).unwrap(), 13.1);
        assert_eq!(motor_hz(&config(&file, "resonance_unit='hz'\n")).unwrap(), 131.0);
        for hz in [13.1, 131.0, 2_000.0, 3_999.0] {
            assert!(crate::waveform::made(hz).iter().any(|&sample| sample != 0), "{hz} Hz click has an audible sample");
        }
    }

    #[test]
    fn optional_period_is_a_fallback_in_microseconds_not_an_effect_period() {
        let dir = tempfile::tempdir().unwrap();
        let frequency = dir.path().join("frequency");
        let period = dir.path().join("period");
        fs::write(&period, "7692\n").unwrap();
        fs::write(&frequency, "0\n").unwrap();
        let cfg = config(&frequency, &format!("resonance_unit='hz'\nperiod='{}'\n", period.display()));
        assert!((motor_hz(&cfg).unwrap() - 130.0052).abs() < 0.001);
        fs::write(&frequency, "131\n").unwrap();
        assert_eq!(motor_hz(&cfg).unwrap(), 131.0, "frequency remains primary");
        fs::write(&frequency, "0\n").unwrap();
        assert!((motor_hz(&cfg).unwrap() - 130.0052).abs() < 0.001);
        for bad in ["0", "bad", "4294967296", "4294967295"] {
            fs::write(&period, bad).unwrap();
            assert!(motor_hz(&cfg).is_err(), "invalid or excessive sample budget: {bad}");
        }
        fs::write(&period, "10000000\n").unwrap();
        fs::write(&frequency, "0\n").unwrap();
        assert!(motor_hz(&cfg).is_err(), "the scaled tick allocation is bounded");
        fs::write(&period, "1\n").unwrap();
        assert!(motor_hz(&cfg).is_err(), "MHz inputs exceed the sample-rate range");
        // A normal 500 Hz fallback is accepted; high-frequency calibration
        // values are rejected before a zero-valued click can be synthesized.
        fs::write(&period, "2000\n").unwrap();
        assert!(motor_hz(&cfg).is_ok(), "a normal fallback frequency is accepted");
        fs::write(&period, "250\n").unwrap();
        assert!(motor_hz(&cfg).is_err(), "4,000 Hz exceeds the synthesized click Nyquist limit");
        fs::write(&period, "125\n").unwrap();
        assert!(motor_hz(&cfg).is_err(), "8,000 Hz would synthesize only zero-valued samples");
        fs::write(&period, "2000\n").unwrap();
        let sampled_hz = motor_hz(&cfg).unwrap();
        assert!(crate::waveform::made(sampled_hz).iter().any(|&sample| sample != 0));
        let old = config(&frequency, "");
        assert!(motor_hz(&old).is_err(), "no optional period stays an error");
    }
}
