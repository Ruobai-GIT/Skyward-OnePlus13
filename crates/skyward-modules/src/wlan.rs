//! WLAN module dependency planning and loading, independent of the legacy loader.
//!
//! Module names are filename stems (without `.ko`). Roots are searched in
//! caller order; the first root containing a requested bare name owns it. A
//! module's dependency row is read from that owner's root `modules.dep`, and
//! dependencies are resolved the same way from their own row owner. Recursive
//! module files are indexed, but nested `modules.dep` files are not merged.
//! A basename duplicated within its selected owner is ambiguous unless a
//! dependency token names its exact root-relative path. Symlinks are ignored;
//! dependency paths must be safe relative `.ko` paths. Keep the roots and their
//! contents stable between planning and loading.

use anyhow::{Context, Result, anyhow, bail};
use std::collections::{BTreeMap, HashMap};
use std::fs::{self, OpenOptions};
use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Component, Path, PathBuf};

#[derive(Debug)]
struct Root {
    path: PathBuf,
    /// Root-relative slash-separated module path to canonical file path.
    by_path: BTreeMap<String, PathBuf>,
    /// File basename to root-relative module paths, sorted deterministically.
    by_name: BTreeMap<String, Vec<String>>,
}

#[derive(Debug)]
struct ModuleFile {
    root_index: usize,
    relative: String,
    path: PathBuf,
}

#[derive(Debug)]
struct DepRow {
    line: usize,
    dependencies: Vec<String>,
}

/// Plan WLAN module files in dependency order without loading anything.
///
/// Roots are searched in order for requested names and bare dependency names.
/// `modules.dep` paths are rooted at each owning root; nested module files are
/// supported, but nested dep files are not read. Missing dep rows/files,
/// duplicate owner basenames, malformed or unsafe dependency paths, and cycles
/// are reported as errors. The returned plan is deduplicated and dependencies
/// precede their consumers.
pub fn plan(dirs: &[PathBuf], names: &[String]) -> Result<Vec<PathBuf>> {
    let roots = roots(dirs)?;
    let mut dep_files = HashMap::<usize, BTreeMap<String, Vec<DepRow>>>::new();
    let mut states = HashMap::<PathBuf, VisitState>::new();
    let mut stack = Vec::<PathBuf>::new();
    let mut order = Vec::new();

    for name in names {
        validate_stem(name)?;
        let module = find_by_name(&roots, name)
            .with_context(|| format!("requested WLAN module {name}.ko"))?;
        visit(
            module,
            &roots,
            &mut dep_files,
            &mut states,
            &mut stack,
            &mut order,
        )?;
    }
    Ok(order)
}

/// Plan every requested WLAN module before handing any file to the kernel.
///
/// A planning failure occurs before the first call to `super::insmod`.
pub fn load(dirs: &[PathBuf], names: &[String]) -> Result<Vec<PathBuf>> {
    let planned = plan(dirs, names)?;
    validate_planned_files(dirs, &planned)?;
    for path in &planned {
        super::insmod(path, "").with_context(|| format!("load planned WLAN module {}", path.display()))?;
    }
    Ok(planned)
}

