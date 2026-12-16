//! Publish past registry refusals that need no fix: a version the registry
//! already has, and crates.io's rate limit.
//!
//! A release that stopped part way is finished by running it again, and the
//! registry then refuses the packages it already published. Nothing is left to
//! do for those, so the task succeeds.
//!
//! crates.io limits new crates and new versions per account, not per crate, so
//! another repository's release on the same account can use up the allowance in
//! the middle of this one. crates.io checks the limit before it stores the
//! upload, and its 429 names the time the next upload is accepted, so waiting
//! until then and publishing the same crate again is safe.
use crate::execution::{AfterFailure, ExecutionObserver};
use crate::tasks::TaskCommand;
use regex::Regex;
use std::path::Path;
use std::sync::LazyLock;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Each wait lasts until crates.io accepts the next upload, a minute or less for
/// a new version, so 30 attempts give another release on the account about half
/// an hour to finish.
const ATTEMPTS: u32 = 30;
/// The named time is cut to whole seconds and the runner's clock can trail
/// crates.io's, so publishing exactly at it can draw another 429.
const MARGIN: Duration = Duration::from_secs(5);

static RATE_LIMIT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"status 429 Too Many Requests\)[^\n]*?try again after (\w{3}, \d{2} \w{3} \d{4} \d{2}:\d{2}:\d{2} GMT)",
    )
    .expect("valid rate limit pattern")
});

static ALREADY_PUBLISHED: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        // cargo, when the registry's index lists the version.
        r"crate \S+@\S+ already exists on [^\n]*index",
        // crates.io, when its index had not caught up with the earlier upload.
        r"|crate version `[^`\n]+` is already uploaded",
        // The npm registry. Its other refusal, "Cannot publish over previously
        // published version", answers a version that was unpublished, which
        // users cannot install, so it still fails.
        r"|You cannot publish over the previously published versions[^\n]*",
    ))
    .expect("valid already published pattern")
});

/// A structured `cargo publish` of one package, which needs no
/// `publishes = true`.
pub(crate) fn recognizes(task: &TaskCommand) -> bool {
    let TaskCommand::Argv(argv) = task else {
        return false;
    };
    let [program, subcommand, ..] = argv.as_slice() else {
        return false;
    };
    Path::new(program)
        .file_stem()
        .and_then(|stem| stem.to_str())
        == Some("cargo")
        && subcommand == "publish"
}

pub(crate) fn observer() -> Box<dyn ExecutionObserver> {
    Box::new(RegistryPublish { failures: 0 })
}

struct RegistryPublish {
    failures: u32,
}

impl ExecutionObserver for RegistryPublish {
    fn stdout(&mut self, _line: &[u8]) -> bool {
        true
    }

    fn reads_stderr(&self) -> bool {
        true
    }

    fn after_failure(&mut self, stderr: &str) -> AfterFailure {
        self.failures += 1;
        let after = after_failure(stderr, self.failures, SystemTime::now());
        match &after {
            AfterFailure::RunAgain(wait) => eprintln!(
                "crates.io rate limit: publishing again in {} s (attempt {}/{ATTEMPTS})",
                wait.as_secs_f64().ceil(),
                self.failures + 1,
            ),
            AfterFailure::AlreadyDone => {
                eprintln!("already published, so there is nothing left to publish")
            }
            AfterFailure::Fail => {}
        }
        after
    }
}

/// The last refusal in stderr is the one the command stopped on.
fn after_failure(stderr: &str, failures: u32, now: SystemTime) -> AfterFailure {
    let published = ALREADY_PUBLISHED.find_iter(stderr).last().map(|m| m.end());
    let limited = RATE_LIMIT.captures_iter(stderr).last();
    let limited_at = limited
        .as_ref()
        .and_then(|captures| captures.get(0))
        .map(|m| m.end());
    if published.is_some() && published > limited_at {
        return AfterFailure::AlreadyDone;
    }
    if failures >= ATTEMPTS {
        return AfterFailure::Fail;
    }
    let Some(at) = limited.and_then(|captures| retry_at(captures.get(1)?.as_str())) else {
        return AfterFailure::Fail;
    };
    AfterFailure::RunAgain(
        at.duration_since(now)
            .unwrap_or_default()
            .saturating_add(MARGIN),
    )
}

