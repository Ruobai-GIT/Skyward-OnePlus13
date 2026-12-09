use skyward_root_modules::RootModules;
use tempfile::tempdir;

#[test]
fn readable_empty_root_is_a_real_empty_snapshot() {
    let root = tempdir().unwrap();
    let snapshot = RootModules::at(root.path()).scan().unwrap();
    assert!(snapshot.modules.is_empty());
    assert!(snapshot.issues.is_empty());
    assert!(!snapshot.read_only);
}

#[test]
fn missing_file_and_invalid_roots_are_typed_errors() {
    use skyward_root_modules::ErrorKind;
    let fixture = tempdir().unwrap();
    let missing = fixture.path().join("missing");
    let error = RootModules::at(&missing).scan().unwrap_err();
    assert_eq!(error.kind, ErrorKind::RootMissing);
    assert!(!error.may_have_changed);
    assert!(!missing.exists());
    let file = fixture.path().join("file");
    std::fs::write(&file, b"sentinel").unwrap();
    assert_eq!(RootModules::at(&file).scan().unwrap_err().kind, ErrorKind::NotDirectory);
    for path in ["relative/path", "/tmp/../outside"] {
        assert_eq!(RootModules::at(path).scan().unwrap_err().kind, ErrorKind::InvalidName);
    }
}

fn installed(root: &std::path::Path, name: &str, prop: &[u8]) -> std::path::PathBuf {
    let path = root.join(name);
    std::fs::create_dir(&path).unwrap();
    std::fs::write(path.join("module.prop"), prop).unwrap();
    path
}

#[test]
fn scans_sorted_modules_and_bounded_display_metadata() {
    let root = tempdir().unwrap();
    installed(root.path(), "zulu", b"id=zulu\nname=Zulu\n");
    installed(root.path(), "alpha", b"# comment\r\nid=../../outside\r\nname=First\r\nname=Alpha\r\nversion=v1.2\r\nversionCode=42\r\nauthor=Tester\r\ndescription=a=b\r\nunknown=$(touch sentinel)\n");
    let snapshot = RootModules::at(root.path()).scan().unwrap();
    assert!(snapshot.issues.is_empty());
    assert_eq!(snapshot.modules.len(), 2);
    let alpha = &snapshot.modules[0];
    assert_eq!(alpha.key.directory(), "alpha");
    assert_eq!(alpha.metadata.id, "../../outside");
    assert_eq!(alpha.metadata.name, "Alpha");
    assert_eq!(alpha.metadata.version, "v1.2");
    assert_eq!(alpha.metadata.version_code, Some(42));
    assert_eq!(alpha.metadata.author, "Tester");
    assert_eq!(alpha.metadata.description, "a=b");
    assert!(!alpha.warnings.is_empty());
    assert_eq!(snapshot.modules[1].key.directory(), "zulu");
    assert!(alpha.flags.enabled);
    assert!(!alpha.flags.pending_remove);
    assert!(!root.path().join("sentinel").exists());
}

mod common;

#[test]
fn cached_boot_content_is_detected_by_fixed_names_without_following_links() {
    use skyward_root_modules::Capability;
    use std::os::unix::fs::symlink;
    let root = tempdir().unwrap();
    let both = installed(root.path(), "both", b"id=both\n");
    let init = installed(root.path(), "init", b"id=init\n");
    installed(root.path(), "plain", b"id=plain\n");
    let pre = installed(root.path(), "pre", b"id=pre\n");
    std::fs::create_dir(both.join("initrc")).unwrap();
    std::fs::write(both.join("initrc/keep.rc"), b"ignored content").unwrap();
    std::fs::create_dir(both.join("preinit")).unwrap();
    std::fs::write(init.join("initrc"), b"name existence, not content").unwrap();
    symlink("nonexistent-target", pre.join("preinit")).unwrap();
    let before = common::protected_tree(root.path(), &[]);
    let snapshot = RootModules::at(root.path()).scan().unwrap();
    assert!(snapshot.issues.is_empty());
    let observed: Vec<_> = snapshot.modules.iter()
        .map(|module| (module.key.directory(), module.capability)).collect();
    assert_eq!(observed, [
        ("both", Capability::CachedBootContent { initrc: true, preinit: true }),
        ("init", Capability::CachedBootContent { initrc: true, preinit: false }),
        ("plain", Capability::CommonMarkers),
        ("pre", Capability::CachedBootContent { initrc: false, preinit: true }),
    ]);
    assert_eq!(common::protected_tree(root.path(), &[]), before);
}

