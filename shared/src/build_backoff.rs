//! Delay builds of versions whose recent builds keep failing.
//!
//! The release checks run every few minutes and dispatch a build for every version missing from S3. When a build
//! fails, the next check would dispatch it again right away. The GitHub Actions run history already records each
//! failure, so it is used to space out retries with an exponential backoff.

use crate::github::{self, GitHubToken};
use crate::parse_url;
use chrono::{DateTime, TimeDelta, Utc};
use serde::Deserialize;
use std::fmt;
use url::Url;

pub static BUILD_RUBY_RUNS_URL: std::sync::LazyLock<Url> =
    std::sync::LazyLock::new(|| dispatched_runs_url("build_ruby.yml"));

pub static BUILD_JRUBY_RUNS_URL: std::sync::LazyLock<Url> =
    std::sync::LazyLock::new(|| dispatched_runs_url("build_jruby.yml"));

fn dispatched_runs_url(workflow_file: &str) -> Url {
    // per_page=100 is the GitHub workflow runs API maximum page size.
    parse_url(&format!(
        "https://api.github.com/repos/heroku/docker-heroku-ruby-builder/actions/workflows/{workflow_file}/runs?event=workflow_dispatch&per_page=100"
    ))
    .expect("internal literal should be a valid URL")
}

const FIRST_DELAY_MINUTES: i64 = 5;
const MAX_DELAY_MINUTES: i64 = 60;

/// A single run from the GitHub workflow runs API.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct WorkflowRun {
    /// The `run-name` of the workflow with its inputs filled in, e.g. `"Build and upload Ruby 3.4.1"`.
    pub display_title: String,
    /// `None` until the run completes.
    pub conclusion: Option<RunConclusion>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub html_url: Url,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunConclusion {
    Success,
    Failure,
    TimedOut,
    StartupFailure,
    /// Conclusions that neither pass nor fail a build, such as `cancelled` or `skipped`.
    #[serde(other)]
    Other,
}

#[derive(Debug, Deserialize)]
struct WorkflowRunsPage {
    workflow_runs: Vec<WorkflowRun>,
}

#[derive(Debug, thiserror::Error)]
pub enum WorkflowRunsError {
    #[error("failed fetching workflow runs from {url}: {source}")]
    Http { url: Url, source: reqwest::Error },

    #[error("could not parse workflow runs from {url} as JSON due to {error}. Body: {body}")]
    Parse {
        url: Url,
        body: String,
        error: serde_json::Error,
    },
}

/// Fetch the most recent page of runs from a workflow runs `url`, such as [`BUILD_RUBY_RUNS_URL`].
///
/// Only the first page is read: the 100 most recent dispatched runs of the workflow, across all versions. Failures
/// older than that do not delay a build.
pub async fn fetch_runs(
    url: &Url,
    token: &GitHubToken,
) -> Result<Vec<WorkflowRun>, WorkflowRunsError> {
    let response = github::get_json_with_retry(url, token)
        .await
        .map_err(|source| WorkflowRunsError::Http {
            url: url.clone(),
            source,
        })?;
    parse_runs(url, &response.body)
}

fn parse_runs(url: &Url, body: &str) -> Result<Vec<WorkflowRun>, WorkflowRunsError> {
    serde_json::from_str::<WorkflowRunsPage>(body)
        .map(|page| page.workflow_runs)
        .map_err(|error| WorkflowRunsError::Parse {
            url: url.clone(),
            body: body.to_owned(),
            error,
        })
}

/// The reason a build is not dispatched yet.
#[derive(Debug, Clone, PartialEq)]
pub enum Hold {
    /// A build of the version is queued or running.
    InProgress(WorkflowRun),
    /// The most recent builds of the version failed.
    Backoff(Delay),
}

impl fmt::Display for Hold {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Hold::InProgress(run) => write!(f, "build already queued or running: {}", run.html_url),
            Hold::Backoff(delay) => delay.fmt(f),
        }
    }
}

