//! Check for JRuby releases that aren't pushed to S3 yet
//!
//! ```term
//! $ cargo run --bin jruby_release_check -- --help
//! ```

use bullet_stream::global::print;
use clap::Parser;
use fs_err as fs;
use jruby_executable::github_releases::{self, RELEASES_URL};
use jruby_executable::jruby_build_properties;
use shared::RubyDownloadVersion;
use shared::build_backoff::{self, BUILD_JRUBY_RUNS_URL};
use shared::github::{GitHubToken, GitHubTokenArg};
use shared::jruby_version::JRubyKeys;
use shared::s3::s3_head_urls;
use shared::{BaseImage, JRubyVersion};
use std::collections::{BTreeMap, BTreeSet};
use std::{error::Error, path::PathBuf};
use tokio::task::JoinSet;
use url::Url;

#[derive(Parser, Debug)]
#[command(about = "Check for JRuby releases missing from Heroku S3")]
struct Args {
    #[command(flatten)]
    github: GitHubTokenArg,

    /// Minimum JRuby version to check (e.g. 9.4.7.0). All releases >= this version will be checked.
    #[arg(long = "minimum-version", default_value_t = shared::MIN_JRUBY_VERSION.clone())]
    minimum_version: JRubyVersion,

    /// Path to write JSON output file containing versions that need builds
    #[arg(long = "output", required = true)]
    output: PathBuf,
}

/// Keep only the releases at or above `minimum`, narrowing the full release
/// listing down to the versions worth checking on S3.
///
/// Ordering uses [`JRubyVersion`]'s field-wise comparison (major, then minor,
/// then patch, then extra), so `9.4.7.0` and anything newer is retained while
/// older versions are dropped. The input slice is left untouched; matching
/// versions are cloned into the returned vector.
fn retain_releases_gte(releases: &[JRubyVersion], minimum: &JRubyVersion) -> Vec<JRubyVersion> {
    releases
        .iter()
        .filter(|version| *version >= minimum)
        .cloned()
        .collect()
}

/// Look up the Ruby standard-library version that the given JRuby `version`
/// implements, returning it paired with the version it belongs to.
async fn resolve_stdlib_version(
    version: JRubyVersion,
    gh_token: GitHubToken,
) -> Result<(JRubyVersion, RubyDownloadVersion), Box<dyn Error + Send + Sync>> {
    let stdlib = jruby_build_properties(&version, &gh_token)
        .await
        .and_then(|props| props.ruby_stdlib_version())?;
    Ok((version, stdlib))
}

/// Attaches human-facing stage context (e.g. "resolving stdlib version") to a
/// type-erased error while preserving its `source()` chain, so the integration
/// layer can keep "which phase failed" without falling back to a bare `String`.
#[derive(Debug, thiserror::Error)]
#[error("{context}: {source}")]
struct StageError {
    context: String,
    #[source]
    source: Box<dyn Error + Send + Sync>,
}