/// Recheck the complete plan's lexical containment and non-symlink file tree
/// before the first kernel operation, so a stale plan fails atomically.
fn validate_planned_files(dirs: &[PathBuf], planned: &[PathBuf]) -> Result<()> {
    let roots = dirs
        .iter()
        .map(|dir| fs::canonicalize(dir).with_context(|| format!("resolve WLAN module root {}", dir.display())))
        .collect::<Result<Vec<_>>>()?;
    for path in planned {
        let Some(root) = roots.iter().find(|root| path.starts_with(root)) else {
            bail!("planned WLAN module {} is outside all allowed roots", path.display());
        };
        let relative = path
            .strip_prefix(root)
            .with_context(|| format!("planned WLAN module {} escaped root {}", path.display(), root.display()))?;
        let mut current = root.clone();
        let components = relative.components().collect::<Vec<_>>();
        for (index, component) in components.iter().enumerate() {
            let Component::Normal(part) = component else {
                bail!("planned WLAN module {} has unsafe path components", path.display());
            };
            current.push(part);
            let metadata = fs::symlink_metadata(&current)
                .with_context(|| format!("revalidate planned WLAN path {}", current.display()))?;
            if metadata.file_type().is_symlink() {
                bail!("planned WLAN path {} contains a symlink", current.display());
            }
            let is_final = index + 1 == components.len();
            if (is_final && !metadata.is_file()) || (!is_final && !metadata.is_dir()) {
                bail!("planned WLAN path {} changed type", current.display());
            }
        }
        if components.is_empty() {
            bail!("planned WLAN module {} names its root directory", path.display());
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VisitState {
    Visiting,
    Done,
}

fn validate_stem(name: &str) -> Result<()> {
    let mut components = Path::new(name).components();
    match (components.next(), components.next()) {
        (Some(Component::Normal(_)), None)
            if name != "."
                && name != ".."
                && !name.contains('/')
                && !name.ends_with(".ko") =>
        {
            Ok(())
        }
        _ => bail!("invalid WLAN module name {name:?}: expected a filename stem without path components"),
    }
}

fn roots(dirs: &[PathBuf]) -> Result<Vec<Root>> {
    let mut canonical_roots = Vec::with_capacity(dirs.len());
    for dir in dirs {
        let path = fs::canonicalize(dir).with_context(|| format!("resolve WLAN module root {}", dir.display()))?;
        let metadata = fs::metadata(&path).with_context(|| format!("stat WLAN module root {}", path.display()))?;
        if !metadata.is_dir() {
            bail!("WLAN module root {} is not a directory", path.display());
        }
        if canonical_roots.iter().any(|prior: &PathBuf| prior == &path || path.starts_with(prior) || prior.starts_with(&path)) {
            bail!("overlapping WLAN module roots are ambiguous: {}", path.display());
        }
        canonical_roots.push(path);
    }

    canonical_roots
        .into_iter()
        .map(|path| {
            let mut root = Root {
                path,
                by_path: BTreeMap::new(),
                by_name: BTreeMap::new(),
            };
            let directory = root.path.clone();
            index_modules(&directory, &directory, &mut root)?;
            Ok(root)
        })
        .collect()
}

fn index_modules(root_path: &Path, directory: &Path, root: &mut Root) -> Result<()> {
    let mut entries = fs::read_dir(directory)
        .with_context(|| format!("read WLAN module directory {}", directory.display()))?
        .collect::<std::io::Result<Vec<_>>>()
        .with_context(|| format!("read entries in WLAN module directory {}", directory.display()))?;
    entries.sort_by_key(|entry| entry.file_name());

    for entry in entries {
        let file_type = entry
            .file_type()
            .with_context(|| format!("inspect WLAN module entry {}", entry.path().display()))?;
        if file_type.is_symlink() {
            continue;
        }
        let path = entry.path();
        if file_type.is_dir() {
            index_modules(root_path, &path, root)?;
            continue;
        }
        if !file_type.is_file() || path.extension().is_none_or(|extension| extension != "ko") {
            continue;
        }
        let relative_path = path
            .strip_prefix(root_path)
            .with_context(|| format!("module {} escaped its root", path.display()))?;
        let relative = relative_path
            .components()
            .map(|component| match component {
                Component::Normal(part) => part
                    .to_str()
                    .map(str::to_owned)
                    .ok_or_else(|| anyhow!("non-UTF-8 WLAN module path under {}", root_path.display())),
                _ => bail!("unsafe WLAN module path {}", relative_path.display()),
            })
            .collect::<Result<Vec<_>>>()?
            .join("/");
        let basename = path
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| anyhow!("non-UTF-8 WLAN module filename {}", path.display()))?
            .to_owned();
        root.by_path.insert(relative.clone(), path.clone());
        root.by_name.entry(basename).or_default().push(relative);
    }
    Ok(())
}

fn find_by_name(roots: &[Root], stem: &str) -> Result<ModuleFile> {
    let basename = format!("{stem}.ko");
    for (root_index, root) in roots.iter().enumerate() {
        if let Some(candidates) = root.by_name.get(&basename) {
            if candidates.len() != 1 {
                bail!(
                    "ambiguous WLAN module {basename} in owner root {}: {}",
                    root.path.display(),
                    candidates.join(", ")
                );
            }
            return module_at(root_index, &candidates[0], roots);
        }
    }
    bail!("WLAN module {basename} was not found in any allowed root {:?}", roots.iter().map(|root| &root.path).collect::<Vec<_>>())
}

fn find_dependency(roots: &[Root], token: &str, parent: &ModuleFile) -> Result<ModuleFile> {
    let owner = &roots[parent.root_index];
    let is_absolute = Path::new(token).is_absolute();
    let relative = if is_absolute {
        let absolute = Path::new(token);
        let candidates = roots
            .iter()
            .enumerate()
            .filter_map(|(index, root)| absolute.strip_prefix(&root.path).ok().map(|path| (index, path)))
            .collect::<Vec<_>>();
        if candidates.len() > 1 {
            bail!("absolute dependency {token:?} is within overlapping WLAN roots");
        }
        if let Some((root_index, relative_path)) = candidates.first() {
            let relative = safe_module_path(&relative_path.to_string_lossy()).with_context(|| {
                format!("unsafe dependency {token:?} for {} in {}/modules.dep", parent.relative, owner.path.display())
            })?;
            if roots[*root_index].by_path.contains_key(&relative) {
                return module_at(*root_index, &relative, roots);
            }
            bail!("dependency {token:?} is absent from its allowed root {}", roots[*root_index].path.display());
        }
        // Real modules.dep files often record the build-time absolute prefix;
        // it is only a basename hint, never an absolute path to open.
        safe_module_path(
            Path::new(token)
                .file_name()
                .and_then(|name| name.to_str())
                .ok_or_else(|| anyhow!("absolute dependency {token:?} has no valid module basename"))?,
        )?
    } else {
        safe_module_path(token).with_context(|| {
            format!("invalid dependency {token:?} for {} in {}/modules.dep", parent.relative, owner.path.display())
        })?
    };

    // Relative paths are first interpreted in the owner whose row declared
    // them. A same relative path in a different root is not a substitute for a
    // missing owner-local path; bare basenames follow root search order.
    if !is_absolute && relative.contains('/') {
        if owner.by_path.contains_key(&relative) {
            return module_at(parent.root_index, &relative, roots);
        }
        for (root_index, root) in roots.iter().enumerate() {
            if root_index != parent.root_index && root.by_path.contains_key(&relative) {
                return module_at(root_index, &relative, roots);
            }
        }
        bail!(
            "dependency {token:?} of {} is absent from all allowed roots; owner root is {}",
            parent.relative,
            owner.path.display()
        );
    }
    let basename = relative.rsplit('/').next().unwrap_or(&relative);
    let stem = basename.strip_suffix(".ko").unwrap_or(basename);
    find_by_name(roots, stem).with_context(|| {
        format!("dependency {token:?} of {} listed in {}/modules.dep", parent.relative, owner.path.display())
    })
}

fn module_at(root_index: usize, relative: &str, roots: &[Root]) -> Result<ModuleFile> {
    let root = &roots[root_index];
    let path = root
        .by_path
        .get(relative)
        .cloned()
        .ok_or_else(|| anyhow!("module path {relative} is absent from {}", root.path.display()))?;
    Ok(ModuleFile {
        root_index,
        relative: relative.to_owned(),
        path,
    })
}

fn safe_module_path(path: &str) -> Result<String> {
    if path.is_empty() || path.starts_with('/') || path.ends_with('/') {
        bail!("expected a safe relative module path");
    }
    let mut components = Vec::new();
    for component in Path::new(path).components() {
        match component {
            Component::Normal(part) => components.push(
                part.to_str()
                    .ok_or_else(|| anyhow!("module path is not UTF-8"))?
                    .to_owned(),
            ),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                bail!("parent or absolute path components are not allowed")
            }
        }
    }
    let normalized = components.join("/");
    if normalized.is_empty() || !normalized.ends_with(".ko") {
        bail!("expected a safe relative .ko path");
    }
    Ok(normalized)
}

fn dep_lhs_key(root: &Root, token: &str) -> Result<String> {
    let path = Path::new(token);
    if !path.is_absolute() {
        return safe_module_path(token);
    }
    if let Ok(relative) = path.strip_prefix(&root.path) {
        return safe_module_path(&relative.to_string_lossy());
    }
    let basename = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| anyhow!("modules.dep entry {token:?} has no valid module basename"))?;
    if let Some(candidates) = root.by_name.get(basename) {
        if candidates.len() == 1 {
            return Ok(candidates[0].clone());
        }
        bail!(
            "absolute modules.dep entry {token:?} is ambiguous in {}: {}",
            root.path.display(),
            candidates.join(", ")
        );
    }
    safe_module_path(basename)
}

