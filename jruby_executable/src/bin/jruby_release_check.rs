//! Check for JRuby releases that aren't pushed to S3 yet
//!
//! ```term
//! $ cargo run --bin jruby_release_check -- --help
//! ```

use bullet_stream::global::print;
use clap::Parser;
use fs_err as fs;
use jruby_executable::github_releases::{self, releases_url};
use jruby_executable::jruby_build_properties;
use shared::RubyDownloadVersion;
use shared::github::{GitHubHost, GitHubToken, GitHubTokenArg};
use shared::jruby_version::JRubyKeys;
use shared::s3::{S3Host, s3_head_urls};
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

#[derive(Debug, Clone, Default)]
struct Hosts {
    github: GitHubHost,
    s3_host: S3Host,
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
    host: GitHubHost,
) -> Result<(JRubyVersion, RubyDownloadVersion), Box<dyn Error + Send + Sync>> {
    let stdlib = jruby_build_properties(&version, &gh_token, &host)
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

async fn call(args: Args, hosts: &Hosts) -> Result<(), Vec<Box<dyn Error>>> {
    print::h2("Checking for new JRuby releases");
    print::bullet(format!("Minimum version: {}", args.minimum_version));

    print::h2(format!(
        "Fetching releases from {}",
        releases_url(&hosts.github)
    ));
    // Type erasure at the last responsible moment: upstream code stays strongly
    // typed for as long as it can, and only here -- where many unrelated failures
    // are integrated into one report -- do we collapse them to `dyn Error`. This is
    // erasure, not stringification: the boxed error still carries its source chain;
    // a `String` would throw that away. Text is produced only when we print/return.
    let mut errors: Vec<Box<dyn Error>> = Vec::new();
    let gh_token = &args.github.token;
    let releases = github_releases::fetch_releases(gh_token, &hosts.github)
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
        stdlib_set.spawn(resolve_stdlib_version(
            version,
            gh_token.clone(),
            hosts.github.clone(),
        ));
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
                    .urls(&hosts.s3_host)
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

    let versions_to_build = missing
        .into_iter()
        .filter_map(|url| url_to_version.get(&url).cloned())
        .collect::<BTreeSet<_>>();

    fs::write(
        &args.output,
        &serde_json::to_string_pretty(&versions_to_build).map_err(|e| vec![e.into()])?,
    )
    .map_err(|e| vec![e.into()])?;

    if versions_to_build.is_empty() && errors.is_empty() {
        print::bullet("All checked versions are present on S3");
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

#[tokio::main]
async fn main() {
    let args = Args::parse();
    match call(args, &Hosts::default()).await {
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
    use httpmock::Method::HEAD;
    use httpmock::prelude::*;
    use shared::ALL_ARCHITECTURES;
    use std::str::FromStr;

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

    #[tokio::test(flavor = "multi_thread")]
    async fn lists_versions_missing_from_s3() {
        let server = MockServer::start_async().await;
        let releases = server
            .mock_async(|when, then| {
                when.method(GET)
                    .path("/repos/jruby/jruby/releases")
                    .query_param("per_page", "100");
                then.status(200).body(
                    r#"[
                        {"tag_name": "9.4.6.0", "prerelease": false},
                        {"tag_name": "9.4.8.0", "prerelease": false},
                        {"tag_name": "10.0.0.0", "prerelease": false},
                        {"tag_name": "10.0.1.0", "prerelease": true}
                    ]"#,
                );
            })
            .await;
        let properties_9_4_8_0 = server
            .mock_async(|when, then| {
                when.method(GET)
                    .path("/repos/jruby/jruby/contents/default.build.properties")
                    .query_param("ref", "9.4.8.0");
                then.status(200).body("version.ruby=3.1.4\n");
            })
            .await;
        let properties_10_0_0_0 = server
            .mock_async(|when, then| {
                when.method(GET)
                    .path("/repos/jruby/jruby/contents/default.build.properties")
                    .query_param("ref", "10.0.0.0");
                then.status(200).body("version.ruby=3.4.2\n");
            })
            .await;

        let present_primary = server
            .mock_async(|when, then| {
                when.method(HEAD).path("/jruby/jruby-9.4.8.0.tgz");
                then.status(200);
            })
            .await;
        let present_per_base_image = server
            .mock_async(|when, then| {
                when.method(HEAD)
                    .path_suffix("/ruby-3.1.4-jruby-9.4.8.0.tgz");
                then.status(200);
            })
            .await;
        let missing_primary = server
            .mock_async(|when, then| {
                when.method(HEAD).path("/jruby/jruby-10.0.0.0.tgz");
                then.status(404);
            })
            .await;
        let missing_per_base_image = server
            .mock_async(|when, then| {
                when.method(HEAD)
                    .path_suffix("/ruby-3.4.2-jruby-10.0.0.0.tgz");
                then.status(404);
            })
            .await;

        let dir = tempfile::tempdir().unwrap();
        let output = dir.path().join("output.json");
        let result = shared::silence_print(call(
            Args::parse_from([
                "jruby_release_check",
                "--gh-token=test-token",
                "--minimum-version=9.4.7.0",
                "--output",
                &output.display().to_string(),
            ]),
            &Hosts {
                github: GitHubHost::from_str(server.base_url().as_str()).unwrap(),
                s3_host: S3Host::from_str(server.base_url().as_str()).unwrap(),
            },
        ));
        let errors: Vec<String> = result
            .err()
            .into_iter()
            .flatten()
            .map(|error| error.to_string())
            .collect();

        let per_base_image = BaseImage::all().len() * (1 + ALL_ARCHITECTURES.len());
        assert_eq!(Vec::<String>::new(), errors);
        releases.assert_calls_async(1).await;
        properties_9_4_8_0.assert_calls_async(1).await;
        properties_10_0_0_0.assert_calls_async(1).await;
        present_primary.assert_calls_async(1).await;
        present_per_base_image
            .assert_calls_async(per_base_image)
            .await;
        missing_primary.assert_calls_async(1).await;
        missing_per_base_image
            .assert_calls_async(per_base_image)
            .await;
        insta::assert_snapshot!(fs_err::read_to_string(&output).unwrap(), @r#"
        [
          "10.0.0.0"
        ]
        "#);
    }
}