fn retry_at(named: &str) -> Option<SystemTime> {
    let seconds = chrono::DateTime::parse_from_rfc2822(named)
        .ok()?
        .timestamp();
    UNIX_EPOCH.checked_add(Duration::from_secs(u64::try_from(seconds).ok()?))
}

#[cfg(test)]
mod tests {
    use super::{AfterFailure, MARGIN, after_failure};
    use std::time::{Duration, UNIX_EPOCH};

    // Read from the log of a release job that stopped on this 429.
    const UPDATE_LIMIT: &str = "\
error: failed to publish marshal-launch-ssh v0.65.0 to registry at https://crates.io

Caused by:
  the remote server responded with an error (status 429 Too Many Requests): You have published too many updates to existing crates in a short period of time. Please try again after Wed, 09 Dec 2026 08:23:41 GMT and see https://crates.io/docs/rate-limits for more details.
";
    // `date -ud 'Wed, 09 Dec 2026 08:23:41 GMT' +%s`
    const UPDATE_LIMIT_ENDS: u64 = 1_796_804_621;

    // cargo 1.100's refusal of a version its registry's index already lists.
    const CARGO_ALREADY_EXISTS: &str = "    Updating `standin` index\nerror: crate zz-ratelimit-probe-a@0.1.0 already exists on `standin` index\n";

    #[test]
    fn waits_until_the_time_crates_io_names() {
        let now = UNIX_EPOCH + Duration::from_secs(UPDATE_LIMIT_ENDS - 40);
        assert_eq!(
            after_failure(UPDATE_LIMIT, 1, now),
            AfterFailure::RunAgain(Duration::from_secs(40) + MARGIN)
        );
    }

    #[test]
    fn a_limit_without_a_time_is_not_retried() {
        // crates.io's daily limit on versions of one crate (src/controllers/krate/publish.rs).
        let daily = "error: failed to publish st2110 v0.3.0 to registry at https://crates.io\n\nCaused by:\n  the remote server responded with an error (status 429 Too Many Requests): You have published too many versions of this crate in the last 24 hours\n";
        assert_eq!(after_failure(daily, 1, UNIX_EPOCH), AfterFailure::Fail);
    }

    #[test]
    fn a_version_the_registry_already_has_is_done() {
        // cargo 1.100 when crates.io's index lagged behind the earlier upload;
        // the detail is crates.io's duplicate_version_error.
        let uploaded = "error: failed to publish zz-ratelimit-probe-a v0.1.0 to registry at http://127.0.0.1:18766\n\nCaused by:\n  the remote server responded with an error (status 400 Bad Request): crate version `0.1.0` is already uploaded\n";
        // The npm registry's refusal, as semantic-release/npm#518 quotes it.
        let npm = "npm error code E403\nnpm error 403 403 Forbidden - PUT https://registry.npmjs.org/@govbr-ds%2fwebcomponents - You cannot publish over the previously published versions: 1.3.1.\n";
        for stderr in [CARGO_ALREADY_EXISTS, uploaded, npm] {
            assert_eq!(
                after_failure(stderr, 1, UNIX_EPOCH),
                AfterFailure::AlreadyDone,
                "{stderr}"
            );
        }
    }

    #[test]
    fn a_rate_limit_after_an_already_published_package_still_waits() {
        let stderr = format!("{CARGO_ALREADY_EXISTS}{UPDATE_LIMIT}");
        let now = UNIX_EPOCH + Duration::from_secs(UPDATE_LIMIT_ENDS);
        assert_eq!(
            after_failure(&stderr, 1, now),
            AfterFailure::RunAgain(MARGIN)
        );
    }

    #[test]
    fn a_npm_version_that_was_unpublished_still_fails() {
        // npm/cli#8194: the registry's answer for a version that was unpublished.
        let stderr = "npm error code E400\nnpm error 400 Bad Request - PUT https://registry.npmjs.org/micro-tree - Cannot publish over previously published version \"1.0.0\".\n";
        assert_eq!(after_failure(stderr, 1, UNIX_EPOCH), AfterFailure::Fail);
    }
}
