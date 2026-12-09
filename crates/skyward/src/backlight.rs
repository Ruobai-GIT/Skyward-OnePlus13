use anyhow::{Context, Result, anyhow, ensure};
use std::{fs, path::Path};

pub(crate) fn normal_max_or_sysfs_max(max: u32, lookup: impl FnOnce() -> Result<u32>) -> u32 {
    lookup().unwrap_or_else(|error| {
        eprintln!("backlight normal maximum unavailable; using sysfs maximum {max}: {error:#}");
        max
    })
}

/// How a panel's node in the device tree may give its normal maximum: the
/// property holding it, and the one holding the whole range on the same
/// scale. The 13 Ultra's panel gives both on a finer scale of its own that
/// spans the same light as the backlight's range; the 17 Ultra's gives them
/// on the backlight's own scale. The panels of the Xiaomi 13 and 15, of the
/// 14 and the K80 series and one of the K90's give it only as the level
/// their factory tests drive the panel to, on the backlight's own scale:
/// the 13 Ultra's panels give that level as well, and it comes to the same
/// half of their range as the normal maximum they give.
const NORMAL_MAX: [(&str, &str); 4] = [
    ("mi,normal-max-brightness-clone", "mi,max-brightness-clone"),
    ("mi,max-brightness-normal", "qcom,mdss-dsi-bl-max-level"),
    ("mi,mdss-dsi-fac-bl-max-level", "qcom,mdss-dsi-bl-max-level"),
    (
        "oplus,dsi-bl-normal-max-level",
        "qcom,mdss-dsi-bl-max-level",
    ),
];