/// A wait after failed builds.
#[derive(Debug, Clone, PartialEq)]
pub struct Delay {
    pub consecutive_failures: u32,
    pub last_failure: WorkflowRun,
    pub wait: TimeDelta,
}

impl Delay {
    /// The earliest time the next build is dispatched.
    #[must_use]
    pub fn retry_at(&self) -> DateTime<Utc> {
        self.last_failure.updated_at + self.wait
    }
}

impl fmt::Display for Delay {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "delaying {} min after {} consecutive failed build(s), retry after {}. Last failure: {}",
            self.wait.num_minutes(),
            self.consecutive_failures,
            self.retry_at().format("%Y-%m-%d %H:%M:%S UTC"),
            self.last_failure.html_url
        )
    }
}

/// Decide if the build with the run name `title` must wait before it is dispatched again.
///
/// A build that is queued or running holds back the next one. Every failed build since the last successful build
/// doubles the wait after the latest failure: 5, 10, 20, 40 and then a maximum of 60 minutes. Runs that neither pass
/// nor fail (such as cancelled runs) do not change the wait. Returns `None` when the build can be dispatched at `now`.
#[must_use]
pub fn hold(title: &str, runs: &[WorkflowRun], now: DateTime<Utc>) -> Option<Hold> {
    let mut matching = runs
        .iter()
        .filter(|run| run.display_title == title)
        .collect::<Vec<_>>();
    matching.sort_by_key(|run| std::cmp::Reverse(run.created_at));

    if let Some(run) = matching.iter().find(|run| run.conclusion.is_none()) {
        return Some(Hold::InProgress((*run).clone()));
    }

    let mut failures = matching
        .into_iter()
        .filter_map(|run| run.conclusion.map(|conclusion| (run, conclusion)))
        .filter(|(_, conclusion)| *conclusion != RunConclusion::Other)
        .take_while(|(_, conclusion)| *conclusion != RunConclusion::Success)
        .map(|(run, _)| run);

    let last_failure = failures.next()?;
    let consecutive_failures = 1 + u32::try_from(failures.count()).unwrap_or(u32::MAX);
    let delay = Delay {
        consecutive_failures,
        last_failure: last_failure.clone(),
        wait: wait_after(consecutive_failures),
    };

    (now < delay.retry_at()).then_some(Hold::Backoff(delay))
}

/// Split `versions` into the ones to dispatch now and the ones to [`hold`].
///
/// `title` gives the run name that the build workflow shows for a version.
pub fn partition<T>(
    versions: impl IntoIterator<Item = T>,
    title: impl Fn(&T) -> String,
    runs: &[WorkflowRun],
    now: DateTime<Utc>,
) -> (Vec<T>, Vec<(T, Hold)>) {
    let mut ready = Vec::new();
    let mut delayed = Vec::new();
    for version in versions {
        match hold(&title(&version), runs, now) {
            Some(hold) => delayed.push((version, hold)),
            None => ready.push(version),
        }
    }
    (ready, delayed)
}

fn wait_after(consecutive_failures: u32) -> TimeDelta {
    let doublings = consecutive_failures.saturating_sub(1).min(4);
    TimeDelta::minutes((FIRST_DELAY_MINUTES << doublings).min(MAX_DELAY_MINUTES))
}

#[cfg(test)]
mod tests {
    use super::*;
    use indoc::indoc;

    const TITLE: &str = "Build and upload Ruby 4.1.0-preview2";

