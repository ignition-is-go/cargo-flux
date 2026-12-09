use std::fs;
use std::process::Command;

fn flux(root: &std::path::Path, args: &[&str]) {
    let output = Command::new(env!("CARGO_BIN_EXE_cargo-flux"))
        .arg("--root")
        .arg(root)
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn artifact_cli_works_without_a_language_workspace() {
    let source = tempfile::tempdir().unwrap();
    let destination = tempfile::tempdir().unwrap();
    let objects = tempfile::tempdir().unwrap();
    let config = format!(
        "[cache]\ndirectory={:?}\n",
        objects.path().to_string_lossy()
    );
    fs::write(source.path().join("flux.toml"), &config).unwrap();
    fs::write(destination.path().join("flux.toml"), config).unwrap();
    fs::create_dir(source.path().join("dist")).unwrap();
    fs::write(source.path().join("dist/binary"), "compiled output").unwrap();
    flux(
        source.path(),
        &[
            "storage",
            "save",
            "--key",
            "artifacts/run-1/linux",
            "--path",
            "dist",
        ],
    );
    flux(
        destination.path(),
        &[
            "storage",
            "restore",
            "--key",
            "artifacts/run-1/linux",
            "--path",
            "dist",
            "--required",
        ],
    );
    assert_eq!(
        fs::read(destination.path().join("dist/binary")).unwrap(),
        b"compiled output"
    );
}

#[test]
#[ignore = "explicit local MinIO storage canary"]
fn native_s3_compressed_artifact_round_trip() {
    use sha2::{Digest, Sha256};
    let source = tempfile::tempdir().unwrap();
    let destination = tempfile::tempdir().unwrap();
    let prefix = format!(
        "storage-tests/{}-{}",
        std::process::id(),
        source.path().file_name().unwrap().to_string_lossy()
    );
    let config = format!(
        "[cache.s3]\nendpoint_env='FLUX_TEST_S3_ENDPOINT'\nbucket_env='FLUX_TEST_S3_BUCKET'\nprefix={prefix:?}\ntimeout_seconds=60\n"
    );
    fs::write(source.path().join("flux.toml"), &config).unwrap();
    fs::write(destination.path().join("flux.toml"), config).unwrap();
    fs::create_dir(source.path().join("dist")).unwrap();
    let mut bytes = Vec::with_capacity(10 * 1024 * 1024);
    for counter in 0_u64..(10 * 1024 * 1024 / 32) {
        bytes.extend(Sha256::digest(counter.to_le_bytes()));
    }
    fs::write(source.path().join("dist/binary"), &bytes).unwrap();
    flux(
        source.path(),
        &[
            "storage",
            "save",
            "--key",
            "artifacts/run-1/linux",
            "--path",
            "dist",
        ],
    );
    flux(
        destination.path(),
        &[
            "storage",
            "restore",
            "--key",
            "artifacts/run-1/linux",
            "--path",
            "dist",
            "--required",
        ],
    );
    assert_eq!(
        fs::read(destination.path().join("dist/binary")).unwrap(),
        bytes
    );
    eprintln!("Kept native compressed storage canary prefix: {prefix}");
}

#[test]
fn restored_cargo_intermediates_remain_subject_to_cargo_freshness_checks() {
    let repo = tempfile::tempdir().unwrap();
    let root = repo.path();
    fs::create_dir_all(root.join("app/src")).unwrap();
    fs::create_dir_all(root.join("shared/src")).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers=['app','shared']\nresolver='2'\n",
    )
    .unwrap();
    fs::write(root.join("flux.toml"), "").unwrap();
    fs::write(root.join("app/Cargo.toml"), "[package]\nname='flux-cache-app'\nversion='0.1.0'\nedition='2024'\n[dependencies]\nflux-cache-shared={path='../shared'}\n").unwrap();
    fs::write(
        root.join("shared/Cargo.toml"),
        "[package]\nname='flux-cache-shared'\nversion='0.1.0'\nedition='2024'\n",
    )
    .unwrap();
    fs::write(
        root.join("app/src/main.rs"),
        "fn main() { println!(\"{}\", flux_cache_shared::value()); }\n",
    )
    .unwrap();
    fs::write(
        root.join("shared/src/lib.rs"),
        "pub fn value() -> u32 { 1 }\n",
    )
    .unwrap();
    let cargo = |args: &[&str]| {
        let output = Command::new("cargo")
            .current_dir(root)
            .env("CARGO_TARGET_DIR", root.join("target"))
            .env("CARGO_TERM_COLOR", "never")
            .env_remove("RUSTC_WRAPPER")
            .env_remove("RUSTC_WORKSPACE_WRAPPER")
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        output
    };
    cargo(&["build", "--offline", "--verbose"]);
    flux(
        root,
        &[
            "storage",
            "save",
            "--key",
            "compatible-compiler",
            "--path",
            "target",
        ],
    );
    fs::remove_dir_all(root.join("target")).unwrap();
    flux(
        root,
        &[
            "storage",
            "restore",
            "--key",
            "compatible-compiler",
            "--path",
            "target",
            "--required",
        ],
    );
    let fresh = cargo(&["build", "--offline", "--verbose"]);
    let log = String::from_utf8_lossy(&fresh.stderr);
    assert!(log.contains("Fresh flux-cache-shared"), "{log}");
    assert!(log.contains("Fresh flux-cache-app"), "{log}");
    fs::write(
        root.join("shared/src/lib.rs"),
        "pub fn value() -> u32 { 2000 }\n",
    )
    .unwrap();
    let rebuilt = cargo(&["run", "--offline", "--quiet", "-p", "flux-cache-app"]);
    assert_eq!(String::from_utf8(rebuilt.stdout).unwrap().trim(), "2000");
}