#[test]
fn cached_content_added_after_scan_blocks_all_marker_changes() {
    use skyward_root_modules::ErrorKind;
    let root = tempdir().unwrap();
    let paths: Vec<_> = ["alpha", "beta", "gamma"].iter()
        .map(|name| installed(root.path(), name, b"name=fixture\n")).collect();
    let store = RootModules::at(root.path());
    let observed = store.scan().unwrap();
    std::fs::create_dir(paths[0].join("initrc")).unwrap();
    std::fs::create_dir(paths[1].join("preinit")).unwrap();
    std::fs::create_dir(paths[2].join("initrc")).unwrap();
    std::fs::create_dir(paths[2].join("preinit")).unwrap();
    let before = common::protected_tree(root.path(), &[]);
    for module in &observed.modules {
        for result in [store.set_enabled(&module.key, true),
                       store.set_enabled(&module.key, false), store.mark_remove(&module.key)] {
            let error = result.unwrap_err();
            assert_eq!(error.kind, ErrorKind::CachedBootContent);
            assert!(!error.may_have_changed);
            assert_eq!(common::protected_tree(root.path(), &[]), before);
        }
    }
}

#[test]
fn disabling_changes_only_empty_mode_0600_marker_and_reads_disk() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let fixture = tempdir().unwrap();
    let root = fixture.path().join("modules");
    std::fs::create_dir(&root).unwrap();
    let alpha = installed(&root, "alpha", b"id=../../outside\nname=Alpha\n");
    installed(&root, "beta", b"id=beta\nname=Beta\n");
    std::fs::write(fixture.path().join("outside"), b"untouched outside").unwrap();
    for file in ["skip_mount", "update", "service.sh", "uninstall.sh", "resource.bin"] {
        std::fs::write(alpha.join(file), b"script/resource sentinel; never executed\n").unwrap();
        std::fs::set_permissions(alpha.join(file), std::fs::Permissions::from_mode(0o640)).unwrap();
    }
    let before = common::protected_tree(fixture.path(), &["modules/alpha/disable"]);
    let store = RootModules::at(&root);
    let module = store.scan().unwrap().modules.remove(0);
    let disabled = store.set_enabled(&module.key, false).unwrap();
    assert!(!disabled.flags.enabled);
    assert!(!disabled.flags.pending_remove);
    let marker = alpha.join("disable");
    let metadata = std::fs::symlink_metadata(&marker).unwrap();
    assert!(metadata.is_file());
    assert_eq!(metadata.nlink(), 1);
    assert_eq!(metadata.mode() & 0o777, 0o600);
    assert_eq!(std::fs::read(&marker).unwrap(), b"");
    assert_eq!(store.scan().unwrap().modules[0], disabled);
    assert_eq!(common::protected_tree(fixture.path(), &["modules/alpha/disable"]), before);
}

#[test]
fn enabling_removes_only_disable_and_repeated_requests_preserve_files() {
    use std::os::unix::fs::PermissionsExt;
    let root = tempdir().unwrap();
    let alpha = installed(root.path(), "alpha", b"id=alpha\nname=Alpha\n");
    std::fs::write(alpha.join("disable"), b"keep until enabled").unwrap();
    std::fs::set_permissions(alpha.join("disable"), std::fs::Permissions::from_mode(0o640)).unwrap();
    std::fs::write(alpha.join("skip_mount"), b"keep me").unwrap();
    let store = RootModules::at(root.path());
    let module = store.scan().unwrap().modules.remove(0);
    assert!(!module.flags.enabled);
    let before = common::protected_tree(root.path(), &[]);
    let same = store.set_enabled(&module.key, false).unwrap();
    assert_eq!(common::protected_tree(root.path(), &[]), before);
    let before = common::protected_tree(root.path(), &["alpha/disable"]);
    let enabled = store.set_enabled(&same.key, true).unwrap();
    assert!(enabled.flags.enabled);
    assert!(!alpha.join("disable").exists());
    assert_eq!(common::protected_tree(root.path(), &["alpha/disable"]), before);
    assert!(store.set_enabled(&enabled.key, true).unwrap().flags.enabled);
    assert_eq!(common::protected_tree(root.path(), &["alpha/disable"]), before);
}

