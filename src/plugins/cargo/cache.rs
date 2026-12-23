//! Select reusable Cargo outputs using package sources and fingerprint dependencies.
use crate::storage::{collect, relative, validate_paths};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

pub(super) mod record;
mod sources;

const MAX_RETAINED_GENERATIONS: usize = 2;

#[derive(Default)]
struct Unit {
    package: Option<String>,
    files: BTreeSet<PathBuf>,
    values: BTreeSet<u64>,
    dependencies: BTreeSet<u64>,
    sources: BTreeSet<PathBuf>,
    dep_info: Vec<String>,
    features: BTreeSet<String>,
    stems: BTreeSet<String>,
    newest_mtime: Option<std::time::SystemTime>,
    fingerprint: bool,
}

#[derive(Deserialize)]
struct Fingerprint {
    deps: Vec<(u64, String, bool, u64)>,
    features: Option<String>,
}

fn artifact_hash(name: &str) -> Option<&str> {
    let (_, hash) = name.split('.').next()?.rsplit_once('-')?;
    (hash.len() == 16 && hash.bytes().all(|byte| byte.is_ascii_hexdigit())).then_some(hash)
}

fn fingerprint_value(value: &str) -> Option<u64> {
    let value = value.trim();
    if value.len() != 16 {
        return None;
    }
    u64::from_str_radix(value, 16).ok().map(u64::swap_bytes)
}

fn source_path(workspace: &Path, dep_info: &str) -> Option<PathBuf> {
    let (_, dependencies) = dep_info.lines().next()?.split_once(": ")?;
    let mut source = String::new();
    let mut characters = dependencies.trim_start().chars().peekable();
    while let Some(character) = characters.next() {
        match character {
            '\\' if characters.next_if_eq(&' ').is_some() => source.push(' '),
            ' ' => break,
            _ => source.push(character),
        }
    }
    if source.is_empty() {
        return None;
    }
    let path = workspace.join(source);
    Some(path.canonicalize().unwrap_or(path))
}

/// Cargo uses both `.fingerprint/package-hash` and `build/package/hash/fingerprint`.
fn fingerprint_location(path: &Path) -> Option<(PathBuf, String, String)> {
    let directory = path.parent()?;
    if directory.file_name()? == "fingerprint" {
        let unit = directory.parent()?;
        let package = unit.parent()?;
        let build = package.parent()?;
        if build.file_name()? != "build" {
            return None;
        }
        let hash = unit.file_name()?.to_str()?;
        if hash.len() != 16 || !hash.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return None;
        }
        return Some((
            build.parent()?.to_owned(),
            package.file_name()?.to_str()?.to_owned(),
            hash.to_owned(),
        ));
    }
    let fingerprints = directory.parent()?;
    if fingerprints.file_name()? != ".fingerprint" {
        return None;
    }
    let (package, hash) = directory.file_name()?.to_str()?.rsplit_once('-')?;
    if hash.len() != 16 || !hash.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    Some((
        fingerprints.parent()?.to_owned(),
        package.to_owned(),
        hash.to_owned(),
    ))
}

/// Identify one Cargo unit in a declared profile, including nested debug bundles.
fn unit_id(path: &Path, profiles: &BTreeSet<PathBuf>) -> Option<(PathBuf, String)> {
    for profile in profiles {
        let relative = path.strip_prefix(profile).ok();
        let Some(mut components) = relative.map(Path::components) else {
            continue;
        };
        let category = components.next()?.as_os_str();
        if ![".fingerprint", "deps", "examples", "build"]
            .iter()
            .any(|name| category == *name)
        {
            continue;
        }
        let name = components.next()?.as_os_str().to_str()?;
        if let Some(hash) = artifact_hash(name) {
            return Some((profile.clone(), hash.to_owned()));
        }
        if category == "build" {
            let hash = components.next()?.as_os_str().to_str()?;
            if hash.len() == 16 && hash.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                return Some((profile.clone(), hash.to_owned()));
            }
        }
    }
    None
}

