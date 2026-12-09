use skyward_vab::{slot_inventory_at, Slot};
use std::{fs, path::Path};

#[test]
fn inventory_keeps_each_slots_copy_on_write_row_without_changing_metadata() {
    let fixture = Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/../skyward-lp/tests/ishtar-super-metadata.bin"));
    let before = fs::read(fixture).unwrap();
    for slot in [Slot::A, Slot::B] {
        let rows = slot_inventory_at(fixture, slot).unwrap();
        assert_eq!(rows, vec![
            ("odm".into(), true),
            ("product".into(), true),
            ("system".into(), true),
            ("system_dlkm".into(), true),
            ("system_ext".into(), true),
            ("vendor".into(), true),
            ("vendor_dlkm".into(), true),
            ("mi_ext".into(), true),
            ("odm-cow".into(), false),
        ], "all metadata rows of {slot:?}, including display-only COW");
    }
    assert_eq!(fs::read(fixture).unwrap(), before, "inventory is read-only");
}