#[test]
fn pending_removal_blocks_both_switch_directions_without_touching_disk() {
    use skyward_root_modules::ErrorKind;
    let root = tempdir().unwrap();
    let alpha = installed(root.path(), "alpha", b"id=alpha\n");
    let beta = installed(root.path(), "beta", b"id=beta\n");
    std::fs::write(alpha.join("disable"), b"previous setting").unwrap();
    let store = RootModules::at(root.path());
    let observed = store.scan().unwrap();
    // Exercise revalidation using keys scanned before the framework marks removal.
    for path in [&alpha, &beta] {
        std::fs::write(path.join("remove"), b"pending").unwrap();
    }
    let before = common::protected_tree(root.path(), &[]);
    let freshly_scanned = store.scan().unwrap();
    assert!(!freshly_scanned.modules[0].flags.enabled);
    assert!(freshly_scanned.modules[1].flags.enabled);
    for (old, fresh) in observed.modules.iter().zip(&freshly_scanned.modules) {
        assert!(fresh.flags.pending_remove);
        for enabled in [true, false] {
            let error = store.set_enabled(&old.key, enabled).unwrap_err();
            assert_eq!(error.kind, ErrorKind::PendingRemoval);
            assert!(!error.may_have_changed);
            assert_eq!(common::protected_tree(root.path(), &[]), before);
        }
        assert_eq!(store.mark_remove(&old.key).unwrap(), *fresh);
        assert_eq!(common::protected_tree(root.path(), &[]), before);
    }
}

#[test]
fn removal_is_only_a_marker_and_preserves_existing_marker_content() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let root = tempdir().unwrap();
    let alpha = installed(root.path(), "alpha", b"id=alpha\nname=Alpha\n");
    for name in ["disable", "uninstall.sh", "resource"] {
        std::fs::write(alpha.join(name), b"retained").unwrap();
    }
    let store = RootModules::at(root.path());
    let module = store.scan().unwrap().modules.remove(0);
    let before = common::protected_tree(root.path(), &["alpha/remove"]);
    let pending = store.mark_remove(&module.key).unwrap();
    assert!(pending.flags.pending_remove);
    assert!(!pending.flags.enabled);
    assert_eq!(std::fs::read(alpha.join("remove")).unwrap(), b"");
    assert_eq!(std::fs::metadata(alpha.join("remove")).unwrap().mode() & 0o777, 0o600);
    assert_eq!(common::protected_tree(root.path(), &["alpha/remove"]), before);
    std::fs::write(alpha.join("remove"), b"framework annotation").unwrap();
    std::fs::set_permissions(alpha.join("remove"), std::fs::Permissions::from_mode(0o640)).unwrap();
    let before = common::protected_tree(root.path(), &[]);
    assert!(store.mark_remove(&pending.key).unwrap().flags.pending_remove);
    assert_eq!(common::protected_tree(root.path(), &[]), before);
}

#[test]
fn replacing_a_property_with_malformed_content_invalidates_the_old_key() {
    use skyward_root_modules::ErrorKind;
    let fixture = tempdir().unwrap();
    let root = fixture.path().join("modules");
    std::fs::create_dir(&root).unwrap();
    let alpha = installed(&root, "alpha", b"id=alpha\n");
    let store = RootModules::at(&root);
    let old = store.scan().unwrap().modules.remove(0);
    std::fs::rename(alpha.join("module.prop"), fixture.path().join("old.prop")).unwrap();
    std::fs::write(alpha.join("module.prop"), b"name=\xff\n").unwrap();
    let before = common::protected_tree(fixture.path(), &[]);
    let error = store.set_enabled(&old.key, false).unwrap_err();
    assert_eq!(error.kind, ErrorKind::StaleIdentity);
    assert!(!error.may_have_changed);
    let error = store.mark_remove(&old.key).unwrap_err();
    assert_eq!(error.kind, ErrorKind::StaleIdentity);
    assert!(!error.may_have_changed);
    assert_eq!(common::protected_tree(fixture.path(), &[]), before);
}

