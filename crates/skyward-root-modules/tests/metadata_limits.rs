use skyward_root_modules::{ErrorKind, RootModules, MAX_PROP_BYTES};
use tempfile::tempdir;

fn installed(root: &std::path::Path, name: &str, prop: &[u8]) {
    let path = root.join(name);
    std::fs::create_dir(&path).unwrap();
    std::fs::write(path.join("module.prop"), prop).unwrap();
}

#[test]
fn exceeding_valid_module_limit_rejects_the_whole_snapshot() {
    let root = tempdir().unwrap();
    for index in 0..512 { installed(root.path(), &format!("module{index:04}"), b"name=valid\n"); }
    let store = RootModules::at(root.path());
    let at_limit = store.scan().unwrap();
    assert_eq!(at_limit.modules.len(), 512);
    assert!(at_limit.issues.is_empty());
    installed(root.path(), "module0512", b"name=too many\n");
    let error = store.scan().unwrap_err();
    assert_eq!(error.kind, ErrorKind::LimitExceeded);
    assert!(!error.may_have_changed);
}

#[test]
fn exceeding_direct_entry_limit_rejects_the_whole_snapshot() {
    let root = tempdir().unwrap();
    for index in 0..1024 {
        std::fs::File::create(root.path().join(format!("entry{index}"))).unwrap();
    }
    let store = RootModules::at(root.path());
    let at_limit = store.scan().unwrap();
    assert!(at_limit.modules.is_empty());
    assert!(at_limit.issues.is_empty());
    std::fs::File::create(root.path().join("overlimit")).unwrap();
    let error = store.scan().unwrap_err();
    assert_eq!(error.kind, ErrorKind::LimitExceeded);
    assert!(!error.may_have_changed);
}

#[test]
fn displayed_fields_are_sanitized_bounded_and_warn_on_loss() {
    use skyward_root_modules::MAX_FIELD_CHARS;
    let root = tempdir().unwrap();
    let long_name = "N".repeat(MAX_FIELD_CHARS + 1);
    let property = format!("name={}{}\nversionCode=bad\nauthor=\u{7}Author\ndescription=ok\n", long_name, "\u{8}");
    installed(root.path(), "bounded", property.as_bytes());
    installed(root.path(), "fallback", b"version=v1\n");
    let snapshot = RootModules::at(root.path()).scan().unwrap();
    let bounded = &snapshot.modules[0];
    assert_eq!(bounded.metadata.name.chars().count(), MAX_FIELD_CHARS);
    assert!(!bounded.metadata.name.chars().any(char::is_control));
    assert!(bounded.warnings.iter().any(|warning| warning.contains("truncated")));
    assert!(bounded.warnings.iter().any(|warning| warning.contains("versionCode")));
    let fallback = &snapshot.modules[1];
    assert_eq!(fallback.metadata.name, "fallback");
    assert!(fallback.metadata.version_code.is_none());
    assert!(fallback.warnings.iter().any(|warning| warning.contains("id")));
}

#[test]
fn binary_missing_and_nonregular_properties_are_issues_not_modules() {
    let root = tempdir().unwrap();
    installed(root.path(), "invalidutf", b"name=\xff\n");
    installed(root.path(), "nulbyte", b"name=alpha\0beta\n");
    std::fs::create_dir(root.path().join("missing")).unwrap();
    std::fs::create_dir(root.path().join("directory")).unwrap();
    std::fs::create_dir(root.path().join("directory/module.prop")).unwrap();
    installed(root.path(), "valid", b"name=Valid\n");
    let snapshot = RootModules::at(root.path()).scan().unwrap();
    assert_eq!(snapshot.modules.len(), 1);
    assert_eq!(snapshot.modules[0].key.directory(), "valid");
    assert_eq!(snapshot.issues.len(), 4);
    for entry in ["directory", "invalidutf", "nulbyte"] {
        let issue = snapshot.issues.iter().find(|i| i.entry == entry).unwrap();
        assert_eq!(issue.error.kind, ErrorKind::InvalidMetadata);
        assert!(!issue.error.may_have_changed);
    }
    assert_eq!(snapshot.issues.iter().find(|i| i.entry == "missing").unwrap()
        .error.raw_os_error, Some(libc::ENOENT));
}

#[test]
fn metadata_byte_limit_keeps_valid_modules_and_reports_oversized_items() {
    let root = tempdir().unwrap();
    let mut boundary = b"name=At limit\n#".to_vec();
    boundary.resize(MAX_PROP_BYTES, b'x');
    installed(root.path(), "boundary", &boundary);
    boundary.push(b'x');
    installed(root.path(), "oversized", &boundary);
    installed(root.path(), "valid", b"id=valid\nname=Valid\n");
    let snapshot = RootModules::at(root.path()).scan().unwrap();
    let names: Vec<_> = snapshot.modules.iter().map(|m| m.key.directory()).collect();
    assert_eq!(names, ["boundary", "valid"]);
    assert_eq!(snapshot.modules[0].metadata.name, "At limit");
    assert_eq!(snapshot.issues.len(), 1);
    assert_eq!(snapshot.issues[0].entry, "oversized");
    assert_eq!(snapshot.issues[0].error.kind, ErrorKind::MetadataTooLarge);
    assert!(!snapshot.issues[0].error.may_have_changed);
}
