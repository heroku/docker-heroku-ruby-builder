use bullet_stream::global::print;
use clap::Parser;
use fs_err as fs;
use shared::build_backoff::{self, BUILD_RUBY_RUNS_URL};
use shared::github::GitHubTokenArg;
use shared::maybe_err::ResultVec;
use shared::ruby_lang::{INDEX_URL, fetch_index, known_versions};
use shared::s3::s3_presence;
use shared::{MajorMinor, RubyDownloadVersion};
use std::collections::BTreeSet;
use std::{error::Error, path::PathBuf};
use tokio::task::JoinSet;
#[derive(Parser, Debug)]
#[command(about = "Check for Ruby releases missing from Heroku S3")]
struct Args {
    #[command(flatten)]
    github: GitHubTokenArg,

    /// Minimum Ruby version to check (e.g. 3.2.0). All releases >= this version will be checked.
    #[arg(long = "minimum-version", default_value_t = shared::MIN_RUBY_VERSION.clone())]
    minimum_version: RubyDownloadVersion,

    /// Path to write JSON output file containing versions that need builds
    #[arg(long = "output", required = true)]
    output: PathBuf,
}

fn version_gte(version: &RubyDownloadVersion, minimum: &RubyDownloadVersion) -> bool {
    let version_tuple = (version.major(), version.minor(), version.patch());
    let minimum_tuple = (minimum.major(), minimum.minor(), minimum.patch());
    version_tuple >= minimum_tuple
}

fn retain_releases_gte<'a>(
    releases: impl IntoIterator<Item = &'a RubyDownloadVersion>,
    minimum: &RubyDownloadVersion,
) -> Vec<RubyDownloadVersion> {
    releases
        .into_iter()
        .filter(|version| version_gte(version, minimum))
        .cloned()
        .collect()
}

async fn check_version_on_s3(
    version: RubyDownloadVersion,
) -> Result<(RubyDownloadVersion, Vec<String>), shared::Error> {
    let missing = s3_presence(|target| version.tar_url(target))
        .await?
        .missing()
        .map(|target| format!("{}/{}", target.base_image, target.arch))
        .collect();
    Ok((version, missing))
}

async fn call(args: Args) -> ResultVec<(), Box<dyn Error>> {
    print::h2("Checking for new Ruby releases");
    print::bullet(format!("Minimum version: {}", args.minimum_version));

    let minimum_major_minor = MajorMinor::from(&args.minimum_version);
    let mut errors: Vec<Box<dyn Error>> = Vec::new();
    print::h2(format!("Fetching releases from {}", *INDEX_URL));
    let releases = match fetch_index().await {
        Ok(body) => {
            let (releases, e) = known_versions(&body, &minimum_major_minor);
            errors.extend(e.into_iter().map(Box::<dyn Error>::from));
            releases
        }
        Err(e) => {
            errors.push(e.into());
            BTreeSet::new()
        }
    };
    print::bullet(format!(
        "Found {} total releases (>= {})",
        releases.len(),
        minimum_major_minor
    ));

    let versions_to_check = retain_releases_gte(&releases, &args.minimum_version);

    print::bullet(format!(
        "Checking {} versions on S3",
        versions_to_check.len()
    ));

    let mut set = JoinSet::new();
    for version in versions_to_check {
        set.spawn(check_version_on_s3(version));
    }

    let mut versions_to_build = Vec::new();
    while let Some(result) = set.join_next().await {
        match result {
            Ok(Ok((version, missing))) => {
                if missing.is_empty() {
                    print::sub_bullet(format!("{version}: all binaries present"));
                } else {
                    print::sub_bullet(format!(
                        "{version}: missing {} combo(s): {}",
                        missing.len(),
                        missing.join(", ")
                    ));
                    versions_to_build.push(version);
                }
            }
            Ok(Err(e)) => errors.push(e.into()),
            Err(e) => errors.push(e.into()),
        }
    }

    if !versions_to_build.is_empty() {
        print::bullet("Checking recent builds for failures");
        match build_backoff::fetch_runs(&BUILD_RUBY_RUNS_URL, &args.github.token).await {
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
                versions_to_build = ready;
            }
            Err(e) => {
                print::warning(format!("Cannot delay recently failed builds: {e}"));
                errors.push(e.into());
            }
        }
    }

    if let Err(error) = serde_json::to_string_pretty(&versions_to_build)
        .map_err(|e| e.into())
        .and_then(|json| fs::write(&args.output, &json).map_err(|e| Box::new(e) as Box<dyn Error>))
    {
        errors.push(error)
    };

    if versions_to_build.is_empty() {
        print::bullet("No versions to build found");
    } else {
        print::h2("Versions needing builds");
        for version in &versions_to_build {
            print::sub_bullet(format!("{version}"));
        }
    }
    errors.into_iter().map(Result::Err).collect()
}