#[test]
fn named_artifacts_restore_into_a_staging_directory() {
    let root = tempfile::tempdir().unwrap();
    fs::write(
        root.path().join("flux.toml"),
        "[artifacts]\nlinux=['dist']\n",
    )
    .unwrap();
    fs::create_dir(root.path().join("dist")).unwrap();
    fs::write(root.path().join("dist/binary"), "binary").unwrap();
    flux(
        root.path(),
        &[
            "storage",
            "save",
            "--key",
            "run/123/linux",
            "--artifact",
            "linux",
        ],
    );
    flux(
        root.path(),
        &[
            "storage",
            "restore",
            "--key",
            "run/123/linux",
            "--artifact",
            "linux",
            "--destination",
            "prebuilt",
            "--required",
        ],
    );
    assert_eq!(
        fs::read(root.path().join("prebuilt/dist/binary")).unwrap(),
        b"binary"
    );
}

#[test]
fn source_timestamp_restore_preserves_unchanged_sources_and_invalidates_older_changed_inputs() {
    use std::time::{Duration, SystemTime, UNIX_EPOCH};
    let root = tempfile::tempdir().unwrap();
    for args in [
        &["init", "--quiet"][..],
        &["config", "user.email", "test@example.com"],
        &["config", "user.name", "Test"],
    ] {
        assert!(
            Command::new("git")
                .current_dir(root.path())
                .args(args)
                .status()
                .unwrap()
                .success()
        );
    }
    fs::write(root.path().join("flux.toml"), "").unwrap();
    let unchanged = root.path().join("unchanged.rs");
    let changed = root.path().join("changed.rs");
    fs::write(&unchanged, "one").unwrap();
    fs::write(&changed, "two").unwrap();
    assert!(
        Command::new("git")
            .current_dir(root.path())
            .args(["add", "."])
            .status()
            .unwrap()
            .success()
    );
    let original = unchanged.metadata().unwrap().modified().unwrap();
    flux(root.path(), &["storage", "sources"]);
    let old = UNIX_EPOCH + Duration::from_secs(100);
    fs::OpenOptions::new()
        .write(true)
        .open(&unchanged)
        .unwrap()
        .set_times(fs::FileTimes::new().set_modified(old))
        .unwrap();
    fs::write(&changed, "different").unwrap();
    fs::OpenOptions::new()
        .write(true)
        .open(&changed)
        .unwrap()
        .set_times(fs::FileTimes::new().set_modified(old))
        .unwrap();
    let before = SystemTime::now();
    flux(root.path(), &["storage", "sources", "--restore"]);
    assert_eq!(unchanged.metadata().unwrap().modified().unwrap(), original);
    assert!(changed.metadata().unwrap().modified().unwrap() >= before);
}

