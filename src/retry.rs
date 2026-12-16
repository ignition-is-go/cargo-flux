//! Run a failed command again, or count it as done, when its stderr says so.
//!
//! A task's `retry_when` and `done_when` patterns judge every command the task
//! runs. A language plugin adds the rules it knows for its own tools through
//! `ManifestPlugin::failure_rules`, such as a registry refusing a version it
//! already has. Commands that cover several packages are never judged: a
//! refusal of one package says nothing about the rest.
use crate::plugins::ManifestPlugin;
use crate::tasks::TaskCommand;
use regex::Regex;
use serde::{Deserialize, Deserializer};
use std::num::NonZeroU32;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// A wait for a registry's rate limit lasts a minute or less for a new crates.io
/// version, so 30 attempts give another release on the same account about half
/// an hour to finish.
const DEFAULT_ATTEMPTS: NonZeroU32 = NonZeroU32::new(30).expect("nonzero");
const DEFAULT_DELAY: Duration = Duration::from_secs(10);
/// A named time is cut to whole seconds and the runner's clock can trail the
/// server's, so running again exactly at it can draw the same refusal.
const MARGIN: Duration = Duration::from_secs(5);

/// Patterns matched against a failed run's stderr.
#[derive(Debug, Clone, Default)]
pub(crate) struct FailureRules {
    /// A match runs the same command again. A group named `at` holding an HTTP
    /// date, such as `Wed, 09 Dec 2026 08:23:41 GMT`, waits until that time.
    pub(crate) retry: Vec<Regex>,
    /// A match means the command refused work that is already done.
    pub(crate) done: Vec<Regex>,
}

impl FailureRules {
    fn is_empty(&self) -> bool {
        self.retry.is_empty() && self.done.is_empty()
    }

    fn extend(&mut self, other: FailureRules) {
        self.retry.extend(other.retry);
        self.done.extend(other.done);
    }
}

/// A task's failure handling, from its `retry_when`, `done_when`,
/// `retry_attempts` and `retry_delay`.
#[derive(Debug, Clone)]
pub struct Retry {
    rules: FailureRules,
    attempts: NonZeroU32,
    delay: Duration,
}

impl Default for Retry {
    fn default() -> Self {
        Self {
            rules: FailureRules::default(),
            attempts: DEFAULT_ATTEMPTS,
            delay: DEFAULT_DELAY,
        }
    }
}

impl PartialEq for Retry {
    fn eq(&self, other: &Self) -> bool {
        fn sources(patterns: &[Regex]) -> Vec<&str> {
            patterns.iter().map(Regex::as_str).collect()
        }
        sources(&self.rules.retry) == sources(&other.rules.retry)
            && sources(&self.rules.done) == sources(&other.rules.done)
            && self.attempts == other.attempts
            && self.delay == other.delay
    }
}

impl Eq for Retry {}

impl Retry {
    pub(crate) fn new(
        retry_when: Vec<Regex>,
        done_when: Vec<Regex>,
        attempts: Option<NonZeroU32>,
        delay_seconds: Option<u64>,
    ) -> Self {
        Self {
            rules: FailureRules {
                retry: retry_when,
                done: done_when,
            },
            attempts: attempts.unwrap_or(DEFAULT_ATTEMPTS),
            delay: delay_seconds.map_or(DEFAULT_DELAY, Duration::from_secs),
        }
    }

    pub(crate) fn has_patterns(&self) -> bool {
        !self.rules.is_empty()
    }

    /// The task's rules plus those of the plugins that know the program. A
    /// shell command reaches no plugin, so only the task's rules judge it.
    pub(crate) fn judge(
        &self,
        task: &TaskCommand,
        plugins: &[Box<dyn ManifestPlugin>],
    ) -> Option<Judge> {
        let mut retry = self.clone();
        if let TaskCommand::Argv(argv) = task
            && let Some((program, args)) = argv.split_first()
        {
            for plugin in plugins {
                retry.rules.extend(plugin.failure_rules(program, args));
            }
        }
        retry.has_patterns().then_some(Judge { retry, failures: 0 })
    }