/// The `run-name` of `build_ruby.yml` for `base_image: all`, without a dry run.
fn build_title(version: &RubyDownloadVersion) -> String {
    format!("Build and upload Ruby {version}")
}

#[tokio::main]
async fn main() {
    let args = Args::parse();
    let errors: Vec<_> = call(args)
        .await
        .into_iter()
        .filter_map(Result::err)
        .collect();

    if errors.is_empty() {
        print::bullet("done");
    } else {
        print::error("❌ Failed ❌");
        for error in &errors {
            print::bullet(error.to_string());
        }
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn test_version_gte() {
        let min = RubyDownloadVersion::new("3.2.0").unwrap();
        assert!(version_gte(
            &RubyDownloadVersion::new("3.2.0").unwrap(),
            &min
        ));
        assert!(version_gte(
            &RubyDownloadVersion::new("3.3.7").unwrap(),
            &min
        ));
        assert!(version_gte(
            &RubyDownloadVersion::new("4.0.0").unwrap(),
            &min
        ));
        assert!(!version_gte(
            &RubyDownloadVersion::new("3.1.9").unwrap(),
            &min
        ));
        assert!(!version_gte(
            &RubyDownloadVersion::new("2.7.8").unwrap(),
            &min
        ));
    }

    #[test]
    fn test_version_gte_prerelease() {
        let min = RubyDownloadVersion::new("3.4.0").unwrap();
        assert!(version_gte(
            &RubyDownloadVersion::new("3.4.0-preview1").unwrap(),
            &min
        ));
        assert!(!version_gte(
            &RubyDownloadVersion::new("3.3.9").unwrap(),
            &min
        ));
    }

    #[test]
    fn test_retain_releases_gte() {
        let releases = vec![
            RubyDownloadVersion::new("3.4.1").unwrap(),
            RubyDownloadVersion::new("3.3.7").unwrap(),
            RubyDownloadVersion::new("3.2.0").unwrap(),
            RubyDownloadVersion::new("3.1.5").unwrap(),
            RubyDownloadVersion::new("2.7.8").unwrap(),
        ];
        let min = RubyDownloadVersion::new("3.2.0").unwrap();
        let filtered = retain_releases_gte(&releases, &min);
        let names: Vec<String> = filtered.iter().map(|v| v.to_string()).collect();
        assert_eq!(vec!["3.4.1", "3.3.7", "3.2.0"], names);
    }

    #[test]
    fn build_title_matches_workflow_run_name() {
        let workflow = include_str!("../../../.github/workflows/build_ruby.yml");
        let run_name = workflow
            .lines()
            .find_map(|line| line.strip_prefix("run-name: \""))
            .unwrap();
        let (prefix, _) = run_name.split_once("${{ inputs.ruby_version }}").unwrap();

        assert_eq!(
            build_title(&RubyDownloadVersion::new("3.4.1").unwrap()),
            format!("{prefix}3.4.1")
        );
    }

    #[test]
    fn get_help() {
        insta::assert_snapshot!(shared::help(Args::command(), &[]), @r"
        Check for Ruby releases missing from Heroku S3

        Usage: ruby_release_check [OPTIONS] --gh-token <TOKEN> --output <OUTPUT>

        Options:
              --gh-token <TOKEN>
                  GitHub API token. e.g. `GITHUB_TOKEN=$(gh auth token) <command>` [env: GITHUB_TOKEN]
              --minimum-version <MINIMUM_VERSION>
                  Minimum Ruby version to check (e.g. 3.2.0). All releases >= this version will be checked [default: 3.2.1]
              --output <OUTPUT>
                  Path to write JSON output file containing versions that need builds
          -h, --help
                  Print help
        ");
    }
}
