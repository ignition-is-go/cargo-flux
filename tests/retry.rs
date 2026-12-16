//! A task can run a failed command again, or count it as done, when its stderr
//! says so. A publish job must finish a release: crates.io rate limits are per
//! account, so one repository's release can make another's `cargo publish` fail
//! with a 429, and running a release again after it stopped part way meets
//! packages the registry already has.
#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

// Read from the log of a release job that stopped on this 429. The
// time it names has passed, so Flux waits only its safety margin.
const RATE_LIMITED: &str = "\
error: failed to publish marshal-launch-ssh v0.65.0 to registry at https://crates.io

Caused by:
  the remote server responded with an error (status 429 Too Many Requests): You have published too many updates to existing crates in a short period of time. Please try again after Wed, 09 Dec 2026 08:23:41 GMT and see https://crates.io/docs/rate-limits for more details.";

// cargo 1.100's refusal of a version its registry's index already lists.
const ALREADY_EXISTS: &str = "\
    Updating `standin` index
error: crate zz-ratelimit-probe-a@0.1.0 already exists on `standin` index";

// The npm registry's refusal, as semantic-release/npm#518 quotes it.
const NPM_ALREADY_PUBLISHED: &str = "\
npm error code E403
npm error 403 403 Forbidden - PUT https://registry.npmjs.org/@govbr-ds%2fwebcomponents - You cannot publish over the previously published versions: 1.3.1.";

// The first and last lines of cargo 1.100's error when a registry refused the
// connection, with the package path shortened.
const REFUSED_CONNECTION: &str = "\
error: failed to get `serde` as a dependency of package `app v0.1.0 (/work/app)`

Caused by:
  [7] Could not connect to server (Failed to connect to 127.0.0.1:9 after 0 ms: Could not connect to server)";

#[test]
fn publish_waits_out_a_crates_io_rate_limit_and_publishes_again() {
    let root = temp_dir("publish-rate-limit");
    // Answers the first publish with crates.io's 429, as a release on the same
    // account would cause, then publishes.
    let cargo = stand_in(
        &root,
        "cargo",
        "publish",
        &format!(
            "if [ \"$(wc -l < \"$ATTEMPTS\")\" -eq 1 ]; then\n\
             cat >&2 <<'EOF'\n{RATE_LIMITED}\nEOF\n\
             exit 101\n\
             fi\n"
        ),
    );
    write_workspace(
        &root,
        &["app"],
        &format!(
            "[tasks.publish]\ncascade = \"all\"\nautoapply = \"inherit\"\ncargo = [{cargo:?}, \"publish\", \"--locked\"]\n"
        ),
    );

    let output = run_task(&root, "publish");

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "stderr: {stderr}");
    assert_eq!(attempts(&root), 2, "stderr: {stderr}");
    assert!(stderr.contains("Please try again after Wed, 09 Dec 2026 08:23:41 GMT"));
    assert!(root.join("app/published").exists());
}

#[test]
fn a_publish_root_step_waits_out_a_crates_io_rate_limit() {
    let root = temp_dir("publish-root-step");
    let cargo = stand_in(
        &root,
        "cargo",
        "publish",
        &format!(
            "if [ \"$(wc -l < \"$ATTEMPTS\")\" -eq 1 ]; then\n\
             cat >&2 <<'EOF'\n{RATE_LIMITED}\nEOF\n\
             exit 101\n\
             fi\n"
        ),
    );
    write_workspace(
        &root,
        &["app"],
        &format!("[tasks.release]\nroot_steps = [[{cargo:?}, \"publish\"]]\n"),
    );

    let output = run_task(&root, "release");

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "stderr: {stderr}");
    assert_eq!(attempts(&root), 2, "stderr: {stderr}");
    assert!(root.join("published").exists());
}

#[test]
fn a_rerun_skips_a_crate_already_published_and_publishes_the_rest() {
    let root = temp_dir("publish-already-published");
    // `app` was published by the run that stopped part way; `lib` was not.
    let cargo = stand_in(
        &root,
        "cargo",
        "publish",
        &format!(
            "if [ \"$(basename \"$PWD\")\" = app ]; then\n\
             cat >&2 <<'EOF'\n{ALREADY_EXISTS}\nEOF\n\
             exit 101\n\
             fi\n"
        ),
    );
    write_workspace(
        &root,
        &["app", "lib"],
        &format!(
            "[tasks.publish]\ncascade = \"all\"\nautoapply = \"inherit\"\ncargo = [{cargo:?}, \"publish\", \"--locked\"]\n"
        ),
    );

    let output = run_task(&root, "publish");

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "stderr: {stderr}");
    assert!(stderr.contains("already exists on `standin` index"));
    assert!(!root.join("app/published").exists());
    assert!(root.join("lib/published").exists());
}