/// Read the first normal-maximum property and scale it to the sysfs range.
/// A selected malformed or incomplete pair is an error, even if later pairs exist.
/// DT values share their own scale; `max` may be smaller and may be zero.
pub(crate) fn normal_max_at(node: &Path, panel: &str, max: u32) -> Result<u32> {
    let cell = |prop: &str| -> Result<u32> {
        let path = node.join(prop);
        let bytes = fs::read(&path).with_context(|| format!("read {}", path.display()))?;
        let cell: [u8; 4] = bytes
            .as_slice()
            .try_into()
            .map_err(|_| anyhow!("{} is not one cell", path.display()))?;
        Ok(u32::from_be_bytes(cell))
    };
    let (normal, full) = NORMAL_MAX
        .iter()
        .find(|(normal, _)| node.join(normal).exists())
        .with_context(|| {
            format!("panel {panel} gives its normal maximum as none of {NORMAL_MAX:?}")
        })?;
    let (normal, full) = (cell(normal)?, cell(full)?);
    ensure!(
        normal > 0 && normal <= full,
        "panel {panel}: normal maximum {normal} out of {full}"
    );
    Ok((f64::from(max) * f64::from(normal) / f64::from(full)).round() as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    const CLONE: &str = "mi,normal-max-brightness-clone";
    const CLONE_FULL: &str = "mi,max-brightness-clone";
    const MI: &str = "mi,max-brightness-normal";
    const FACTORY: &str = "mi,mdss-dsi-fac-bl-max-level";
    const OPLUS: &str = "oplus,dsi-bl-normal-max-level";
    const FULL: &str = "qcom,mdss-dsi-bl-max-level";

    fn put(node: &Path, prop: &str, value: u32) {
        fs::write(node.join(prop), value.to_be_bytes()).unwrap();
    }

    #[test]
    fn each_vendor_pair_uses_big_endian_cells() {
        for (normal, full) in [
            (CLONE, CLONE_FULL),
            (MI, FULL),
            (FACTORY, FULL),
            (OPLUS, FULL),
        ] {
            let dir = tempfile::tempdir().unwrap();
            put(dir.path(), normal, 256);
            put(dir.path(), full, 1024);
            assert_eq!(normal_max_at(dir.path(), "panel", 1000).unwrap(), 250);
        }
    }

    #[test]
    fn normal_max_lookup_uses_oplus_level_or_sysfs_maximum() {
        let dir = tempfile::tempdir().unwrap();
        put(dir.path(), OPLUS, 512);
        put(dir.path(), FULL, 1024);

        assert_eq!(
            normal_max_or_sysfs_max(2047, || normal_max_at(dir.path(), "oplus-panel", 2047)),
            1024
        );
        put(dir.path(), OPLUS, 1024);
        assert_eq!(
            normal_max_or_sysfs_max(2047, || normal_max_at(dir.path(), "oplus-panel", 2047)),
            2047
        );

        fs::remove_file(dir.path().join(OPLUS)).unwrap();
        assert_eq!(
            normal_max_or_sysfs_max(2047, || normal_max_at(dir.path(), "oplus-panel", 2047)),
            2047
        );
        assert_eq!(
            normal_max_or_sysfs_max(2047, || Err(anyhow!("panel missing from device tree"))),
            2047
        );
    }

    #[test]
    fn mi_priority_is_preserved_ahead_of_oplus() {
        let dir = tempfile::tempdir().unwrap();
        let node = dir.path();
        put(node, CLONE, 100);
        put(node, CLONE_FULL, 1000);
        put(node, MI, 200);
        put(node, FACTORY, 300);
        put(node, OPLUS, 400);
        put(node, FULL, 1000);
        for (selected, expected) in [(CLONE, 100), (MI, 200), (FACTORY, 300), (OPLUS, 400)] {
            assert_eq!(normal_max_at(node, "panel", 1000).unwrap(), expected);
            fs::remove_file(node.join(selected)).unwrap();
        }
    }

    #[test]
    fn missing_properties_and_node_propagate_errors() {
        let dir = tempfile::tempdir().unwrap();
        let node = dir.path();
        let error = normal_max_at(node, "missing-panel", 1000)
            .unwrap_err()
            .to_string();
        assert!(error.contains("panel missing-panel gives its normal maximum as none"));
        assert!(normal_max_at(&node.join("absent"), "panel", 1000).is_err());
        put(node, OPLUS, 500);
        assert!(
            normal_max_at(node, "panel", 1000)
                .unwrap_err()
                .to_string()
                .contains(FULL)
        );
    }

    #[test]
    fn selected_mi_error_does_not_fall_through_to_valid_oplus() {
        let dir = tempfile::tempdir().unwrap();
        let node = dir.path();
        put(node, OPLUS, 500);
        put(node, FULL, 1000);
        put(node, CLONE, 250);
        assert!(normal_max_at(node, "panel", 1000).is_err()); // Missing clone full.
        put(node, CLONE_FULL, 1000);
        fs::write(node.join(CLONE), [1, 2, 3]).unwrap();
        assert!(normal_max_at(node, "panel", 1000).is_err());
        put(node, CLONE, 0);
        assert!(normal_max_at(node, "panel", 1000).is_err());
        put(node, CLONE, 1001);
        assert!(normal_max_at(node, "panel", 1000).is_err());
    }

    #[test]
    fn cells_must_be_exactly_one_u32() {
        let dir = tempfile::tempdir().unwrap();
        let node = dir.path();
        // Five/eight bytes also cover values wider than a u32, not truncated cells.
        for prop in [OPLUS, FULL] {
            for bytes in [
                vec![],
                vec![1],
                vec![1, 2, 3],
                vec![1, 0, 0, 0, 0],
                vec![0xff; 8],
            ] {
                put(node, OPLUS, 500);
                put(node, FULL, 1000);
                fs::write(node.join(prop), bytes).unwrap();
                let error = normal_max_at(node, "panel", 1000).unwrap_err().to_string();
                assert!(error.contains(prop) && error.contains("is not one cell"));
            }
        }
    }

    #[test]
    fn zero_and_out_of_range_dt_values_remain_errors_even_with_zero_max() {
        let dir = tempfile::tempdir().unwrap();
        for (normal, full) in [(0, 1000), (1, 0), (0, 0), (1001, 1000)] {
            put(dir.path(), OPLUS, normal);
            put(dir.path(), FULL, full);
            for max in [0, 1000] {
                let error = normal_max_at(dir.path(), "invalid-panel", max)
                    .unwrap_err()
                    .to_string();
                assert_eq!(
                    error,
                    format!("panel invalid-panel: normal maximum {normal} out of {full}")
                );
            }
        }
    }

    #[test]
    fn ratios_round_on_sysfs_scale_including_different_units_and_zero_max() {
        let dir = tempfile::tempdir().unwrap();
        for (normal, full, max, expected) in [
            (500, 1000, 1000, 500),
            (1, 2, 5, 3),
            (1, 3, 10, 3),
            (2, 3, 10, 7),
            (4096, 8192, 2047, 1024), // normal > sysfs max is valid.
            (8192, 8192, 2047, 2047),
            (1, 2, 0, 0),
            (u32::MAX, u32::MAX, 0, 0),
            (u32::MAX, u32::MAX, u32::MAX, u32::MAX),
            (u32::MAX - 1, u32::MAX, u32::MAX, u32::MAX - 1),
            (1, 2, u32::MAX, 2_147_483_648),
            (1, u32::MAX, u32::MAX, 1),
        ] {
            put(dir.path(), OPLUS, normal);
            put(dir.path(), FULL, full);
            let actual = normal_max_at(dir.path(), "panel", max).unwrap();
            assert_eq!(actual, expected, "normal={normal}, full={full}, max={max}");
            assert!(actual <= max);
        }
    }
}