#[test]
fn compiler_compatibility_ignores_source_changes_but_partitions_flags_and_purpose() {
    let root = tempfile::tempdir().unwrap();
    fs::write(root.path().join("flux.toml"), "").unwrap();
    let key = |scope: &str, flags: &str| {
        let output = Command::new(env!("CARGO_BIN_EXE_cargo-flux"))
            .arg("--root")
            .arg(root.path())
            .args(["storage", "cargo-key", "--scope", scope])
            .env("RUSTFLAGS", flags)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        output.stdout
    };
    let before = key("validation", "");
    fs::write(root.path().join("Cargo.lock"), "changed source identity").unwrap();
    assert_eq!(before, key("validation", ""));
    assert_ne!(before, key("release", ""));
    assert_ne!(before, key("validation", "-C opt-level=1"));
}

#[test]
fn generic_plugin_key_command_preserves_published_cargo_key() {
    let root = tempfile::tempdir().unwrap();
    fs::write(root.path().join("flux.toml"), "").unwrap();
    let key = |args: &[&str]| {
        let output = Command::new(env!("CARGO_BIN_EXE_cargo-flux"))
            .arg("--root")
            .arg(root.path())
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        output.stdout
    };
    assert_eq!(
        key(&["storage", "key", "--plugin", "cargo", "--scope", "fixture"]),
        key(&["storage", "cargo-key", "--scope", "fixture"]),
    );
}

#[test]
fn invalid_snapshot_provider_is_rejected_before_storage_changes() {
    let root = tempfile::tempdir().unwrap();
    fs::write(root.path().join("flux.toml"), "").unwrap();
    fs::create_dir(root.path().join("dist")).unwrap();
    fs::write(root.path().join("dist/input"), "retained").unwrap();
    for options in [
        vec!["--plugin", "missing"],
        vec!["--plugin", "npm"],
        vec!["--plugin-option", "manifest-path=Cargo.toml"],
        vec!["--plugin", "cargo", "--plugin-option", "unknown=value"],
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_cargo-flux"))
            .arg("--root")
            .arg(root.path())
            .args(["storage", "save", "--key", "invalid", "--path", "dist"])
            .args(options)
            .output()
            .unwrap();
        assert!(!output.status.success());
        assert!(!root.path().join(".flux/cache").exists());
        assert_eq!(
            fs::read(root.path().join("dist/input")).unwrap(),
            b"retained"
        );
    }
}

#[test]
fn named_snapshots_round_trip_without_a_language_workspace() {
    let source = tempfile::tempdir().unwrap();
    let destination = tempfile::tempdir().unwrap();
    let objects = tempfile::tempdir().unwrap();
    let store = format!(
        "[cache]\ndirectory={:?}\n",
        objects.path().to_string_lossy()
    );
    fs::write(
        source.path().join("flux.toml"),
        format!("{store}[snapshots.bundle]\npaths=['dist']\n"),
    )
    .unwrap();
    // Restore only consumes paths, even when a provider is unavailable and its
    // opaque options have structured types rather than CLI string values.
    fs::write(destination.path().join("flux.toml"), format!("{store}[snapshots.bundle]\npaths=['dist']\nplugin='unavailable'\n[snapshots.bundle.options]\nenabled=true\nsettings={{ count=2 }}\n")).unwrap();
    fs::create_dir_all(source.path().join("dist/empty")).unwrap();
    fs::write(source.path().join("dist/output"), "payload").unwrap();
    flux(
        source.path(),
        &["storage", "save", "--snapshot", "bundle", "--key", "bundle"],
    );
    flux(
        destination.path(),
        &[
            "storage",
            "restore",
            "--snapshot",
            "bundle",
            "--key",
            "bundle",
            "--required",
            "--destination",
            "prebuilt",
        ],
    );
    assert_eq!(
        fs::read(destination.path().join("prebuilt/dist/output")).unwrap(),
        b"payload"
    );
    assert!(destination.path().join("prebuilt/dist/empty").is_dir());
    assert!(source.path().join("dist/output").is_file());
}

