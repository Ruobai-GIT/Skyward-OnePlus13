use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::process::Command;

#[derive(Debug, PartialEq, Eq)]
pub struct Entry {
    mode: u32,
    uid: u32,
    gid: u32,
    sha256_or_link: String,
    bytes: Vec<u8>,
}

/// An independent filesystem inventory: includes paths, content SHA256,
/// full bytes, modes and ownership, omitting only explicitly targeted markers.
/// Directory mtime/ctime are intentionally absent: marker operations change them.
pub fn protected_tree(root: &Path, excluded: &[&str]) -> BTreeMap<String, Entry> {
    fn walk(base: &Path, relative: &Path, excluded: &[&str], out: &mut BTreeMap<String, Entry>) {
        for child in fs::read_dir(base.join(relative)).unwrap() {
            let child = child.unwrap();
            let path = relative.join(child.file_name());
            let name = path.to_str().unwrap().to_owned();
            if excluded.contains(&name.as_str()) { continue; }
            let absolute = base.join(&path);
            let metadata = fs::symlink_metadata(&absolute).unwrap();
            let (bytes, digest) = if metadata.is_file() {
                let output = Command::new("sha256sum").arg("--").arg(&absolute).output().unwrap();
                assert!(output.status.success(), "sha256sum failed: {output:?}");
                (fs::read(&absolute).unwrap(), String::from_utf8(output.stdout).unwrap()[..64].into())
            } else if metadata.is_symlink() {
                (vec![], fs::read_link(&absolute).unwrap().to_string_lossy().into_owned())
            } else { (vec![], String::new()) };
            out.insert(name, Entry { mode: metadata.mode(), uid: metadata.uid(), gid: metadata.gid(), sha256_or_link: digest, bytes });
            if metadata.is_dir() { walk(base, &path, excluded, out); }
        }
    }
    let mut result = BTreeMap::new();
    walk(root, Path::new(""), excluded, &mut result);
    result
}