fn lock_profiles(
    root: &Path,
    profiles: &BTreeSet<PathBuf>,
    files: &mut BTreeSet<PathBuf>,
) -> Result<Vec<fs::File>> {
    let mut locks = Vec::new();
    for profile in profiles {
        for name in [".cargo-lock", ".cargo-build-lock", ".cargo-artifact-lock"] {
            let path = root.join(profile).join(name);
            match fs::OpenOptions::new().read(true).write(true).open(&path) {
                Ok(file) => {
                    file.try_lock()
                        .with_context(|| format!("Cargo profile is busy: {}", profile.display()))?;
                    locks.push(file);
                    // Locked coordination files are transient and cannot be read on Windows.
                    files.remove(&profile.join(name));
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
                Err(error) => return Err(error.into()),
            }
        }
    }
    Ok(locks)
}

pub(super) fn select(
    root: &Path,
    files: &mut BTreeSet<PathBuf>,
    paths: &[PathBuf],
    manifests: &[PathBuf],
) -> Result<Vec<fs::File>> {
    let sources = sources::Sources::load(root, manifests)?;
    let records = record::load(root, paths).unwrap_or_else(|error| {
        eprintln!("compiler provenance unavailable: {error}");
        BTreeMap::new()
    });
    for path in paths {
        files.remove(&path.join(record::LOCK));
    }
    let mut profiles = BTreeSet::new();
    for path in files.iter() {
        if let Some((profile, _, _)) = fingerprint_location(path) {
            profiles.insert(profile);
        }
    }
    let locks = lock_profiles(root, &profiles, files)?;
    let mut units = BTreeMap::<(PathBuf, String), Unit>::new();
    for path in files.iter() {
        let Some(id) = unit_id(path, &profiles) else {
            continue;
        };
        let unit = units.entry(id).or_default();
        unit.files.insert(path.clone());
        if path
            .extension()
            .is_some_and(|extension| extension == "json")
            && let Some((_, package, _)) = fingerprint_location(path)
        {
            if let Some(stem) = path.file_stem().and_then(|stem| stem.to_str()) {
                unit.stems.insert(stem.to_owned());
            }
            if let Ok(metadata) = fs::metadata(root.join(path))
                && let Ok(modified) = metadata.modified()
            {
                unit.newest_mtime = Some(match unit.newest_mtime {
                    Some(existing) => existing.max(modified),
                    None => modified,
                });
            }
            let fingerprint: Fingerprint =
                serde_json::from_reader(fs::File::open(root.join(path))?)
                    .with_context(|| format!("invalid Cargo fingerprint: {}", path.display()))?;
            unit.fingerprint = true;
            unit.package = Some(package);
            unit.dependencies
                .extend(fingerprint.deps.into_iter().map(|dependency| dependency.3));
            if let Some(features) = fingerprint.features.filter(|features| !features.is_empty()) {
                unit.features
                    .extend(serde_json::from_str::<Vec<String>>(&features)?);
            }
            let value = fs::read_to_string(root.join(path.with_extension("")))?;
            if let Some(value) = fingerprint_value(&value) {
                unit.values.insert(value);
            }
        } else if path.extension().is_some_and(|extension| extension == "d") {
            unit.dep_info.push(fs::read_to_string(root.join(path))?);
        }
    }
    for unit in units.values_mut() {
        for dep_info in &unit.dep_info {
            for workspace in sources.roots_for(unit.package.as_deref()) {
                if let Some(source) = source_path(workspace, dep_info) {
                    unit.sources.insert(source);
                }
            }
        }
    }
    let mut obsolete = BTreeSet::new();
    let mut obsolete_versions = BTreeSet::new();
    let mut protected = BTreeSet::new();
    let mut protected_values = BTreeSet::new();
    for (id, unit) in &units {
        let mut statuses = unit
            .sources
            .iter()
            .map(|source| match &unit.package {
                Some(package) => sources.current(source, package, &unit.features),
                None => Ok(None),
            })
            .collect::<Result<Vec<_>>>()?;
        let recorded = records
            .get(&id.0.join(&id.1))
            .filter(|record| record.fingerprints == unit.values);
        let provenance =
            recorded.and_then(|record| sources.current_identity(&record.manifest, &record.package));
        if recorded.is_some() && provenance.is_none() {
            statuses.push(None);
        }
        if provenance == Some(false) {
            obsolete_versions.insert(id.clone());
        }
        if provenance == Some(false)
            || !unit.fingerprint
            || (!statuses.is_empty() && statuses.iter().all(|status| *status == Some(false)))
        {
            obsolete.insert(id.clone());
        }
        if provenance != Some(false) && unit.fingerprint && statuses.iter().any(Option::is_none) {
            protected.insert(id.clone());
            protected_values.extend(unit.values.iter().chain(&unit.dependencies).copied());
        }
    }
    loop {
        let before = protected_values.len();
        for (id, unit) in &units {
            if !obsolete_versions.contains(id) && !unit.values.is_disjoint(&protected_values) {
                protected.insert(id.clone());
                protected_values.extend(unit.dependencies.iter().copied());
            }
        }
        if protected_values.len() == before {
            break;
        }
    }
    obsolete.retain(|id| obsolete_versions.contains(id) || !protected.contains(id));
    let mut generations = BTreeMap::new();
    for (id, unit) in &units {
        if !obsolete.contains(id)
            && unit.fingerprint
            && let Some(package) = &unit.package
            && !unit.stems.is_empty()
        {
            generations
                .entry((
                    id.0.clone(),
                    package.clone(),
                    unit.stems.clone(),
                    unit.features.clone(),
                ))
                .or_insert_with(Vec::new)
                .push(id.clone());
        }
    }
    let mut candidates = BTreeSet::new();
    for members in generations.values_mut() {
        if members.len() > MAX_RETAINED_GENERATIONS {
            members.sort_by(|a, b| {
                let unit_a = &units[a];
                let unit_b = &units[b];
                unit_b
                    .newest_mtime
                    .cmp(&unit_a.newest_mtime)
                    .then_with(|| b.1.cmp(&a.1))
            });
            candidates.extend(members[MAX_RETAINED_GENERATIONS..].iter().cloned());
        }
    }
    if !candidates.is_empty() {
        let mut needed_values = BTreeSet::new();
        for (id, unit) in &units {
            if !obsolete.contains(id) && !candidates.contains(id) {
                needed_values.extend(unit.dependencies.iter().copied());
            }
        }
        loop {
            let before = needed_values.len();
            for (id, unit) in &units {
                if !obsolete.contains(id) && !unit.values.is_disjoint(&needed_values) {
                    needed_values.extend(unit.dependencies.iter().copied());
                }
            }
            if needed_values.len() == before {
                break;
            }
        }
        for id in &candidates {
            if units[id].values.is_disjoint(&needed_values) {
                obsolete.insert(id.clone());
            }
        }
    }
    loop {
        let live_values = units
            .iter()
            .filter(|(id, _)| !obsolete.contains(*id))
            .flat_map(|(_, unit)| unit.values.iter().copied())
            .collect::<BTreeSet<_>>();
        let dead_values = units
            .iter()
            .filter(|(id, _)| obsolete.contains(*id))
            .flat_map(|(_, unit)| unit.values.iter().copied())
            .filter(|value| !live_values.contains(value))
            .collect::<BTreeSet<_>>();
        let newly_obsolete = units
            .iter()
            .filter_map(|(id, unit)| {
                (!obsolete.contains(id) && !unit.dependencies.is_disjoint(&dead_values))
                    .then_some(id.clone())
            })
            .collect::<Vec<_>>();
        if newly_obsolete.is_empty() {
            break;
        }
        obsolete.extend(newly_obsolete);
    }
    let excluded = obsolete
        .iter()
        .flat_map(|id| units[id].files.iter().cloned())
        .collect::<BTreeSet<_>>();
    let mut obsolete_ids = excluded
        .iter()
        .map(|path| file_id::get_file_id(root.join(path)))
        .collect::<std::io::Result<std::collections::HashSet<_>>>()?;
    for (id, unit) in &units {
        if !obsolete.contains(id) {
            for path in &unit.files {
                obsolete_ids.remove(&file_id::get_file_id(root.join(path))?);
            }
        }
    }
    let aliases = files
        .iter()
        .map(|path| {
            file_id::get_file_id(root.join(path))
                .map(|id| (path.clone(), obsolete_ids.contains(&id)))
        })
        .collect::<std::io::Result<BTreeMap<_, _>>>()?;
    let before = files.len();
    files.retain(|path| {
        !excluded.contains(path)
            && !aliases[path]
            && !profiles
                .iter()
                .any(|profile| path.starts_with(profile.join("incremental")))
    });
    eprintln!(
        "storage compiler snapshot: excluded {} files from {} obsolete units and incremental sessions",
        before - files.len(),
        obsolete.len()
    );
    Ok(locks)
}

/// Cargo owns option interpretation and all build-system coordination.
pub(super) struct Policy {
    manifests: Vec<PathBuf>,
}

#[derive(Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
struct Options {
    #[serde(alias = "manifest-path")]
    manifest_paths: Vec<PathBuf>,
}

impl Policy {
    pub(super) fn from_options(options: &toml::Table) -> Result<Self> {
        let options: Options = toml::Value::Table(options.clone())
            .try_into()
            .context("invalid Cargo snapshot options")?;
        ensure!(
            options
                .manifest_paths
                .iter()
                .all(|path| !path.as_os_str().is_empty()),
            "Cargo manifest-path must not be empty"
        );
        Ok(Self {
            manifests: options.manifest_paths,
        })
    }
}

struct Selection {
    root: PathBuf,
    paths: Vec<PathBuf>,
    manifests: Vec<PathBuf>,
    _cache_locks: Vec<fs::File>,
    profile_locks: Vec<fs::File>,
}

impl crate::snapshot::SnapshotPolicy for Policy {
    fn prepare(
        &self,
        root: &Path,
        paths: &[PathBuf],
    ) -> Result<Box<dyn crate::snapshot::SnapshotSelection>> {
        validate_paths(paths)?;
        for path in paths {
            ensure!(root.join(path).exists(), "storage input does not exist");
        }
        let locks = record::lock(root, paths)?;
        Ok(Box::new(Selection {
            root: root.to_owned(),
            paths: paths.to_vec(),
            manifests: self.manifests.clone(),
            _cache_locks: locks,
            profile_locks: Vec::new(),
        }))
    }
}

impl crate::snapshot::SnapshotSelection for Selection {
    fn select(&mut self, candidates: &BTreeSet<PathBuf>) -> Result<crate::snapshot::SnapshotPlan> {
        let mut files = candidates.clone();
        self.profile_locks = select(&self.root, &mut files, &self.paths, &self.manifests)?;
        Ok(crate::snapshot::SnapshotPlan {
            files,
            include_empty_directories: false,
        })
    }
}

/// Source contents deliberately do not enter compiler compatibility. Cargo's
/// fingerprints own source freshness, including manifests and dependency locks.
pub(in crate::plugins::cargo) fn compatibility_key(
    root: &Path,
    scope: &str,
    packages: &[String],
) -> Result<String> {
    ensure!(
        !scope.is_empty() && !scope.contains(['\n', '\r']),
        "invalid Cargo cache scope"
    );
    let output = std::process::Command::new("rustc")
        .args(["--version", "--verbose"])
        .output()?;
    ensure!(output.status.success(), "rustc version probe failed");
    let flags = std::env::vars()
        .filter(|(name, _)| {
            matches!(
                name.as_str(),
                "RUSTFLAGS"
                    | "RUSTDOCFLAGS"
                    | "CARGO_ENCODED_RUSTFLAGS"
                    | "CARGO_BUILD_TARGET"
                    | "CC"
                    | "CXX"
                    | "CFLAGS"
                    | "CXXFLAGS"
                    | "RUSTC"
                    | "RUSTC_WRAPPER"
                    | "RUSTC_WORKSPACE_WRAPPER"
            ) || name.starts_with("CARGO_PROFILE_")
                || name.starts_with("CARGO_TARGET_")
        })
        .collect::<BTreeMap<_, _>>();
    let identity = serde_json::to_vec(&(
        std::env::consts::OS,
        std::env::consts::ARCH,
        root,
        scope,
        packages,
        output.stdout,
        flags,
    ))?;
    Ok(format!("cargo/{:x}", Sha256::digest(identity)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, SystemTime};

    fn set_mtime(path: &Path, time: SystemTime) {
        fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .unwrap()
            .set_times(fs::FileTimes::new().set_modified(time))
            .unwrap();
    }

    #[test]
    fn select_prunes_older_generations_preserving_newest_two_and_keeps_distinct_targets() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let target = root.join("target");

        let mut files = BTreeSet::new();

        // Package A: lib target has 3 generations across history (h1, h2, h3).
        let now = SystemTime::now();
        let t1 = now - Duration::from_secs(300);
        let t2 = now - Duration::from_secs(200);
        let t3 = now - Duration::from_secs(100);

        let fp1_dir = target.join("debug/.fingerprint/pkg_a-1111111111111111");
        fs::create_dir_all(&fp1_dir).unwrap();
        let fp1_json = fp1_dir.join("lib-pkg_a.json");
        let fp1_bin = fp1_dir.join("lib-pkg_a");
        fs::write(&fp1_json, r#"{"deps":[],"features":""}"#).unwrap();
        fs::write(&fp1_bin, "1111111111111111").unwrap();
        set_mtime(&fp1_json, t1);
        let rlib1 = target.join("debug/deps/libpkg_a-1111111111111111.rlib");
        fs::create_dir_all(rlib1.parent().unwrap()).unwrap();
        fs::write(&rlib1, "rlib1").unwrap();

        let fp2_dir = target.join("debug/build/pkg_a/2222222222222222/fingerprint");
        fs::create_dir_all(&fp2_dir).unwrap();
        let fp2_json = fp2_dir.join("lib-pkg_a.json");
        let fp2_bin = fp2_dir.join("lib-pkg_a");
        fs::write(&fp2_json, r#"{"deps":[],"features":""}"#).unwrap();
        fs::write(&fp2_bin, "2222222222222222").unwrap();
        set_mtime(&fp2_json, t2);
        let rlib2 = target.join("debug/deps/libpkg_a-2222222222222222.rlib");
        fs::write(&rlib2, "rlib2").unwrap();

        let fp3_dir = target.join("debug/build/pkg_a/3333333333333333/fingerprint");
        fs::create_dir_all(&fp3_dir).unwrap();
        let fp3_json = fp3_dir.join("lib-pkg_a.json");
        let fp3_bin = fp3_dir.join("lib-pkg_a");
        fs::write(&fp3_json, r#"{"deps":[],"features":""}"#).unwrap();
        fs::write(&fp3_bin, "3333333333333333").unwrap();
        set_mtime(&fp3_json, t3);
        let rlib3 = target.join("debug/deps/libpkg_a-3333333333333333.rlib");
        fs::write(&rlib3, "rlib3").unwrap();

        let fp4_dir = target.join("debug/build/pkg_a/4444444444444444/fingerprint");
        fs::create_dir_all(&fp4_dir).unwrap();
        let fp4_json = fp4_dir.join("bin-pkg_a.json");
        let fp4_bin = fp4_dir.join("bin-pkg_a");
        fs::write(&fp4_json, r#"{"deps":[],"features":""}"#).unwrap();
        fs::write(&fp4_bin, "4444444444444444").unwrap();
        set_mtime(&fp4_json, t1);
        let bin4 = target.join("debug/pkg_a-4444444444444444");
        fs::write(&bin4, "bin4").unwrap();

        let src_file = root.join("src/lib.rs");
        fs::create_dir_all(src_file.parent().unwrap()).unwrap();
        fs::write(&src_file, "pub fn a() {}\n").unwrap();
        let manifest = root.join("Cargo.toml");
        fs::write(
            &manifest,
            "[package]\nname = 'pkg_a'\nversion = '0.1.0'\nedition = '2024'\n",
        )
        .unwrap();

        for (hash, rlib) in [
            ("1111111111111111", &rlib1),
            ("2222222222222222", &rlib2),
            ("3333333333333333", &rlib3),
        ] {
            let d_file = target.join(format!("debug/deps/libpkg_a-{hash}.d"));
            fs::write(
                &d_file,
                format!("{}: {}\n", rlib.display(), src_file.display()),
            )
            .unwrap();
            files.insert(d_file.strip_prefix(root).unwrap().to_path_buf());
        }
        let d4_file = target.join("debug/deps/bin_pkg_a-4444444444444444.d");
        fs::write(
            &d4_file,
            format!("{}: {}\n", bin4.display(), src_file.display()),
        )
        .unwrap();
        files.insert(d4_file.strip_prefix(root).unwrap().to_path_buf());

        for path in [
            &fp1_json, &fp1_bin, &rlib1, &fp2_json, &fp2_bin, &rlib2, &fp3_json, &fp3_bin, &rlib3,
            &fp4_json, &fp4_bin, &bin4,
        ] {
            files.insert(path.strip_prefix(root).unwrap().to_path_buf());
        }

        let paths = vec![PathBuf::from("target")];
        let manifests = vec![manifest];

        let _locks = select(root, &mut files, &paths, &manifests).unwrap();

        // h1 (oldest generation) and its rlib1 should be excluded!
        assert!(!files.contains(fp1_json.strip_prefix(root).unwrap()));
        assert!(!files.contains(rlib1.strip_prefix(root).unwrap()));

        // h2 and h3 (newest 2 generations) must be retained!
        assert!(files.contains(fp2_json.strip_prefix(root).unwrap()));
        assert!(files.contains(rlib2.strip_prefix(root).unwrap()));
        assert!(files.contains(fp3_json.strip_prefix(root).unwrap()));
        assert!(files.contains(rlib3.strip_prefix(root).unwrap()));

        // h4 (bin target) must be retained even though its mtime was old!
        assert!(files.contains(fp4_json.strip_prefix(root).unwrap()));
        assert!(files.contains(bin4.strip_prefix(root).unwrap()));
    }

    #[test]
    fn select_preserves_dependency_generation_needed_by_downstream() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let target = root.join("target");

        let mut files = BTreeSet::new();

        let now = SystemTime::now();
        let t1 = now - Duration::from_secs(300);
        let t2 = now - Duration::from_secs(200);
        let t3 = now - Duration::from_secs(100);

        let src_dep = root.join("dep/src/lib.rs");
        fs::create_dir_all(src_dep.parent().unwrap()).unwrap();
        fs::write(&src_dep, "pub fn dep() {}\n").unwrap();
        let manifest_dep = root.join("dep/Cargo.toml");
        fs::write(
            &manifest_dep,
            "[package]\nname = 'dep'\nversion = '0.1.0'\nedition = '2024'\n",
        )
        .unwrap();

        let d1_dir = target.join("debug/build/dep/aaaaaaaaaaaaaaaa/fingerprint");
        fs::create_dir_all(&d1_dir).unwrap();
        let d1_json = d1_dir.join("lib-dep.json");
        let d1_bin = d1_dir.join("lib-dep");
        fs::write(&d1_json, r#"{"deps":[],"features":""}"#).unwrap();
        fs::write(&d1_bin, "1111111111111111").unwrap();
        let val1 = fingerprint_value("1111111111111111").unwrap();
        set_mtime(&d1_json, t1);

        let d2_dir = target.join("debug/build/dep/bbbbbbbbbbbbbbbb/fingerprint");
        fs::create_dir_all(&d2_dir).unwrap();
        let d2_json = d2_dir.join("lib-dep.json");
        let d2_bin = d2_dir.join("lib-dep");
        fs::write(&d2_json, r#"{"deps":[],"features":""}"#).unwrap();
        fs::write(&d2_bin, "2222222222222222").unwrap();
        set_mtime(&d2_json, t2);

        let d3_dir = target.join("debug/build/dep/cccccccccccccccc/fingerprint");
        fs::create_dir_all(&d3_dir).unwrap();
        let d3_json = d3_dir.join("lib-dep.json");
        let d3_bin = d3_dir.join("lib-dep");
        fs::write(&d3_json, r#"{"deps":[],"features":""}"#).unwrap();
        fs::write(&d3_bin, "3333333333333333").unwrap();
        set_mtime(&d3_json, t3);

        let src_app = root.join("app/src/main.rs");
        fs::create_dir_all(src_app.parent().unwrap()).unwrap();
        fs::write(&src_app, "fn main() {}\n").unwrap();
        let manifest_app = root.join("app/Cargo.toml");
        fs::write(
            &manifest_app,
            "[package]\nname = 'app'\nversion = '0.1.0'\nedition = '2024'\n",
        )
        .unwrap();

        let app_dir = target.join("debug/build/app/dddddddddddddddd/fingerprint");
        fs::create_dir_all(&app_dir).unwrap();
        let app_json = app_dir.join("bin-app.json");
        let app_bin = app_dir.join("bin-app");
        let deps_json =
            serde_json::to_string(&vec![(0_u64, "dep".to_string(), false, val1)]).unwrap();
        fs::write(
            &app_json,
            format!(r#"{{"deps":{},"features":""}}"#, deps_json),
        )
        .unwrap();
        fs::write(&app_bin, "4444444444444444").unwrap();
        set_mtime(&app_json, t3);

        fs::create_dir_all(target.join("debug/deps")).unwrap();
        for (p, hash, src) in [
            ("dep", "aaaaaaaaaaaaaaaa", &src_dep),
            ("dep", "bbbbbbbbbbbbbbbb", &src_dep),
            ("dep", "cccccccccccccccc", &src_dep),
            ("app", "dddddddddddddddd", &src_app),
        ] {
            let d_file = target.join(format!("debug/deps/{p}-{hash}.d"));
            fs::write(&d_file, format!("output: {}\n", src.display())).unwrap();
            files.insert(d_file.strip_prefix(root).unwrap().to_path_buf());
        }

        for path in [
            &d1_json, &d1_bin, &d2_json, &d2_bin, &d3_json, &d3_bin, &app_json, &app_bin,
        ] {
            files.insert(path.strip_prefix(root).unwrap().to_path_buf());
        }

        let paths = vec![PathBuf::from("target")];
        let manifests = vec![manifest_dep, manifest_app];

        let _locks = select(root, &mut files, &paths, &manifests).unwrap();

        // Even though d1 is older than d2 and d3 (total 3 generations of dep),
        // d1 is required by app's dependency on val1, so d1 must NOT be evicted!
        assert!(files.contains(d1_json.strip_prefix(root).unwrap()));
        assert!(files.contains(d2_json.strip_prefix(root).unwrap()));
        assert!(files.contains(d3_json.strip_prefix(root).unwrap()));
        assert!(files.contains(app_json.strip_prefix(root).unwrap()));
    }
}