async fn call(args: Args) -> Result<(), Vec<Box<dyn Error>>> {
    print::h2("Checking for new JRuby releases");
    print::bullet(format!("Minimum version: {}", args.minimum_version));

    print::h2(format!("Fetching releases from {}", *RELEASES_URL));
    // Type erasure at the last responsible moment: upstream code stays strongly
    // typed for as long as it can, and only here -- where many unrelated failures
    // are integrated into one report -- do we collapse them to `dyn Error`. This is
    // erasure, not stringification: the boxed error still carries its source chain;
    // a `String` would throw that away. Text is produced only when we print/return.
    let mut errors: Vec<Box<dyn Error>> = Vec::new();
    let gh_token = &args.github.token;
    let releases = github_releases::fetch_releases(gh_token)
        .await
        .unwrap_drain_errs(&mut errors);

    print::bullet(format!("Found {} non-prerelease versions", releases.len()));

    let versions_to_check = retain_releases_gte(&releases, &args.minimum_version);
    print::bullet(format!(
        "Checking {} versions >= {}",
        versions_to_check.len(),
        args.minimum_version
    ));

    print::bullet("Ruby stdlib versions");
    let mut stdlib_set = JoinSet::new();
    for version in versions_to_check {
        stdlib_set.spawn(resolve_stdlib_version(version, gh_token.clone()));
    }

    let mut resolved = Vec::new();
    while let Some(result) = stdlib_set.join_next().await {
        match result {
            Ok(Ok((version, stdlib))) => {
                print::sub_bullet(format!("{version} -> Ruby stdlib {stdlib}"));
                resolved.push((version, stdlib));
            }
            Ok(Err(e)) => {
                print::warning(format!("Error resolving stdlib version: {e}"));
                errors.push(Box::new(StageError {
                    context: "resolving stdlib version".to_string(),
                    source: e,
                }));
            }
            Err(join_err) => {
                print::warning(format!(
                    "Task panicked resolving stdlib version: {join_err}"
                ));
                errors.push(Box::new(StageError {
                    context: "task panicked resolving stdlib version".to_string(),
                    source: Box::new(join_err),
                }));
            }
        }
    }

    print::bullet("Check S3 for missing binaries");
    let url_to_version = resolved
        .iter()
        .flat_map(|(version, stdlib)| {
            BaseImage::all().into_iter().flat_map(move |base_image| {
                JRubyKeys::new(version, stdlib, &base_image)
                    .urls()
                    .into_iter()
                    .map(move |url| (url, version.clone()))
            })
        })
        .collect::<BTreeMap<Url, JRubyVersion>>();

    let (heads, head_errors) = s3_head_urls(url_to_version.keys().cloned()).await;
    errors.extend(head_errors.into_iter().map(Box::from));

    let missing = heads
        .into_iter()
        .filter_map(|(url, exists)| exists.is_none().then_some(url))
        .collect::<BTreeSet<_>>();

    for url in &missing {
        print::sub_bullet(format!("Missing {url}"));
    }

    let mut versions_to_build = missing
        .into_iter()
        .filter_map(|url| url_to_version.get(&url).cloned())
        .collect::<BTreeSet<_>>();

    if !versions_to_build.is_empty() {
        print::bullet("Checking recent builds for failures");
        match build_backoff::fetch_runs(&BUILD_JRUBY_RUNS_URL, gh_token).await {
            Ok(runs) => {
                let (ready, delayed) = build_backoff::partition(
                    versions_to_build,
                    build_title,
                    &runs,
                    chrono::Utc::now(),
                );
                for (version, delay) in &delayed {
                    print::sub_bullet(format!("{version}: {delay}"));
                }
                versions_to_build = ready.into_iter().collect();
            }
            Err(e) => {
                print::warning(format!("Cannot delay recently failed builds: {e}"));
                errors.push(e.into());
            }
        }
    }

    fs::write(
        &args.output,
        &serde_json::to_string_pretty(&versions_to_build).map_err(|e| vec![e.into()])?,
    )
    .map_err(|e| vec![e.into()])?;

    if versions_to_build.is_empty() && errors.is_empty() {
        print::bullet("No versions to build found");
    } else {
        print::h2("Versions needing builds");
        for version in &versions_to_build {
            print::sub_bullet(format!("{version}"));
        }
    }

    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}

/// The `run-name` of `build_jruby.yml`, without a dry run.
fn build_title(version: &JRubyVersion) -> String {
    format!("Build and upload JRuby {version}")
}

#[tokio::main]
async fn main() {
    let args = Args::parse();
    match call(args).await {
        Ok(()) => print::bullet("Done"),
        Err(errors) => {
            print::error("❌ Failed ❌");
            for error in &errors {
                print::bullet(error.to_string());
            }
            std::process::exit(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn test_retain_releases_gte() {
        let releases = vec![
            JRubyVersion::parse("10.1.0.0").unwrap(),
            JRubyVersion::parse("9.4.15.0").unwrap(),
            JRubyVersion::parse("9.4.7.0").unwrap(),
            JRubyVersion::parse("9.4.0.0").unwrap(),
            JRubyVersion::parse("9.3.0.0").unwrap(),
        ];
        let min = JRubyVersion::parse("9.4.7.0").unwrap();
        let filtered = retain_releases_gte(&releases, &min);
        let names: Vec<String> = filtered.iter().map(|v| v.to_string()).collect();
        assert_eq!(names, vec!["10.1.0.0", "9.4.15.0", "9.4.7.0"]);
    }

    #[test]
    fn build_title_matches_workflow_run_name() {
        let workflow = include_str!("../../../.github/workflows/build_jruby.yml");
        let run_name = workflow
            .lines()
            .find_map(|line| line.strip_prefix("run-name: \""))
            .unwrap();
        let (prefix, _) = run_name.split_once("${{ inputs.jruby_version }}").unwrap();

        assert_eq!(
            build_title(&JRubyVersion::parse("9.4.7.0").unwrap()),
            format!("{prefix}9.4.7.0")
        );
    }

    #[test]
    fn get_help() {
        insta::assert_snapshot!(shared::help(Args::command(), &[]), @r"
        Check for JRuby releases missing from Heroku S3

        Usage: jruby_release_check [OPTIONS] --gh-token <TOKEN> --output <OUTPUT>

        Options:
              --gh-token <TOKEN>
                  GitHub API token. e.g. `GITHUB_TOKEN=$(gh auth token) <command>` [env: GITHUB_TOKEN]
              --minimum-version <MINIMUM_VERSION>
                  Minimum JRuby version to check (e.g. 9.4.7.0). All releases >= this version will be checked [default: 9.4.7.0]
              --output <OUTPUT>
                  Path to write JSON output file containing versions that need builds
          -h, --help
                  Print help
        ");
    }
}