    /// The last refusal in stderr is the one the command stopped on.
    fn after_failure(&self, stderr: &str, failures: u32, now: SystemTime) -> AfterFailure {
        let done = self
            .rules
            .done
            .iter()
            .filter_map(|pattern| pattern.find_iter(stderr).last())
            .map(|found| found.end())
            .max();
        let retry = self
            .rules
            .retry
            .iter()
            .filter_map(|pattern| pattern.captures_iter(stderr).last())
            .max_by_key(|captures| captures.get(0).map_or(0, |found| found.end()));
        let retry_end = retry
            .as_ref()
            .and_then(|captures| captures.get(0))
            .map(|found| found.end());
        if done.is_some() && done > retry_end {
            return AfterFailure::AlreadyDone;
        }
        let Some(retry) = retry else {
            return AfterFailure::Fail;
        };
        if failures >= self.attempts.get() {
            return AfterFailure::Fail;
        }
        let Some(at) = retry.name("at") else {
            return AfterFailure::RunAgain(self.delay);
        };
        match http_date(at.as_str()) {
            Some(at) => AfterFailure::RunAgain(
                at.duration_since(now)
                    .unwrap_or_default()
                    .saturating_add(MARGIN),
            ),
            None => AfterFailure::Fail,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum AfterFailure {
    Fail,
    /// Wait this long, then run the same command again.
    RunAgain(Duration),
    /// The command refused work that is already done, so the task succeeded.
    AlreadyDone,
}

/// Judges the failed runs of one command.
pub(crate) struct Judge {
    retry: Retry,
    failures: u32,
}

impl Judge {
    pub(crate) fn after_failure(&mut self, stderr: &str) -> AfterFailure {
        self.failures += 1;
        let after = self
            .retry
            .after_failure(stderr, self.failures, SystemTime::now());
        match &after {
            AfterFailure::RunAgain(wait) => eprintln!(
                "flux: the failure matches a retry rule; running again in {} s (attempt {}/{})",
                wait.as_secs_f64().ceil(),
                self.failures + 1,
                self.retry.attempts,
            ),
            AfterFailure::AlreadyDone => {
                eprintln!("flux: the failure says the work is already done, so the task succeeded")
            }
            AfterFailure::Fail => {}
        }
        after
    }
}

fn http_date(named: &str) -> Option<SystemTime> {
    let seconds = chrono::DateTime::parse_from_rfc2822(named)
        .ok()?
        .timestamp();
    UNIX_EPOCH.checked_add(Duration::from_secs(u64::try_from(seconds).ok()?))
}

pub(crate) fn deserialize_patterns<'de, D>(deserializer: D) -> Result<Vec<Regex>, D::Error>
where
    D: Deserializer<'de>,
{
    Vec::<String>::deserialize(deserializer)?
        .into_iter()
        .map(|pattern| {
            Regex::new(&pattern).map_err(|error| {
                serde::de::Error::custom(format!("invalid pattern `{pattern}`: {error}"))
            })
        })
        .collect()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::{AfterFailure, MARGIN, Retry};
    use crate::plugins::default_plugins;
    use crate::tasks::TaskCommand;
    use regex::Regex;
    use std::num::NonZeroU32;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    // Read from the log of a release job that stopped on this 429.
    pub(crate) const CRATES_IO_UPDATE_LIMIT: &str = "\
error: failed to publish marshal-launch-ssh v0.65.0 to registry at https://crates.io

Caused by:
  the remote server responded with an error (status 429 Too Many Requests): You have published too many updates to existing crates in a short period of time. Please try again after Wed, 09 Dec 2026 08:23:41 GMT and see https://crates.io/docs/rate-limits for more details.
";
    // `date -ud 'Wed, 09 Dec 2026 08:23:41 GMT' +%s`
    pub(crate) const CRATES_IO_UPDATE_LIMIT_ENDS: u64 = 1_796_804_621;

    // cargo 1.100 fetching a dependency from a registry that refused the
    // connection, with the package path shortened.
    const REFUSED_CONNECTION: &str = "\
    Updating `dead` index
error: failed to get `serde` as a dependency of package `app v0.1.0 (/work/app)`

Caused by:
  failed to load source for dependency `serde`

Caused by:
  unable to update registry `crates-io`

Caused by:
  failed to query replaced source registry `crates-io`

Caused by:
  download of config.json failed

Caused by:
  [7] Could not connect to server (Failed to connect to 127.0.0.1:9 after 0 ms: Could not connect to server)
";

    /// Judges `stderr` the way a task with these settings judges a structured
    /// run of `argv`.
    pub(crate) fn judged(
        argv: &[&str],
        retry: &Retry,
        stderr: &str,
        failures: u32,
        now: SystemTime,
    ) -> AfterFailure {
        let task = TaskCommand::Argv(argv.iter().map(ToString::to_string).collect());
        match retry.judge(&task, &default_plugins()) {
            Some(judge) => judge.retry.after_failure(stderr, failures, now),
            None => AfterFailure::Fail,
        }
    }

    fn patterns(sources: &[&str]) -> Vec<Regex> {
        sources
            .iter()
            .map(|source| Regex::new(source).expect("pattern"))
            .collect()
    }

    #[test]
    fn a_retry_pattern_naming_a_time_waits_until_just_after_it() {
        let retry = Retry::new(
            patterns(&[r"try again after (?<at>[^\n]+ GMT)"]),
            Vec::new(),
            None,
            None,
        );
        let now = UNIX_EPOCH + Duration::from_secs(CRATES_IO_UPDATE_LIMIT_ENDS - 40);
        assert_eq!(
            judged(&["upload"], &retry, CRATES_IO_UPDATE_LIMIT, 1, now),
            AfterFailure::RunAgain(Duration::from_secs(40) + MARGIN)
        );
    }

    #[test]
    fn a_retry_pattern_without_a_time_waits_the_task_delay() {
        let retry = Retry::new(
            patterns(&["Could not connect to server"]),
            Vec::new(),
            None,
            Some(3),
        );
        assert_eq!(
            judged(&["fetch"], &retry, REFUSED_CONNECTION, 1, UNIX_EPOCH),
            AfterFailure::RunAgain(Duration::from_secs(3))
        );
    }

    #[test]
    fn a_failure_no_pattern_matches_fails() {
        let retry = Retry::new(patterns(&["timed out"]), Vec::new(), None, None);
        assert_eq!(
            judged(&["fetch"], &retry, REFUSED_CONNECTION, 1, UNIX_EPOCH),
            AfterFailure::Fail
        );
    }

    #[test]
    fn retries_stop_at_the_task_attempts() {
        let retry = Retry::new(
            patterns(&["Could not connect to server"]),
            Vec::new(),
            NonZeroU32::new(2),
            None,
        );
        assert_eq!(
            judged(&["fetch"], &retry, REFUSED_CONNECTION, 1, UNIX_EPOCH),
            AfterFailure::RunAgain(Duration::from_secs(10))
        );
        assert_eq!(
            judged(&["fetch"], &retry, REFUSED_CONNECTION, 2, UNIX_EPOCH),
            AfterFailure::Fail
        );
    }

    #[test]
    fn a_done_pattern_counts_the_failure_as_done() {
        let retry = Retry::new(Vec::new(), patterns(&["Could not connect"]), None, None);
        assert_eq!(
            judged(&["fetch"], &retry, REFUSED_CONNECTION, 1, UNIX_EPOCH),
            AfterFailure::AlreadyDone
        );
    }

    #[test]
    fn the_last_refusal_decides() {
        let retry = Retry::new(
            patterns(&["Could not connect to server"]),
            patterns(&["unable to update registry"]),
            None,
            Some(3),
        );
        assert_eq!(
            judged(&["fetch"], &retry, REFUSED_CONNECTION, 1, UNIX_EPOCH),
            AfterFailure::RunAgain(Duration::from_secs(3))
        );
    }
}