#[test]
fn a_shell_publish_command_skips_an_already_published_version_its_task_names() {
    let root = temp_dir("publish-shell");
    // A shell command around `npm publish` that restores a file it edits,
    // whatever npm answers, as a package with publish-time overrides does.
    let npm = stand_in(
        &root,
        "npm",
        "publish",
        &format!("cat >&2 <<'EOF'\n{NPM_ALREADY_PUBLISHED}\nEOF\nexit 1\n"),
    );
    write_workspace(
        &root,
        &["app"],
        &format!(
            "[tasks.publish]\ncascade = \"all\"\nautoapply = \"inherit\"\n\
             done_when = ['You cannot publish over the previously published versions']\n\
             cargo = \"cp Cargo.toml Cargo.toml.bak && '{}' publish --access public; status=$?; mv Cargo.toml.bak Cargo.toml; exit $status\"\n",
            npm.display()
        ),
    );

    let output = run_task(&root, "publish");

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "stderr: {stderr}");
    assert!(stderr.contains("You cannot publish over the previously published versions"));
    assert_eq!(attempts(&root), 1);
    assert!(!root.join("app/Cargo.toml.bak").exists());
}

#[test]
fn a_task_runs_a_command_again_when_its_failure_matches_retry_when() {
    let root = temp_dir("retry-when");
    let tool = stand_in(
        &root,
        "tool",
        "fetch",
        &format!(
            "if [ \"$(wc -l < \"$ATTEMPTS\")\" -eq 1 ]; then\n\
             cat >&2 <<'EOF'\n{REFUSED_CONNECTION}\nEOF\n\
             exit 101\n\
             fi\n"
        ),
    );
    write_workspace(
        &root,
        &["app"],
        &format!(
            "[tasks.publish]\ncascade = \"all\"\nautoapply = \"inherit\"\n\
             retry_when = ['Could not connect to server']\nretry_delay = 0\n\
             cargo = [{tool:?}, \"fetch\"]\n"
        ),
    );

    let output = run_task(&root, "publish");

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "stderr: {stderr}");
    assert_eq!(attempts(&root), 2, "stderr: {stderr}");
    assert!(root.join("app/published").exists());
}

#[test]
fn a_task_stops_running_a_command_again_after_retry_attempts() {
    let root = temp_dir("retry-attempts");
    let tool = stand_in(
        &root,
        "tool",
        "fetch",
        &format!("cat >&2 <<'EOF'\n{REFUSED_CONNECTION}\nEOF\nexit 101\n"),
    );
    write_workspace(
        &root,
        &["app"],
        &format!(
            "[tasks.publish]\ncascade = \"all\"\nautoapply = \"inherit\"\n\
             retry_when = ['Could not connect to server']\nretry_delay = 0\nretry_attempts = 3\n\
             cargo = [{tool:?}, \"fetch\"]\n"
        ),
    );

    let output = run_task(&root, "publish");

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "stderr: {stderr}");
    assert_eq!(attempts(&root), 3, "stderr: {stderr}");
}

fn run_task(root: &Path, task: &str) -> Output {
    Command::new(env!("CARGO_BIN_EXE_cargo-flux"))
        .args(["--root", root.to_str().expect("UTF-8 root"), "run", task])
        .output()
        .expect("run cargo flux")
}

/// A `program` that fails `subcommand` the way `refusal` decides, counting each
/// attempt in `attempts`, and otherwise marks its package `published`.
fn stand_in(root: &Path, program: &str, subcommand: &str, refusal: &str) -> PathBuf {
    let bin = root.join("bin");
    fs::create_dir_all(&bin).expect("create bin");
    let path = bin.join(program);
    fs::write(
        &path,
        format!(
            "#!/bin/sh\n\
             test \"$1\" = {subcommand} || exit 2\n\
             ATTEMPTS='{attempts}'\n\
             echo x >> \"$ATTEMPTS\"\n\
             {refusal}\
             touch published\n",
            attempts = root.join("attempts").display(),
        ),
    )
    .expect("write stand-in");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).expect("make executable");
    path
}

fn write_workspace(root: &Path, packages: &[&str], flux_toml: &str) {
    let members = packages
        .iter()
        .map(|package| format!("{package:?}"))
        .collect::<Vec<_>>()
        .join(", ");
    fs::write(
        root.join("Cargo.toml"),
        format!("[workspace]\nmembers = [{members}]\nresolver = \"2\"\n"),
    )
    .expect("write workspace");
    for package in packages {
        fs::create_dir_all(root.join(package).join("src")).expect("create package");
        fs::write(
            root.join(package).join("Cargo.toml"),
            format!(
                "[package]\nname = \"{package}\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n\
                 [package.metadata.flux]\ntasks = [\"publish\"]\n"
            ),
        )
        .expect("write package");
        fs::write(root.join(package).join("src/lib.rs"), "").expect("write source");
    }
    fs::write(root.join("flux.toml"), flux_toml).expect("write config");
}

fn attempts(root: &Path) -> usize {
    fs::read_to_string(root.join("attempts"))
        .unwrap_or_default()
        .lines()
        .count()
}

fn temp_dir(prefix: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("time")
        .as_nanos();
    let path = std::env::temp_dir().join(format!(
        "cargo-flux-integration-{prefix}-{}-{nanos}",
        std::process::id()
    ));
    fs::create_dir_all(&path).expect("create temp root");
    path
}