#[test]
fn invalid_named_snapshot_contracts_preserve_inputs() {
    let root = tempfile::tempdir().unwrap();
    fs::create_dir(root.path().join("dist")).unwrap();
    fs::write(root.path().join("dist/input"), "retained").unwrap();
    for (config, message) in [
        (
            "[snapshots.bad]\npaths=[]\n",
            "declare at least one storage path",
        ),
        ("[snapshots.bad]\npaths=['../dist']\n", "without traversal"),
        (
            "[snapshots.bad]\npaths=['dist']\n[snapshots.bad.options]\nanything=true\n",
            "options require a plugin",
        ),
        (
            "[snapshots.bad]\npaths=['dist']\nplguin='cargo'\n",
            "unknown field",
        ),
        (
            "[snapshots.bad]\npaths=['dist']\nplugin='missing'\n",
            "unknown ecosystem plugin",
        ),
        (
            "[snapshots.bad]\npaths=['dist']\nplugin='cargo'\n[snapshots.bad.options]\nmanifest_paths=true\n",
            "invalid Cargo snapshot options",
        ),
        (
            "[snapshots.bad]\npaths=['dist']\nplugin='cargo'\n[snapshots.bad.options]\nmanifest_pahts=['Cargo.toml']\n",
            "invalid Cargo snapshot options",
        ),
        ("", "undefined snapshot contract"),
    ] {
        fs::write(root.path().join("flux.toml"), config).unwrap();
        let output = Command::new(env!("CARGO_BIN_EXE_cargo-flux"))
            .arg("--root")
            .arg(root.path())
            .args(["storage", "save", "--snapshot", "bad", "--key", "bad"])
            .output()
            .unwrap();
        assert!(!output.status.success(), "accepted {config}");
        assert!(
            String::from_utf8_lossy(&output.stderr).contains(message),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(!root.path().join(".flux/cache").exists());
        assert_eq!(
            fs::read(root.path().join("dist/input")).unwrap(),
            b"retained"
        );
    }
}

#[test]
fn named_snapshot_contracts_cannot_be_mixed_with_inline_flags() {
    let root = tempfile::tempdir().unwrap();
    fs::write(
        root.path().join("flux.toml"),
        "[snapshots.bundle]\npaths=['dist']\n",
    )
    .unwrap();
    for command in ["save", "restore"] {
        let flags = if command == "save" {
            vec![
                vec!["--path", "dist"],
                vec!["--artifact", "bundle"],
                vec!["--plugin", "cargo"],
                vec![
                    "--plugin",
                    "cargo",
                    "--plugin-option",
                    "manifest-path=Cargo.toml",
                ],
            ]
        } else {
            vec![vec!["--path", "dist"], vec!["--artifact", "bundle"]]
        };
        for flags in flags {
            let output = Command::new(env!("CARGO_BIN_EXE_cargo-flux"))
                .arg("--root")
                .arg(root.path())
                .args([
                    "storage",
                    command,
                    "--snapshot",
                    "bundle",
                    "--key",
                    "bundle",
                ])
                .args(flags)
                .output()
                .unwrap();
            assert!(!output.status.success());
            assert!(
                String::from_utf8_lossy(&output.stderr).contains("cannot be used with"),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(!root.path().join(".flux/cache").exists());
        }
    }
}

#[test]
fn nearest_snapshots_follow_git_trees_ancestors_and_lanes() {
    let root = tempfile::tempdir().unwrap();
    let objects = tempfile::tempdir().unwrap();
    let git = |args: &[&str]| {
        let output = Command::new("git")
            .current_dir(root.path())
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_owned()
    };
    let run = |args: &[&str]| {
        let output = Command::new(env!("CARGO_BIN_EXE_cargo-flux"))
            .arg("--root")
            .arg(root.path())
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).into_owned()
    };
    let commit = |source: &str| {
        fs::write(root.path().join("source.rs"), source).unwrap();
        git(&["add", "source.rs"]);
        git(&["commit", "--quiet", "-m", source]);
        git(&["rev-parse", "HEAD^{tree}"])
    };
    let build = |output: &str| {
        fs::create_dir_all(root.path().join("target")).unwrap();
        fs::write(root.path().join("target/output"), output).unwrap();
    };
    let built = || fs::read_to_string(root.path().join("target/output")).unwrap();
    let restore = |lane: &str| {
        fs::remove_dir_all(root.path().join("target")).ok();
        run(&[
            "storage",
            "restore",
            "--nearest",
            "p",
            "--lane",
            lane,
            "--path",
            "target",
        ])
    };
    let save = |lane: &str| {
        run(&[
            "storage",
            "save",
            "--nearest",
            "p",
            "--lane",
            lane,
            "--path",
            "target",
        ])
    };

    git(&["init", "--quiet", "--initial-branch", "dev"]);
    git(&["config", "user.email", "test@example.com"]);
    git(&["config", "user.name", "Test"]);
    fs::write(
        root.path().join("flux.toml"),
        format!(
            "[cache]\ndirectory={:?}\n",
            objects.path().to_string_lossy()
        ),
    )
    .unwrap();
    fs::write(
        root.path().join(".gitignore"),
        "target/\n.flux/\nflux.toml\n",
    )
    .unwrap();
    git(&["add", ".gitignore"]);

    // Cold: nothing to restore.
    let first = commit("one");
    assert!(restore("dev").contains("storage miss"));
    build("one");
    save("dev");

    // A child commit starts from its parent's snapshot, then saves its own.
    let second = commit("two");
    assert!(restore("dev").contains(&format!("storage hit: p/tree/{first}")));
    assert_eq!(built(), "one");
    build("two");
    assert!(!save("dev").contains("skipped"));

    // The same tree again restores exactly and does not upload it twice.
    assert!(restore("dev").contains(&format!("storage hit: p/tree/{second}")));
    assert!(save("dev").contains("storage skipped save"));

    // Building something new on that tree, such as another profile, saves it.
    assert!(restore("dev").contains(&format!("storage hit: p/tree/{second}")));
    fs::write(root.path().join("target/release-output"), "two").unwrap();
    assert!(!save("dev").contains("skipped"));
    assert!(restore("dev").contains(&format!("storage hit: p/tree/{second}")));
    assert!(root.path().join("target/release-output").is_file());

    // A branch off the first commit is not a descendant of the second, but
    // the lane pointer still offers the second ahead of the shared ancestor.
    git(&["switch", "--quiet", "--create", "feature", "HEAD~1"]);
    commit("three");
    assert!(restore("dev").contains(&format!("storage hit: p/tree/{second}")));
    assert_eq!(built(), "two");
    // Without a lane, the nearest ancestor wins.
    assert!(restore("other").contains(&format!("storage hit: p/tree/{first}")));

    // A squash merge carrying the same source as a saved tree hits it exactly.
    git(&["switch", "--quiet", "dev"]);
    git(&["reset", "--quiet", "--hard", "HEAD~1"]);
    let squashed = commit("two");
    assert_eq!(squashed, second);
    assert!(restore("dev").contains(&format!("storage hit: p/tree/{second}")));
    assert!(save("dev").contains("storage skipped save"));
}

fn flux_stderr(root: &std::path::Path, args: &[&str]) -> String {
    let output = Command::new(env!("CARGO_BIN_EXE_cargo-flux"))
        .arg("--root")
        .arg(root)
        .args(args)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(output.status.success(), "{stderr}");
    stderr
}

fn packs(objects: &std::path::Path) -> std::collections::BTreeSet<std::ffi::OsString> {
    match fs::read_dir(objects.join("cas/packs")) {
        Ok(entries) => entries.map(|entry| entry.unwrap().file_name()).collect(),
        Err(_) => Default::default(),
    }
}

fn tree(root: &std::path::Path) -> std::collections::BTreeMap<String, Vec<u8>> {
    let mut files = std::collections::BTreeMap::new();
    let mut pending = vec![root.to_owned()];
    while let Some(path) = pending.pop() {
        if path.is_dir() {
            files.insert(
                format!("{}/", path.strip_prefix(root).unwrap().display()),
                Vec::new(),
            );
            for entry in fs::read_dir(&path).unwrap() {
                pending.push(entry.unwrap().path());
            }
        } else {
            files.insert(
                path.strip_prefix(root).unwrap().display().to_string(),
                fs::read(&path).unwrap(),
            );
        }
    }
    files
}

fn store_config(objects: &std::path::Path) -> String {
    format!("[cache]\ndirectory={:?}\n", objects.to_string_lossy())
}

#[test]
fn saves_upload_only_blobs_the_store_lacks() {
    let source = tempfile::tempdir().unwrap();
    let objects = tempfile::tempdir().unwrap();
    fs::write(
        source.path().join("flux.toml"),
        store_config(objects.path()),
    )
    .unwrap();
    fs::create_dir_all(source.path().join("target/deps")).unwrap();
    for index in 0..20 {
        fs::write(
            source.path().join(format!("target/deps/unit-{index}.rlib")),
            format!("compiled unit {index}").repeat(1000),
        )
        .unwrap();
    }
    let save = |key: &str| {
        flux_stderr(
            source.path(),
            &["storage", "save", "--key", key, "--path", "target"],
        )
    };
    save("first");
    let first = packs(objects.path());
    assert_eq!(first.len(), 1, "small files share one pack");

    let unchanged = save("second");
    assert_eq!(
        packs(objects.path()),
        first,
        "unchanged tree uploaded a pack"
    );
    assert!(unchanged.contains("packing 0 new blobs"), "{unchanged}");

    fs::write(
        source.path().join("target/deps/unit-3.rlib"),
        "rebuilt unit",
    )
    .unwrap();
    let changed = save("third");
    assert_eq!(packs(objects.path()).len(), 2, "one change adds one pack");
    assert!(changed.contains("packing 1 new blobs"), "{changed}");
}

#[test]
fn restores_fetch_only_missing_blobs_and_leave_the_exact_tree() {
    let source = tempfile::tempdir().unwrap();
    let destination = tempfile::tempdir().unwrap();
    let objects = tempfile::tempdir().unwrap();
    let config = store_config(objects.path());
    fs::write(source.path().join("flux.toml"), &config).unwrap();
    fs::write(destination.path().join("flux.toml"), &config).unwrap();
    fs::create_dir_all(source.path().join("target/debug/deps")).unwrap();
    fs::create_dir_all(source.path().join("target/debug/empty")).unwrap();
    for name in ["kept", "changed", "missing", "duplicate"] {
        let contents = if name == "duplicate" { "kept" } else { name };
        fs::write(
            source.path().join(format!("target/debug/deps/{name}")),
            contents.repeat(4096),
        )
        .unwrap();
    }
    flux(
        source.path(),
        &["storage", "save", "--key", "snapshot", "--path", "target"],
    );

    let local = destination.path().join("target/debug/deps");
    fs::create_dir_all(&local).unwrap();
    fs::create_dir_all(destination.path().join("target/stale/nested")).unwrap();
    fs::write(local.join("kept"), "kept".repeat(4096)).unwrap();
    fs::write(local.join("changed"), "stale".repeat(4096)).unwrap();
    fs::write(local.join("extra"), "not in the snapshot").unwrap();
    fs::write(
        destination.path().join("target/stale/nested/file"),
        "not in the snapshot",
    )
    .unwrap();
    let restored = flux_stderr(
        destination.path(),
        &[
            "storage",
            "restore",
            "--key",
            "snapshot",
            "--path",
            "target",
            "--required",
        ],
    );
    assert!(
        restored.contains("keeping 1 matching files; fetching 3 blobs"),
        "{restored}"
    );
    assert_eq!(
        tree(&destination.path().join("target")),
        tree(&source.path().join("target"))
    );

    let again = flux_stderr(
        destination.path(),
        &[
            "storage",
            "restore",
            "--key",
            "snapshot",
            "--path",
            "target",
            "--required",
        ],
    );
    assert!(
        again.contains("keeping 4 matching files; fetching 0 blobs"),
        "{again}"
    );
}

#[test]
fn gc_deletes_only_packs_unreferenced_for_the_grace_period() {
    let source = tempfile::tempdir().unwrap();
    let objects = tempfile::tempdir().unwrap();
    fs::write(
        source.path().join("flux.toml"),
        store_config(objects.path()),
    )
    .unwrap();
    fs::create_dir(source.path().join("dist")).unwrap();
    fs::write(source.path().join("dist/binary"), "old build").unwrap();
    flux(
        source.path(),
        &["storage", "save", "--key", "old", "--path", "dist"],
    );
    let old = packs(objects.path());
    fs::write(source.path().join("dist/binary"), "new build").unwrap();
    flux(
        source.path(),
        &["storage", "save", "--key", "new", "--path", "dist"],
    );
    let new = packs(objects.path())
        .difference(&old)
        .cloned()
        .collect::<std::collections::BTreeSet<_>>();
    assert_eq!(new.len(), 1);

    flux(source.path(), &["storage", "gc", "--grace-hours", "0"]);
    assert_eq!(
        packs(objects.path()).len(),
        2,
        "referenced packs survive gc"
    );

    let manifests = objects.path().join("objects/v3");
    let mut expired = 0;
    for entry in fs::read_dir(&manifests).unwrap() {
        let path = entry.unwrap().path();
        let bytes = zstd_decode(&fs::read(&path).unwrap());
        if bytes.contains("\"key\":\"old\"") {
            fs::remove_file(path).unwrap();
            expired += 1;
        }
    }
    assert_eq!(expired, 1);

    flux(source.path(), &["storage", "gc"]);
    assert_eq!(
        packs(objects.path()).len(),
        2,
        "a newly unreferenced pack waits out the grace period"
    );
    flux(source.path(), &["storage", "gc", "--grace-hours", "0"]);
    assert_eq!(packs(objects.path()), new);

    fs::remove_dir_all(source.path().join("dist")).unwrap();
    flux(
        source.path(),
        &[
            "storage",
            "restore",
            "--key",
            "new",
            "--path",
            "dist",
            "--required",
        ],
    );
    assert_eq!(
        fs::read(source.path().join("dist/binary")).unwrap(),
        b"new build"
    );
}

fn zstd_decode(bytes: &[u8]) -> String {
    String::from_utf8(zstd::decode_all(bytes).unwrap()).unwrap()
}

fn flux_fails(root: &std::path::Path, args: &[&str]) -> String {
    let output = Command::new(env!("CARGO_BIN_EXE_cargo-flux"))
        .arg("--root")
        .arg(root)
        .args(args)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(!output.status.success(), "unexpectedly succeeded: {stderr}");
    stderr
}

fn noise(seed: u64, length: usize) -> Vec<u8> {
    let mut state = seed | 1;
    let mut bytes = Vec::with_capacity(length);
    while bytes.len() < length {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        bytes.extend_from_slice(&state.to_le_bytes());
    }
    bytes.truncate(length);
    bytes
}

#[test]
fn saves_reupload_blobs_whose_packs_gc_has_marked_for_deletion() {
    let source = tempfile::tempdir().unwrap();
    let objects = tempfile::tempdir().unwrap();
    fs::write(
        source.path().join("flux.toml"),
        store_config(objects.path()),
    )
    .unwrap();
    fs::create_dir(source.path().join("dist")).unwrap();
    fs::write(source.path().join("dist/binary"), "build").unwrap();
    let save = |key: &str| {
        flux_stderr(
            source.path(),
            &["storage", "save", "--key", key, "--path", "dist"],
        )
    };
    save("old");
    let old = packs(objects.path());
    fs::remove_dir_all(objects.path().join("objects/v3")).unwrap();
    flux(source.path(), &["storage", "gc"]);
    assert_eq!(packs(objects.path()), old, "grace period keeps the pack");

    let again = save("new");
    assert!(again.contains("packing 1 new blobs"), "{again}");
    flux(source.path(), &["storage", "gc", "--grace-hours", "0"]);
    fs::remove_dir_all(source.path().join("dist")).unwrap();
    flux(
        source.path(),
        &[
            "storage",
            "restore",
            "--key",
            "new",
            "--path",
            "dist",
            "--required",
        ],
    );
    assert_eq!(
        fs::read(source.path().join("dist/binary")).unwrap(),
        b"build"
    );
}

#[test]
fn gc_deletes_nothing_when_a_manifest_is_newer_or_unreadable() {
    let source = tempfile::tempdir().unwrap();
    let objects = tempfile::tempdir().unwrap();
    fs::write(
        source.path().join("flux.toml"),
        store_config(objects.path()),
    )
    .unwrap();
    fs::create_dir(source.path().join("dist")).unwrap();
    fs::write(source.path().join("dist/binary"), "build").unwrap();
    flux(
        source.path(),
        &["storage", "save", "--key", "only", "--path", "dist"],
    );
    let stored = packs(objects.path());
    let manifests = objects.path().join("objects/v3");
    let manifest = fs::read_dir(&manifests)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let original = fs::read(&manifest).unwrap();
    let future = zstd_decode(&original).replacen("\"version\":3", "\"version\":4", 1);
    for replacement in [
        zstd::encode_all(future.as_bytes(), 3).unwrap(),
        b"not a manifest".to_vec(),
    ] {
        fs::write(&manifest, replacement).unwrap();
        flux_fails(source.path(), &["storage", "gc", "--grace-hours", "0"]);
        assert_eq!(packs(objects.path()), stored, "gc deleted a pack");
    }
}

#[cfg(unix)]
#[test]
fn an_interrupted_restore_blocks_saves_and_the_next_restore_starts_clean() {
    use std::os::unix::fs::PermissionsExt;
    let source = tempfile::tempdir().unwrap();
    let destination = tempfile::tempdir().unwrap();
    let objects = tempfile::tempdir().unwrap();
    let config = store_config(objects.path());
    fs::write(source.path().join("flux.toml"), &config).unwrap();
    fs::write(destination.path().join("flux.toml"), &config).unwrap();
    for (root, version) in [(source.path(), "new"), (destination.path(), "old")] {
        for unit in ["a", "b"] {
            fs::create_dir_all(root.join(format!("target/{unit}"))).unwrap();
            fs::write(
                root.join(format!("target/{unit}/lib")),
                format!("{version} {unit}"),
            )
            .unwrap();
        }
    }
    flux(
        source.path(),
        &["storage", "save", "--key", "snapshot", "--path", "target"],
    );
    let restore = [
        "storage",
        "restore",
        "--key",
        "snapshot",
        "--path",
        "target",
        "--required",
    ];

    // A read-only directory fails the restore after `a` is replaced.
    let locked = destination.path().join("target/b");
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o555)).unwrap();
    if fs::write(locked.join("probe"), "").is_ok() {
        return;
    }
    flux_fails(destination.path(), &restore);
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(
        fs::read(destination.path().join("target/a/lib")).unwrap(),
        b"new a"
    );
    assert_eq!(fs::read(locked.join("lib")).unwrap(), b"old b");

    let refused = flux_fails(
        destination.path(),
        &["storage", "save", "--key", "mixed", "--path", "target"],
    );
    assert!(refused.contains("interrupted storage restore"), "{refused}");

    let restored = flux_stderr(destination.path(), &restore);
    assert!(restored.contains("keeping 0 matching files"), "{restored}");
    assert_eq!(
        tree(&destination.path().join("target")),
        tree(&source.path().join("target"))
    );
    flux(
        destination.path(),
        &["storage", "save", "--key", "clean", "--path", "target"],
    );
}

