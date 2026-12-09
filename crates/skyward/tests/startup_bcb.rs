//! Recovery starts reading the real boot request while Android is creating its device links.

use skyward_sys::bcb;
use std::io::ErrorKind;
use std::os::unix::fs::symlink;
use std::time::Duration;

#[test]
fn recovery_reads_the_boot_request_after_the_misc_link_appears() {
    let dir = tempfile::tempdir().unwrap();
    let misc = dir.path().join("misc");
    let backing = dir.path().join("backing");
    let mut raw = [0; 2048];
    raw[..13].copy_from_slice(b"boot-recovery");
    std::fs::write(&backing, raw).unwrap();

    let before = bcb::read(&misc).unwrap_err();
    assert_eq!(before.downcast_ref::<std::io::Error>().unwrap().kind(), ErrorKind::NotFound);

    let message = std::thread::scope(|scope| {
        scope.spawn(|| {
            std::thread::sleep(Duration::from_millis(150));
            symlink(&backing, &misc).unwrap();
        });
        bcb::read_when_available(&misc)
    })
    .unwrap();

    assert_eq!(message.command, "boot-recovery");
    assert!(message.args.is_empty());
    assert_eq!(message.request().work, bcb::Work::Menu);
    assert_eq!(std::fs::read(&backing).unwrap(), raw);
}
