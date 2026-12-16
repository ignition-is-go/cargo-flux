//! What a failed `npm publish` means.
//!
//! A release that stopped part way is finished by running it again, and the
//! npm registry then refuses the versions it already has. Its other refusal,
//! "Cannot publish over previously published version", answers a version that
//! was unpublished, which users cannot install, so it still fails.
use crate::retry::FailureRules;
use regex::Regex;
use std::path::Path;
use std::sync::LazyLock;

static ALREADY_PUBLISHED: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"You cannot publish over the previously published versions").expect("valid pattern")
});

pub(super) fn failure_rules(program: &str, args: &[String]) -> FailureRules {
    let publishes = Path::new(program)
        .file_stem()
        .and_then(|stem| stem.to_str())
        == Some("npm")
        && args
            .first()
            .is_some_and(|subcommand| subcommand == "publish");
    if !publishes {
        return FailureRules::default();
    }
    FailureRules {
        retry: Vec::new(),
        done: vec![ALREADY_PUBLISHED.clone()],
    }
}

#[cfg(test)]
mod tests {
    use crate::retry::tests::judged;
    use crate::retry::{AfterFailure, Retry};
    use std::time::UNIX_EPOCH;

    const PUBLISH: &[&str] = &["npm", "publish", "--access", "public"];

    #[test]
    fn a_version_the_registry_already_has_is_done() {
        // The npm registry's refusal, as semantic-release/npm#518 quotes it.
        let stderr = "npm error code E403\nnpm error 403 403 Forbidden - PUT https://registry.npmjs.org/@govbr-ds%2fwebcomponents - You cannot publish over the previously published versions: 1.3.1.\n";
        assert_eq!(
            judged(PUBLISH, &Retry::default(), stderr, 1, UNIX_EPOCH),
            AfterFailure::AlreadyDone
        );
    }

    #[test]
    fn a_version_that_was_unpublished_still_fails() {
        // npm/cli#8194: the registry's answer for a version that was unpublished.
        let stderr = "npm error code E400\nnpm error 400 Bad Request - PUT https://registry.npmjs.org/micro-tree - Cannot publish over previously published version \"1.0.0\".\n";
        assert_eq!(
            judged(PUBLISH, &Retry::default(), stderr, 1, UNIX_EPOCH),
            AfterFailure::Fail
        );
    }
}
