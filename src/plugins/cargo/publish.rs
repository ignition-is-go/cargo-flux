//! What a failed `cargo publish` of one package means.
//!
//! A release that stopped part way is finished by running it again, and the
//! registry then refuses the crates it already has. Nothing is left to do for
//! those.
//!
//! crates.io limits new crates and new versions per account, not per crate, so
//! another repository's release on the same account can use up the allowance in
//! the middle of this one. crates.io checks the limit before it stores the
//! upload, and its 429 names the time the next upload is accepted, so waiting
//! until then and publishing the same crate again is safe. Its daily limit on
//! versions of one crate names no time and still fails.
use crate::retry::FailureRules;
use regex::Regex;
use std::path::Path;
use std::sync::LazyLock;

static RATE_LIMIT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"status 429 Too Many Requests\)[^\n]*?try again after (?<at>\w{3}, \d{2} \w{3} \d{4} \d{2}:\d{2}:\d{2} GMT)",
    )
    .expect("valid rate limit pattern")
});

/// cargo's refusal when the registry's index lists the version.
static ALREADY_EXISTS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"crate \S+@\S+ already exists on [^\n]*index").expect("valid pattern")
});

/// crates.io's refusal when its index had not caught up with the earlier upload.
static ALREADY_UPLOADED: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"crate version `[^`\n]+` is already uploaded").expect("valid pattern")
});

pub(super) fn failure_rules(program: &str, args: &[String]) -> FailureRules {
    let publishes = Path::new(program)
        .file_stem()
        .and_then(|stem| stem.to_str())
        == Some("cargo")
        && args
            .first()
            .is_some_and(|subcommand| subcommand == "publish");
    if !publishes {
        return FailureRules::default();
    }
    FailureRules {
        retry: vec![RATE_LIMIT.clone()],
        done: vec![ALREADY_EXISTS.clone(), ALREADY_UPLOADED.clone()],
    }
}

#[cfg(test)]
mod tests {
    use crate::retry::tests::{CRATES_IO_UPDATE_LIMIT, CRATES_IO_UPDATE_LIMIT_ENDS, judged};
    use crate::retry::{AfterFailure, Retry};
    use std::time::{Duration, UNIX_EPOCH};

    const PUBLISH: &[&str] = &["cargo", "publish", "--locked"];

    // cargo 1.100's refusal of a version its registry's index already lists.
    const CARGO_ALREADY_EXISTS: &str = "    Updating `standin` index\nerror: crate zz-ratelimit-probe-a@0.1.0 already exists on `standin` index\n";

    #[test]
    fn a_crates_io_rate_limit_waits_until_the_time_it_names() {
        let now = UNIX_EPOCH + Duration::from_secs(CRATES_IO_UPDATE_LIMIT_ENDS - 40);
        // 40 s to the named time plus the 5 s margin.
        assert_eq!(
            judged(PUBLISH, &Retry::default(), CRATES_IO_UPDATE_LIMIT, 1, now),
            AfterFailure::RunAgain(Duration::from_secs(45))
        );
    }

    #[test]
    fn a_crates_io_limit_without_a_time_fails() {
        // crates.io's daily limit on versions of one crate (src/controllers/krate/publish.rs).
        let daily = "error: failed to publish st2110 v0.3.0 to registry at https://crates.io\n\nCaused by:\n  the remote server responded with an error (status 429 Too Many Requests): You have published too many versions of this crate in the last 24 hours\n";
        assert_eq!(
            judged(PUBLISH, &Retry::default(), daily, 1, UNIX_EPOCH),
            AfterFailure::Fail
        );
    }

    #[test]
    fn a_version_the_registry_already_has_is_done() {
        // cargo 1.100 when crates.io's index lagged behind the earlier upload;
        // the detail is crates.io's duplicate_version_error.
        let uploaded = "error: failed to publish zz-ratelimit-probe-a v0.1.0 to registry at http://127.0.0.1:18766\n\nCaused by:\n  the remote server responded with an error (status 400 Bad Request): crate version `0.1.0` is already uploaded\n";
        for stderr in [CARGO_ALREADY_EXISTS, uploaded] {
            assert_eq!(
                judged(PUBLISH, &Retry::default(), stderr, 1, UNIX_EPOCH),
                AfterFailure::AlreadyDone,
                "{stderr}"
            );
        }
    }

    #[test]
    fn a_rate_limit_after_an_already_published_crate_still_waits() {
        let stderr = format!("{CARGO_ALREADY_EXISTS}{CRATES_IO_UPDATE_LIMIT}");
        let now = UNIX_EPOCH + Duration::from_secs(CRATES_IO_UPDATE_LIMIT_ENDS);
        assert_eq!(
            judged(PUBLISH, &Retry::default(), &stderr, 1, now),
            AfterFailure::RunAgain(Duration::from_secs(5))
        );
    }

    #[test]
    fn other_cargo_commands_get_no_publish_rules() {
        assert_eq!(
            judged(
                &["cargo", "build"],
                &Retry::default(),
                CARGO_ALREADY_EXISTS,
                1,
                UNIX_EPOCH
            ),
            AfterFailure::Fail
        );
    }
}
