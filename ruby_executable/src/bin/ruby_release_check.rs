use bullet_stream::global::print;
use clap::Parser;
use fs_err as fs;
use reqwest::Url;
use shared::maybe_err::ResultVec;
use shared::ruby_lang::{RubyLangHost, known_versions};
use shared::s3::{S3Host, s3_presence};
use shared::{MajorMinor, RubyDownloadVersion};
use std::collections::BTreeSet;
use std::{error::Error, path::PathBuf};
use tokio::task::JoinSet;

#[derive(Parser, Debug)]
#[command(about = "Check for Ruby releases missing from Heroku S3")]
struct Args {
    /// Minimum Ruby version to check (e.g. 3.2.0). All releases >= this version will be checked.
    #[arg(long = "minimum-version", default_value_t = shared::MIN_RUBY_VERSION.clone())]
    minimum_version: RubyDownloadVersion,

    /// Path to write JSON output file containing versions that need builds
    #[arg(long = "output", required = true)]
    output: PathBuf,
}

/// Where [`call`] sends its HTTP requests. `None` uses the production host.
#[derive(Debug, Clone, Default)]
struct Hosts {
    ruby_index: RubyLangHost,
    s3: S3Host,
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
    host: Option<Url>,
) -> Result<(RubyDownloadVersion, Vec<String>), shared::Error> {
    let missing = s3_presence(|target| version.tar_url(target, host.as_ref()))
        .await?
        .missing()
        .map(|target| format!("{}/{}", target.base_image, target.arch))
        .collect();
    Ok((version, missing))
}

async fn call(args: Args, hosts: &Hosts) -> ResultVec<(), Box<dyn Error>> {
    print::h2("Checking for new Ruby releases");
    print::bullet(format!("Minimum version: {}", args.minimum_version));

    let minimum_major_minor = MajorMinor::from(&args.minimum_version);
    let mut errors: Vec<Box<dyn Error>> = Vec::new();
    print::h2(format!(
        "Fetching releases from {}",
        hosts.ruby_index.index_url()
    ));

    let releases = match hosts.ruby_index.fetch_index().await {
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
        set.spawn(check_version_on_s3(
            version,
            Some(hosts.s3.host_url().to_owned()),
        ));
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

#[tokio::main]
async fn main() {
    let args = Args::parse();
    let errors: Vec<_> = call(args, &Hosts::default())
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
    use httpmock::Method::HEAD;
    use httpmock::prelude::*;
    use shared::build_matrix;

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
    fn get_help() {
        insta::assert_snapshot!(shared::help(Args::command(), &[]), @r"
        Check for Ruby releases missing from Heroku S3

        Usage: ruby_release_check [OPTIONS] --output <OUTPUT>

        Options:
              --minimum-version <MINIMUM_VERSION>
                  Minimum Ruby version to check (e.g. 3.2.0). All releases >= this version will be checked [default: 3.2.1]
              --output <OUTPUT>
                  Path to write JSON output file containing versions that need builds
          -h, --help
                  Print help
        ");
    }

    #[tokio::test]
    async fn lists_versions_missing_from_s3() {
        let server = MockServer::start_async().await;
        let index = server
                    .mock_async(|when, then| {
                        when.method(GET).path("/pub/ruby/index.txt");
                        then.status(200).body(indoc::indoc! {"
                            name\turl\tsha1\tsha256\tsha512
                            ruby-3.3.9\thttps://cache.ruby-lang.org/pub/ruby/3.3/ruby-3.3.9.tar.gz\t-\t-\t-
                            ruby-3.4.1\thttps://cache.ruby-lang.org/pub/ruby/3.4/ruby-3.4.1.tar.gz\t-\t-\t-
                            ruby-3.4.2\thttps://cache.ruby-lang.org/pub/ruby/3.4/ruby-3.4.2.tar.gz\t-\t-\t-
                        "});
                    })
                    .await;

        let present = server
            .mock_async(|when, then| {
                when.method(HEAD).path_suffix("/ruby-3.4.1.tgz");
                then.status(200);
            })
            .await;
        let missing = server
            .mock_async(|when, then| {
                when.method(HEAD).path_suffix("/ruby-3.4.2.tgz");
                then.status(404);
            })
            .await;

        let dir = tempfile::tempdir().unwrap();
        let output = dir.path().join("output.json");
        let errors: Vec<_> = call(
            Args::parse_from([
                "ruby_release_check",
                "--minimum-version=3.4.0",
                "--output",
                &output.display().to_string(),
            ]),
            &Hosts {
                // Some(parse_url(&server.url("/pub/ruby/index.txt")).unwrap())
                ruby_index: RubyLangHost::try_from(server.url("").as_str()).unwrap(),
                s3: S3Host::try_from(server.base_url().as_ref()).unwrap(),
            },
        )
        .await
        .into_iter()
        .filter_map(Result::err)
        .map(|error| error.to_string())
        .collect();

        assert_eq!(Vec::<String>::new(), errors);
        index.assert_calls_async(1).await;
        present.assert_calls_async(build_matrix().len()).await;
        missing.assert_calls_async(build_matrix().len()).await;
        insta::assert_snapshot!(fs_err::read_to_string(&output).unwrap(), @r#"
                [
                  "3.4.2"
                ]
                "#);
    }
}