    fn time(minute: i64) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-12-08T16:00:00Z")
            .unwrap()
            .to_utc()
            + TimeDelta::minutes(minute)
    }

    /// A run created at `minute` that finished one minute later.
    fn run(title: &str, minute: i64, conclusion: Option<RunConclusion>) -> WorkflowRun {
        WorkflowRun {
            display_title: title.to_owned(),
            conclusion,
            created_at: time(minute),
            updated_at: time(minute + 1),
            html_url: parse_url(&format!(
                "https://github.com/heroku/docker-heroku-ruby-builder/actions/runs/{minute}"
            ))
            .unwrap(),
        }
    }

    fn failed(minute: i64) -> WorkflowRun {
        run(TITLE, minute, Some(RunConclusion::Failure))
    }

    #[test]
    fn wait_doubles_up_to_an_hour() {
        let waits = (1..=7)
            .map(|failures| wait_after(failures).num_minutes())
            .collect::<Vec<_>>();
        assert_eq!(waits, vec![5, 10, 20, 40, 60, 60, 60]);
        assert_eq!(wait_after(u32::MAX).num_minutes(), 60);
    }

    #[test]
    fn no_runs_is_not_delayed() {
        assert_eq!(delay(TITLE, &[], time(0)), None);
    }

    #[test]
    fn last_build_passed_is_not_delayed() {
        let runs = [run(TITLE, 10, Some(RunConclusion::Success)), failed(0)];
        assert_eq!(delay(TITLE, &runs, time(12)), None);
    }

    #[test]
    fn one_failure_waits_five_minutes_after_it_finished() {
        let runs = [failed(0)];

        let delayed = delay(TITLE, &runs, time(5)).unwrap();
        assert_eq!(delayed.consecutive_failures, 1);
        assert_eq!(delayed.wait, TimeDelta::minutes(5));
        assert_eq!(delayed.retry_at(), time(6));

        assert_eq!(delay(TITLE, &runs, time(6)), None);
    }

    #[test]
    fn counts_failures_since_the_last_success() {
        let runs = [
            failed(30),
            failed(20),
            failed(10),
            run(TITLE, 5, Some(RunConclusion::Success)),
            failed(0),
        ];

        let delayed = delay(TITLE, &runs, time(31)).unwrap();
        assert_eq!(delayed.consecutive_failures, 3);
        assert_eq!(delayed.wait, TimeDelta::minutes(20));
        assert_eq!(delayed.last_failure, failed(30));
    }

    #[test]
    fn timeouts_and_startup_failures_are_failures() {
        let runs = [
            run(TITLE, 10, Some(RunConclusion::TimedOut)),
            run(TITLE, 0, Some(RunConclusion::StartupFailure)),
        ];
        assert_eq!(
            delay(TITLE, &runs, time(11)).unwrap().consecutive_failures,
            2
        );
    }

    /// Unwrap a [`Hold::Backoff`].
    fn delay(title: &str, runs: &[WorkflowRun], now: DateTime<Utc>) -> Option<Delay> {
        hold(title, runs, now).map(|hold| match hold {
            Hold::Backoff(delay) => delay,
            Hold::InProgress(run) => panic!("expected a backoff, got in progress run {run:?}"),
        })
    }

    #[test]
    fn unfinished_build_holds_after_the_wait_ends() {
        let runs = [run(TITLE, 10, None), failed(0)];
        assert_eq!(
            hold(TITLE, &runs, time(30)),
            Some(Hold::InProgress(run(TITLE, 10, None)))
        );
    }

    #[test]
    fn unfinished_build_holds_with_no_failures() {
        let runs = [
            run(TITLE, 10, None),
            run(TITLE, 0, Some(RunConclusion::Success)),
        ];
        assert_eq!(
            hold(TITLE, &runs, time(30)),
            Some(Hold::InProgress(run(TITLE, 10, None)))
        );
    }

    #[test]
    fn ignores_other_titles_and_cancelled_runs() {
        let runs = [
            run(TITLE, 30, Some(RunConclusion::Other)),
            run(
                "Build and upload Ruby 4.1.0-preview2 for heroku-24",
                20,
                Some(RunConclusion::Success),
            ),
            run("Build and upload Ruby 4.1.0-preview2 (dry run)", 15, None),
            failed(10),
            failed(0),
        ];

        let delayed = delay(TITLE, &runs, time(12)).unwrap();
        assert_eq!(delayed.consecutive_failures, 2);
        assert_eq!(delayed.last_failure, failed(10));
    }

    #[test]
    fn newest_run_decides_regardless_of_input_order() {
        let runs = [failed(0), run(TITLE, 10, Some(RunConclusion::Success))];
        assert_eq!(delay(TITLE, &runs, time(12)), None);
    }

    #[test]
    fn partition_keeps_versions_without_recent_failures() {
        let runs = [failed(0)];
        let (ready, delayed) = partition(
            ["4.1.0-preview2", "3.4.1"],
            |version| format!("Build and upload Ruby {version}"),
            &runs,
            time(2),
        );
        assert_eq!(ready, vec!["3.4.1"]);
        assert_eq!(
            delayed
                .iter()
                .map(|(version, _)| *version)
                .collect::<Vec<_>>(),
            vec!["4.1.0-preview2"]
        );
    }

    #[test]
    fn display_explains_the_delay() {
        let delayed = hold(TITLE, &[failed(0)], time(2)).unwrap();
        assert_eq!(
            delayed.to_string(),
            "delaying 5 min after 1 consecutive failed build(s), retry after 2026-12-08 16:06:00 UTC. Last failure: https://github.com/heroku/docker-heroku-ruby-builder/actions/runs/0"
        );
    }

    #[test]
    fn display_explains_an_unfinished_build() {
        let held = hold(TITLE, &[run(TITLE, 0, None)], time(2)).unwrap();
        assert_eq!(
            held.to_string(),
            "build already queued or running: https://github.com/heroku/docker-heroku-ruby-builder/actions/runs/0"
        );
    }

    #[test]
    fn parses_workflow_runs_response() {
        let body = indoc! {r#"
            {
              "total_count": 3,
              "workflow_runs": [
                {
                  "id": 48115308230,
                  "display_title": "Build and upload Ruby 4.1.0-preview2",
                  "status": "completed",
                  "conclusion": "failure",
                  "created_at": "2026-12-08T17:11:48Z",
                  "updated_at": "2026-12-08T17:16:20Z",
                  "html_url": "https://github.com/heroku/docker-heroku-ruby-builder/actions/runs/48115308230"
                },
                {
                  "id": 2,
                  "display_title": "Build and upload Ruby 3.4.1",
                  "status": "in_progress",
                  "conclusion": null,
                  "created_at": "2026-12-08T17:00:00Z",
                  "updated_at": "2026-12-08T17:01:00Z",
                  "html_url": "https://github.com/heroku/docker-heroku-ruby-builder/actions/runs/2"
                },
                {
                  "id": 3,
                  "display_title": "Build and upload Ruby 3.4.0",
                  "status": "completed",
                  "conclusion": "cancelled",
                  "created_at": "2026-12-08T16:00:00Z",
                  "updated_at": "2026-12-08T16:01:00Z",
                  "html_url": "https://github.com/heroku/docker-heroku-ruby-builder/actions/runs/3"
                }
              ]
            }
        "#};

        let runs = parse_runs(&BUILD_RUBY_RUNS_URL, body).unwrap();
        let conclusions = runs.iter().map(|run| run.conclusion).collect::<Vec<_>>();
        assert_eq!(
            conclusions,
            vec![
                Some(RunConclusion::Failure),
                None,
                Some(RunConclusion::Other)
            ]
        );
        assert_eq!(
            runs[0].updated_at,
            DateTime::parse_from_rfc3339("2026-12-08T17:16:20Z").unwrap()
        );
    }

    #[test]
    fn parse_error_includes_body() {
        let error = parse_runs(&BUILD_RUBY_RUNS_URL, "nope").unwrap_err();
        assert!(error.to_string().contains("Body: nope"), "{error}");
    }

    #[test]
    fn runs_urls_only_list_dispatched_runs() {
        assert_eq!(
            BUILD_JRUBY_RUNS_URL.as_str(),
            "https://api.github.com/repos/heroku/docker-heroku-ruby-builder/actions/workflows/build_jruby.yml/runs?event=workflow_dispatch&per_page=100"
        );
    }
}