#[test]
fn ranges_spanning_several_parts_and_blobs_restore_exactly() {
    let source = tempfile::tempdir().unwrap();
    let destination = tempfile::tempdir().unwrap();
    let objects = tempfile::tempdir().unwrap();
    let config = store_config(objects.path());
    fs::write(source.path().join("flux.toml"), &config).unwrap();
    fs::write(destination.path().join("flux.toml"), &config).unwrap();
    fs::create_dir_all(source.path().join("target/deps")).unwrap();
    for index in 0..3 {
        fs::write(
            source.path().join(format!("target/deps/large-{index}")),
            noise(index, 12 * 1024 * 1024 + 4099),
        )
        .unwrap();
    }
    for index in 0..10 {
        fs::write(
            source.path().join(format!("target/deps/small-{index}")),
            format!("small {index}").repeat(100),
        )
        .unwrap();
    }
    flux(
        source.path(),
        &["storage", "save", "--key", "snapshot", "--path", "target"],
    );
    assert_eq!(packs(objects.path()).len(), 1);
    flux(
        destination.path(),
        &[
            "storage",
            "restore",
            "--key",
            "snapshot",
            "--path",
            "target",
            "--required",
        ],
    );
    assert_eq!(
        tree(&destination.path().join("target")),
        tree(&source.path().join("target"))
    );
}