#[test]
fn directory_and_root_replacements_invalidate_saved_keys() {
    use skyward_root_modules::ErrorKind;
    let fixture = tempdir().unwrap();
    let root = fixture.path().join("modules");
    std::fs::create_dir(&root).unwrap();
    let alpha = installed(&root, "alpha", b"id=alpha\n");
    std::fs::write(fixture.path().join("outside"), b"untouched sentinel").unwrap();
    let store = RootModules::at(&root);
    let old_directory_key = store.scan().unwrap().modules.remove(0).key;
    std::fs::rename(&alpha, fixture.path().join("alpha-old")).unwrap();
    installed(&root, "alpha", b"id=alpha\n");
    let before = common::protected_tree(fixture.path(), &[]);
    assert_eq!(store.set_enabled(&old_directory_key, false).unwrap_err().kind, ErrorKind::StaleIdentity);
    assert_eq!(common::protected_tree(fixture.path(), &[]), before);

    let old_root_key = store.scan().unwrap().modules.remove(0).key;
    std::fs::rename(&root, fixture.path().join("modules-old")).unwrap();
    std::fs::create_dir(&root).unwrap();
    installed(&root, "alpha", b"id=alpha\n");
    let before = common::protected_tree(fixture.path(), &[]);
    assert_eq!(store.mark_remove(&old_root_key).unwrap_err().kind, ErrorKind::StaleIdentity);
    assert_eq!(common::protected_tree(fixture.path(), &[]), before);
    let fresh = store.scan().unwrap().modules.remove(0);
    assert!(store.mark_remove(&fresh.key).unwrap().flags.pending_remove);
}

#[test]
fn root_module_property_and_marker_symlinks_are_not_followed() {
    use skyward_root_modules::ErrorKind;
    use std::os::unix::fs::symlink;
    let fixture = tempdir().unwrap();
    let root = fixture.path().join("modules");
    std::fs::create_dir(&root).unwrap();
    let external = fixture.path().join("external");
    std::fs::write(&external, b"external sentinel").unwrap();
    let alpha = installed(&root, "alpha", b"id=alpha\n");
    std::fs::remove_file(alpha.join("module.prop")).unwrap();
    symlink(&external, root.join("linked-module")).unwrap();
    symlink(&external, alpha.join("module.prop")).unwrap();
    let snapshot = RootModules::at(&root).scan().unwrap();
    assert_eq!(snapshot.modules.len(), 0);
    assert_eq!(snapshot.issues.len(), 2);
    assert!(snapshot.issues.iter().any(|issue| issue.entry == "linked-module" && issue.error.kind == ErrorKind::Symlink));
    assert!(snapshot.issues.iter().any(|issue| issue.entry == "alpha" && issue.error.kind == ErrorKind::Symlink));
    assert_eq!(std::fs::read(&external).unwrap(), b"external sentinel");

    std::fs::remove_file(alpha.join("module.prop")).unwrap();
    std::fs::write(alpha.join("module.prop"), b"id=alpha\n").unwrap();
    let current = RootModules::at(&root).scan().unwrap().modules.remove(0);
    symlink(&external, alpha.join("disable")).unwrap();
    let before = common::protected_tree(fixture.path(), &[]);
    let error = RootModules::at(&root).set_enabled(&current.key, false).unwrap_err();
    assert_eq!(error.kind, ErrorKind::StaleIdentity);
    assert!(!error.may_have_changed);
    assert_eq!(common::protected_tree(fixture.path(), &[]), before);

    let link_root = fixture.path().join("root-link");
    symlink(&root, &link_root).unwrap();
    assert_eq!(RootModules::at(link_root).scan().unwrap_err().kind, ErrorKind::Symlink);
}

#[test]
fn unsafe_marker_types_and_multiple_hardlinks_are_never_treated_as_flags() {
    use skyward_root_modules::ErrorKind;
    use std::os::unix::fs::PermissionsExt;
    let root = tempdir().unwrap();
    let alpha = installed(root.path(), "alpha", b"id=alpha\n");
    let sentinel = root.path().join("sentinel");
    std::fs::write(&sentinel, b"linked sentinel").unwrap();
    std::fs::hard_link(&sentinel, alpha.join("disable")).unwrap();
    std::fs::set_permissions(&sentinel, std::fs::Permissions::from_mode(0o640)).unwrap();
    let before = common::protected_tree(root.path(), &[]);
    let snapshot = RootModules::at(root.path()).scan().unwrap();
    assert!(snapshot.modules.is_empty());
    assert_eq!(snapshot.issues.len(), 1);
    assert_eq!(snapshot.issues[0].error.kind, ErrorKind::UnsafeMarker);
    assert_eq!(common::protected_tree(root.path(), &[]), before);
}