fn dep_map(root: &Root) -> Result<BTreeMap<String, Vec<DepRow>>> {
    let path = root.path.join("modules.dep");
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&path)
        .with_context(|| format!("open WLAN dependency index {}", path.display()))?;
    let metadata = file
        .metadata()
        .with_context(|| format!("stat WLAN dependency index {}", path.display()))?;
    if !metadata.is_file() {
        bail!("WLAN dependency index {} is not a regular file", path.display());
    }
    let mut text = String::new();
    file.read_to_string(&mut text)
        .with_context(|| format!("read WLAN dependency index {}", path.display()))?;

    let mut result = BTreeMap::<String, Vec<DepRow>>::new();
    for (line_number, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Some((module, dependencies)) = line.split_once(':') else {
            continue;
        };
        let module = match dep_lhs_key(root, module.trim()) {
            Ok(module) => module,
            Err(_) => continue,
        };
        let dependencies = dependencies
            .split_whitespace()
            .map(str::to_owned)
            .collect::<Vec<_>>();
        // Keep repeated rows visible so a selected module can report the exact
        // ambiguous declaration instead of silently taking the last one.
        result.entry(module).or_default().push(DepRow {
            line: line_number + 1,
            dependencies,
        });
    }
    Ok(result)
}

fn visit(
    module: ModuleFile,
    roots: &[Root],
    dep_files: &mut HashMap<usize, BTreeMap<String, Vec<DepRow>>>,
    states: &mut HashMap<PathBuf, VisitState>,
    stack: &mut Vec<PathBuf>,
    order: &mut Vec<PathBuf>,
) -> Result<()> {
    match states.get(&module.path) {
        Some(VisitState::Done) => return Ok(()),
        Some(VisitState::Visiting) => {
            let start = stack.iter().position(|path| path == &module.path).unwrap_or(0);
            let cycle = stack[start..]
                .iter()
                .chain(std::iter::once(&module.path))
                .map(|path| path.file_name().unwrap_or_default().to_string_lossy())
                .collect::<Vec<_>>()
                .join(" -> ");
            bail!("WLAN module dependency cycle: {cycle}");
        }
        None => {}
    }

    states.insert(module.path.clone(), VisitState::Visiting);
    stack.push(module.path.clone());
    let root = &roots[module.root_index];
    if let std::collections::hash_map::Entry::Vacant(entry) = dep_files.entry(module.root_index) {
        entry.insert(dep_map(root)?);
    }
    let dep_path = root.path.join("modules.dep");
    let rows = dep_files
        .get(&module.root_index)
        .and_then(|rows| rows.get(&module.relative))
        .with_context(|| {
            format!(
                "{} is missing from {}/modules.dep",
                module.relative,
                root.path.display()
            )
        })?;
    if rows.len() != 1 {
        let line_numbers = rows
            .iter()
            .map(|row| row.line.to_string())
            .collect::<Vec<_>>()
            .join(", ");
        bail!(
            "duplicate WLAN dependency rows for {} in {} at lines {}",
            module.relative,
            dep_path.display(),
            line_numbers
        );
    }
    let line = rows[0].line;
    let dependencies = rows[0].dependencies.clone();
    for dependency in &dependencies {
        let child = find_dependency(roots, dependency, &module).with_context(|| {
            format!("dependency row {line} in {}", dep_path.display())
        })?;
        visit(child, roots, dep_files, states, stack, order)?;
    }

    stack.pop();
    states.insert(module.path.clone(), VisitState::Done);
    order.push(module.path);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    fn put(root: &Path, relative: &str, contents: &str) -> PathBuf {
        let path = root.join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, contents).unwrap();
        path
    }

    fn names(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
    }

    #[test]
    fn resolves_each_dependency_from_its_selected_owners_recursive_modules_dep() {
        let system = tempdir().unwrap();
        let vendor = tempdir().unwrap();
        let base = put(system.path(), "kernel/base.ko", "");
        let core = put(system.path(), "kernel/core.ko", "");
        let vendor_dep = put(vendor.path(), "kernel/vendor_dep.ko", "");
        let wlan = put(vendor.path(), "wlan.ko", "");
        let wlan_aux = put(vendor.path(), "wlan_aux.ko", "");
        put(system.path(), "modules.dep", "kernel/core.ko: kernel/base.ko\nkernel/base.ko:\n");
        put(
            vendor.path(),
            "modules.dep",
            "wlan.ko: kernel/vendor_dep.ko\nkernel/vendor_dep.ko: kernel/core.ko\nwlan_aux.ko: kernel/core.ko\n",
        );

        let actual = plan(
            &[system.path().to_path_buf(), vendor.path().to_path_buf()],
            &names(&["wlan", "wlan_aux", "wlan"]),
        )
        .unwrap();

        assert_eq!(actual, vec![base, core, vendor_dep, wlan, wlan_aux]);
    }

    #[test]
    fn first_directory_wins_for_requested_basenames_and_nested_paths_are_real_files() {
        let system = tempdir().unwrap();
        let vendor = tempdir().unwrap();
        let first = put(system.path(), "kernel/net/driver.ko", "");
        put(vendor.path(), "driver.ko", "");
        put(system.path(), "modules.dep", "kernel/net/driver.ko:\n");
        put(vendor.path(), "modules.dep", "driver.ko:\n");

        assert_eq!(
            plan(
                &[system.path().to_path_buf(), vendor.path().to_path_buf()],
                &names(&["driver"]),
            )
            .unwrap(),
            vec![first]
        );
    }

    #[test]
    fn a_nested_dependency_path_disambiguates_same_basename_within_its_owner() {
        let root = tempdir().unwrap();
        let selected = put(root.path(), "kernel/dep.ko", "");
        put(root.path(), "extras/dep.ko", "");
        put(root.path(), "consumer.ko", "");
        put(root.path(), "modules.dep", "consumer.ko: kernel/dep.ko\nkernel/dep.ko:\nextras/dep.ko:\n");

        assert_eq!(
            plan(&[root.path().to_path_buf()], &names(&["consumer"])).unwrap(),
            vec![selected, root.path().join("consumer.ko")]
        );
    }

    #[test]
    fn a_bare_name_with_multiple_files_in_its_first_owner_is_an_error() {
        let first = tempdir().unwrap();
        let second = tempdir().unwrap();
        put(first.path(), "a/driver.ko", "");
        put(first.path(), "b/driver.ko", "");
        put(second.path(), "driver.ko", "");
        put(first.path(), "modules.dep", "a/driver.ko:\nb/driver.ko:\n");
        put(second.path(), "modules.dep", "driver.ko:\n");

        let error = format!(
            "{:#}",
            plan(
                &[first.path().to_path_buf(), second.path().to_path_buf()],
                &names(&["driver"]),
            )
            .unwrap_err()
        );
        assert!(error.contains("ambiguous"), "{error}");
        assert!(error.contains("a/driver.ko") && error.contains("b/driver.ko"), "{error}");
    }

    #[test]
    fn cross_owner_dependency_cycles_are_reported() {
        let system = tempdir().unwrap();
        let vendor = tempdir().unwrap();
        put(system.path(), "system.ko", "");
        put(vendor.path(), "vendor.ko", "");
        put(system.path(), "modules.dep", "system.ko: vendor.ko\n");
        put(vendor.path(), "modules.dep", "vendor.ko: system.ko\n");

        let error = plan(
            &[system.path().to_path_buf(), vendor.path().to_path_buf()],
            &names(&["system"]),
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("cycle"), "{error}");
        assert!(error.contains("system.ko") && error.contains("vendor.ko"), "{error}");
    }

    #[test]
    fn missing_dependencies_name_the_module_dep_line_and_missing_file() {
        let root = tempdir().unwrap();
        put(root.path(), "wlan.ko", "");
        put(root.path(), "modules.dep", "wlan.ko: missing.ko\n");

        let error = format!("{:#}", plan(&[root.path().to_path_buf()], &names(&["wlan"])).unwrap_err());
        assert!(error.contains("missing.ko"), "{error}");
        assert!(error.contains("wlan.ko") && error.contains("modules.dep"), "{error}");
    }

    #[test]
    fn duplicate_dependency_rows_report_the_row_numbers() {
        let root = tempdir().unwrap();
        put(root.path(), "wlan.ko", "");
        put(root.path(), "modules.dep", "wlan.ko:\nwlan.ko:\n");

        let error = plan(&[root.path().to_path_buf()], &names(&["wlan"]))
            .unwrap_err()
            .to_string();
        assert!(error.contains("duplicate") && error.contains("lines 1, 2"), "{error}");
    }

    #[test]
    fn parent_components_in_modules_dep_are_rejected_without_path_escape() {
        let root = tempdir().unwrap();
        put(root.path(), "wlan.ko", "");
        put(root.path(), "modules.dep", "wlan.ko: ../outside.ko\n");

        let error = format!("{:#}", plan(&[root.path().to_path_buf()], &names(&["wlan"])).unwrap_err());
        assert!(error.contains("parent") || error.contains("safe relative"), "{error}");
    }

    #[test]
    fn legacy_single_directory_loader_interface_and_source_map_remain_distinct() {
        let root = tempdir().unwrap();
        let target = put(root.path(), "target.ko", "");
        let dependency = put(root.path(), "dependency.ko", "");
        put(root.path(), "modules.dep", "target.ko: dependency.ko\ndependency.ko:\n");

        let graph = crate::parse_dep(root.path()).unwrap();
        assert_eq!(
            graph.load_order(&names(&["target.ko"])),
            ["dependency.ko", "target.ko"]
        );
        assert_eq!(graph.resolve_path("target.ko"), Some(target));
        assert_eq!(graph.resolve_path("dependency.ko"), Some(dependency));
        assert_eq!(crate::source_dir("vendor_dlkm").unwrap(), PathBuf::from("/vendor_dlkm/lib/modules"));
    }

    #[test]
    fn load_fails_during_complete_planning_before_attempting_any_insmod() {
        let root = tempdir().unwrap();
        put(root.path(), "wlan.ko", "not a kernel module");
        put(root.path(), "modules.dep", "wlan.ko: absent.ko\n");

        let error = format!("{:#}", load(&[root.path().to_path_buf()], &names(&["wlan"])).unwrap_err());
        assert!(error.contains("absent.ko"), "{error}");
    }
}
