use bullet_stream::global::print;
use chrono::DateTime;
use chrono::Utc;
use clap::builder::BoolValueParser;
use clap::builder::TypedValueParser;
use clap::{ArgAction, Parser};
use fs_err as fs;
use jruby_executable::{github_releases, jruby_build_properties};
use shared::github::{GitHubHost, GitHubToken, GitHubTokenArg};
use shared::inventory::{
    RubyArtifact, RubyInventory, download_sha7_artifact, last_modified, version_target,
};
use shared::jruby_version::JRubyKeys;
use shared::ruby_lang::{RubyLangHost, known_versions};
use shared::s3::{S3Host, s3_url_exists};
use shared::{BuildTarget, JRubyVersion, MajorMinor, NonEmpty, RubyDownloadVersion, build_matrix};
use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use url::Url;

/// Updates an inventory file to match the artifacts on Heroku S3
#[derive(Parser, Debug)]
struct Args {
    /// Regenerate all version checksums.
    #[arg(long, action = ArgAction::SetTrue, value_parser = BoolValueParser::new().map(RebuildChecksums))]
    rebuild_checksums: RebuildChecksums,

    /// Path to the ruby inventory.
    #[arg(long, default_value = "ruby_inventory.toml")]
    ruby_inventory: PathBuf,

    /// Path to the jruby inventory.
    #[arg(long, default_value = "jruby_inventory.toml")]
    jruby_inventory: PathBuf,

    /// Minimum Ruby version to check (e.g. 3.2.0). All releases >= this version will be synced.
    #[arg(long = "min-ruby-version", default_value_t = shared::MIN_RUBY_VERSION.clone())]
    min_ruby_version: RubyDownloadVersion,

    /// Minimum JRuby version to check (e.g. 9.4.7.0). All releases >= this version will be synced.
    #[arg(long = "min-jruby-version", default_value_t = shared::MIN_JRUBY_VERSION.clone())]
    min_jruby_version: JRubyVersion,

    #[command(flatten)]
    github: GitHubTokenArg,
}

#[derive(Debug, Eq, PartialEq, Clone, Copy)]
struct RebuildChecksums(bool);

#[derive(Debug, Clone, Default)]
struct Hosts {
    ruby_index: RubyLangHost,
    s3_host: S3Host,
    github: GitHubHost,
}

async fn call(args: &Args, hosts: &Hosts) -> Result<(), NonEmpty<Box<dyn Error>>> {
    print::h1("Syncing inventory");
    let mut errors = Vec::new();

    let banner = format!("Ruby inventory `{}`", args.ruby_inventory.display());
    print::h2(&banner);
    if let Err(e) = ruby_call(
        &args.ruby_inventory,
        &args.min_ruby_version,
        args.rebuild_checksums,
        hosts,
    )
    .await
    {
        errors.push(format!("❌ {banner} errors ❌",).into());
        errors.extend(e);
    }

    let banner = format!("JRuby inventory `{}`", args.jruby_inventory.display());
    print::h2(&banner);
    if let Err(e) = jruby_call(
        &args.jruby_inventory,
        &args.min_jruby_version,
        &args.github.token,
        args.rebuild_checksums,
        hosts,
    )
    .await
    {
        errors.push(format!("❌ {banner} errors ❌",).into());
        errors.extend(e);
    }

    if let Ok(e) = NonEmpty::try_from(errors) {
        Err(e)
    } else {
        Ok(())
    }
}

fn ruby_builds_to_sync(
    releases: impl IntoIterator<Item = RubyDownloadVersion>,
    held: BTreeSet<(RubyDownloadVersion, BuildTarget)>,
    min_ruby: &RubyDownloadVersion,
    rebuild_checksums: RebuildChecksums,
) -> BTreeSet<(RubyDownloadVersion, BuildTarget)> {
    let mut desired = BTreeSet::new();
    let targets = build_matrix();
    for version in releases.into_iter().filter(|version| version >= min_ruby) {
        for target in &targets {
            desired.insert((version.clone(), target.clone()));
        }
    }

    match rebuild_checksums {
        RebuildChecksums(true) => desired.extend(held),
        RebuildChecksums(false) => desired.retain(|build| !held.contains(build)),
    }
    desired
}

/// Returns the last modified time for a given version/target
async fn ruby_last_modified(
    builds: &BTreeSet<(RubyDownloadVersion, BuildTarget)>,
    s3_host: &S3Host,
) -> (
    BTreeMap<(RubyDownloadVersion, BuildTarget), DateTime<Utc>>,
    Vec<Box<dyn Error>>,
) {
    let mut set = JoinSet::new();
    for (version, target) in builds.iter().cloned() {
        let url = version.tar_url(&target, Some(s3_host.host_url()));
        set.spawn(async move {
            let Some(headers) = s3_url_exists(url.clone()).await? else {
                return Ok(None);
            };
            let time = last_modified(&url, &headers)?;
            Ok::<_, Box<dyn Error + Send + Sync>>(Some(((version, target), time)))
        });
    }

    let mut errors: Vec<Box<dyn Error>> = Vec::new();
    let found = set
        .join_all()
        .await
        .into_iter()
        .filter_map(|result| result.map_err(|error| errors.push(error)).ok())
        .flatten()
        .collect();
    (found, errors)
}

async fn ruby_call(
    ruby_inventory: &Path,
    min_ruby: &RubyDownloadVersion,
    rebuild_checksums: RebuildChecksums,
    hosts: &Hosts,
) -> Result<(), NonEmpty<Box<dyn Error>>> {
    let mut errors: Vec<Box<dyn Error>> = Vec::new();
    let mut inventory: RubyInventory = read_inventory(ruby_inventory, &hosts.s3_host)?;

    let held: BTreeMap<(RubyDownloadVersion, BuildTarget), DateTime<Utc>> =
        version_target(&inventory).map_err(|errors| errors.map(Box::<dyn Error>::from))?;

    let minimum_major_minor = MajorMinor::from(min_ruby);
    print::bullet(format!(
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

    print::bullet("Checking stale builds");
    let (found, last_modified_errors) =
        ruby_last_modified(&held.keys().cloned().collect(), &hosts.s3_host).await;
    errors.extend(last_modified_errors);
    let stale: BTreeSet<(RubyDownloadVersion, BuildTarget)> = held
        .iter()
        .filter(|(key, held_at)| found.get(*key).is_some_and(|found_at| found_at != *held_at))
        .map(|(key, _)| key.clone())
        .collect();

    for (version, target) in &stale {
        print::sub_bullet(format!(
            "Stale `{}`",
            version.tar_url(target, Some(hosts.s3_host.host_url()))
        ));
    }

    let mut builds_to_sync = ruby_builds_to_sync(
        releases,
        held.into_keys().collect(),
        min_ruby,
        rebuild_checksums,
    );
    builds_to_sync.extend(stale);

    print::bullet(format!("Syncing {} total builds", builds_to_sync.len()));

    let (added, mut not_built) = {
        // Download isn't CPU bound but checksum generation is
        let limit = std::thread::available_parallelism().map_or(4, NonZeroUsize::get);
        let permits = Arc::new(Semaphore::new(limit));

        let mut set = JoinSet::new();
        for (version, target) in builds_to_sync {
            let permits = Arc::clone(&permits);
            let url = version.tar_url(&target, Some(hosts.s3_host.host_url()));
            let s3_host = hosts.s3_host.clone();
            set.spawn(async move {
                let _permit = permits.acquire_owned().await?;
                let download = if s3_url_exists(url.clone()).await?.is_some() {
                    Download::Added(
                        download_sha7_artifact(&url, &(&version).into(), target, &s3_host).await?,
                    )
                } else {
                    Download::NotBuilt(url)
                };
                Ok::<_, Box<dyn Error + Send + Sync>>(download)
            });
        }

        let mut added = Vec::new();
        let mut not_built = Vec::new();
        while let Some(joined) = set.join_next().await {
            match joined {
                Ok(Ok(Download::Added(artifact))) => added.push(artifact),
                Ok(Ok(Download::NotBuilt(url))) => not_built.push(url),
                Ok(Err(error)) => errors.push(error),
                Err(error) => errors.push(error.into()),
            }
        }
        (added, not_built)
    };

    not_built.sort();
    for url in not_built {
        print::sub_bullet(format!("Skipping `{url}`, not on S3 yet"));
    }

    for artifact in added {
        print::sub_bullet(format!("Adding `{}`", artifact.url));
        inventory.insert(artifact);
    }

    print::bullet("Writing inventory to disk");
    if let Err(error) = fs::write(ruby_inventory, inventory.to_string()) {
        errors.push(error.into());
    }

    if let Ok(e) = NonEmpty::try_from(errors) {
        Err(e)
    } else {
        Ok(())
    }
}

enum Download {
    Added(RubyArtifact),
    NotBuilt(Url),
}

fn jruby_builds_to_sync(
    releases: Vec<JRubyVersion>,
    held: BTreeSet<(JRubyVersion, BuildTarget)>,
    min_jruby: &JRubyVersion,
    rebuild_checksums: RebuildChecksums,
) -> BTreeSet<(JRubyVersion, BuildTarget)> {
    let mut desired = BTreeSet::new();
    let targets = build_matrix();
    for version in releases.into_iter().filter(|version| version >= min_jruby) {
        for target in &targets {
            desired.insert((version.clone(), target.clone()));
        }
    }

    match rebuild_checksums {
        RebuildChecksums(true) => desired.extend(held),
        RebuildChecksums(false) => desired.retain(|build| !held.contains(build)),
    }
    desired
}

/// Returns the last modified time for a given version/target
async fn jruby_last_modified(
    builds: &BTreeSet<(JRubyVersion, BuildTarget)>,
    gh_token: &GitHubToken,
    hosts: &Hosts,
) -> (
    BTreeMap<(JRubyVersion, BuildTarget), DateTime<Utc>>,
    Vec<Box<dyn Error>>,
) {
    let mut errors: Vec<Box<dyn Error>> = Vec::new();
    let mut builds_by_version: BTreeMap<JRubyVersion, Vec<BuildTarget>> = BTreeMap::new();
    for (version, target) in builds.iter().cloned() {
        builds_by_version.entry(version).or_default().push(target);
    }

    let mut set = JoinSet::new();
    for (version, targets) in builds_by_version {
        let stdlib = match jruby_build_properties(&version, gh_token, &hosts.github)
            .await
            .and_then(|props| props.ruby_stdlib_version())
        {
            Ok(stdlib) => stdlib,
            Err(error) => {
                errors.push(error.into());
                continue;
            }
        };

        for target in targets {
            let url =
                JRubyKeys::new(&version, &stdlib, &target.base_image).primary_url(&hosts.s3_host);
            let version = version.clone();
            set.spawn(async move {
                let Some(headers) = s3_url_exists(url.clone()).await? else {
                    return Ok(None);
                };
                let time = last_modified(&url, &headers)?;
                Ok::<_, Box<dyn Error + Send + Sync>>(Some(((version, target), time)))
            });
        }
    }

    let found = set
        .join_all()
        .await
        .into_iter()
        .filter_map(|result| result.map_err(|error| errors.push(error)).ok())
        .flatten()
        .collect();
    (found, errors)
}

async fn jruby_call(
    jruby_inventory: &Path,
    min_jruby: &JRubyVersion,
    gh_token: &GitHubToken,
    rebuild_checksums: RebuildChecksums,
    hosts: &Hosts,
) -> Result<(), NonEmpty<Box<dyn Error>>> {
    let mut errors: Vec<Box<dyn Error>> = Vec::new();
    let mut inventory = read_inventory(jruby_inventory, &hosts.s3_host)?;
    let held: BTreeMap<(JRubyVersion, BuildTarget), DateTime<Utc>> =
        version_target(&inventory).map_err(|errors| errors.map(Box::<dyn Error>::from))?;

    print::bullet("Fetching releases");
    let releases = github_releases::fetch_releases(gh_token, &hosts.github)
        .await
        .unwrap_drain_errs(&mut errors);
    print::bullet(format!("Found {} total releases", releases.len()));

    print::bullet("Checking stale builds");
    let (found, last_modified_errors) =
        jruby_last_modified(&held.keys().cloned().collect(), gh_token, hosts).await;
    errors.extend(last_modified_errors);
    let stale: BTreeSet<(JRubyVersion, BuildTarget)> = held
        .iter()
        .filter(|(key, held_at)| found.get(*key).is_some_and(|found_at| found_at != *held_at))
        .map(|(key, _)| key.clone())
        .collect();

    for (version, target) in &stale {
        print::sub_bullet(format!("Stale {version} for {}", target.base_image));
    }

    let mut builds_to_sync = jruby_builds_to_sync(
        releases,
        held.into_keys().collect(),
        min_jruby,
        rebuild_checksums,
    );
    builds_to_sync.extend(stale);

    print::bullet(format!("Syncing {} total builds", builds_to_sync.len()));

    let mut builds_by_version: BTreeMap<JRubyVersion, Vec<BuildTarget>> = BTreeMap::new();
    for (version, target) in builds_to_sync {
        builds_by_version.entry(version).or_default().push(target);
    }

    let (added, mut not_built) = {
        // Download isn't CPU bound but checksum generation is
        let limit = std::thread::available_parallelism().map_or(4, NonZeroUsize::get);
        let permits = Arc::new(Semaphore::new(limit));

        let mut set = JoinSet::new();
        for (version, targets) in builds_by_version {
            let stdlib = match jruby_build_properties(&version, gh_token, &hosts.github)
                .await
                .and_then(|props| props.ruby_stdlib_version())
            {
                Ok(stdlib) => stdlib,
                Err(error) => {
                    errors.push(error.into());
                    continue;
                }
            };

            for target in targets {
                let permits = Arc::clone(&permits);
                let url = JRubyKeys::new(&version, &stdlib, &target.base_image)
                    .primary_url(&hosts.s3_host);
                let version = version.clone();
                let s3_host = hosts.s3_host.clone();
                set.spawn(async move {
                    let _permit = permits.acquire_owned().await?;
                    let download = if s3_url_exists(url.clone()).await?.is_some() {
                        Download::Added(
                            download_sha7_artifact(&url, &(&version).into(), target, &s3_host)
                                .await?,
                        )
                    } else {
                        Download::NotBuilt(url)
                    };
                    Ok::<_, Box<dyn Error + Send + Sync>>(download)
                });
            }
        }

        let mut added = Vec::new();
        let mut not_built = Vec::new();
        while let Some(joined) = set.join_next().await {
            match joined {
                Ok(Ok(Download::Added(artifact))) => added.push(artifact),
                Ok(Ok(Download::NotBuilt(url))) => not_built.push(url),
                Ok(Err(error)) => errors.push(error),
                Err(error) => errors.push(error.into()),
            }
        }
        (added, not_built)
    };

    not_built.sort();
    for url in not_built {
        print::sub_bullet(format!("Skipping `{url}`, not on S3 yet"));
    }

    for artifact in added {
        print::sub_bullet(format!("Adding `{}`", artifact.url));
        inventory.insert(artifact);
    }

    print::bullet("Writing inventory to disk");
    if let Err(error) = fs::write(jruby_inventory, inventory.to_string()) {
        errors.push(error.into());
    }

    if let Ok(e) = NonEmpty::try_from(errors) {
        Err(e)
    } else {
        Ok(())
    }
}

fn read_inventory(
    path: &Path,
    s3_host: &S3Host,
) -> Result<RubyInventory, NonEmpty<Box<dyn Error>>> {
    fs::read_to_string(path)
        .map_err(Box::<dyn Error>::from)
        .and_then(|contents| {
            RubyInventory::parse(&contents, s3_host).map_err(Box::<dyn Error>::from)
        })
        .map_err(NonEmpty::new)
}

#[tokio::main]
async fn main() {
    let args = Args::parse();
    if let Err(errors) = call(&args, &Hosts::default()).await {
        print::error("❌ Command Failed ❌");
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

    fn ruby(s: &str) -> RubyDownloadVersion {
        RubyDownloadVersion::new(s).unwrap()
    }

    fn ruby_builds(versions: &[&str]) -> BTreeSet<(RubyDownloadVersion, BuildTarget)> {
        versions
            .iter()
            .flat_map(|v| build_matrix().into_iter().map(|target| (ruby(v), target)))
            .collect()
    }

    #[test]
    fn builds_to_sync_skips_held_and_old_releases() {
        let releases = vec![ruby("3.1.0"), ruby("3.2.0"), ruby("3.3.0"), ruby("3.4.0")];
        let held = ruby_builds(&["3.3.0"]);

        let builds_to_sync =
            ruby_builds_to_sync(releases, held, &ruby("3.2.0"), RebuildChecksums(false));

        assert_eq!(builds_to_sync, ruby_builds(&["3.2.0", "3.4.0"]));
    }

    #[test]
    fn builds_to_sync_includes_every_held_build_on_rebuild() {
        let releases = vec![ruby("3.3.0"), ruby("3.4.0")];
        let held = ruby_builds(&["3.1.0", "3.3.0"]);

        let builds_to_sync =
            ruby_builds_to_sync(releases, held, &ruby("3.2.0"), RebuildChecksums(true));

        assert_eq!(builds_to_sync, ruby_builds(&["3.1.0", "3.3.0", "3.4.0"]));
    }

    fn jruby(s: &str) -> JRubyVersion {
        JRubyVersion::parse(s).unwrap()
    }

    fn jruby_builds(versions: &[&str]) -> BTreeSet<(JRubyVersion, BuildTarget)> {
        versions
            .iter()
            .flat_map(|v| build_matrix().into_iter().map(|target| (jruby(v), target)))
            .collect()
    }

    #[test]
    fn jruby_builds_to_sync_skips_held_and_old_releases() {
        let releases = vec![
            jruby("9.4.6.0"),
            jruby("9.4.7.0"),
            jruby("9.4.8.0"),
            jruby("10.0.0.0"),
        ];
        let held = jruby_builds(&["9.4.8.0"]);

        let builds_to_sync =
            jruby_builds_to_sync(releases, held, &jruby("9.4.7.0"), RebuildChecksums(false));

        assert_eq!(builds_to_sync, jruby_builds(&["9.4.7.0", "10.0.0.0"]));
    }

    #[test]
    fn jruby_builds_to_sync_includes_every_held_build_on_rebuild() {
        let releases = vec![jruby("9.4.8.0"), jruby("10.0.0.0")];
        let held = jruby_builds(&["9.4.6.0", "9.4.8.0"]);

        let builds_to_sync =
            jruby_builds_to_sync(releases, held, &jruby("9.4.7.0"), RebuildChecksums(true));

        assert_eq!(
            builds_to_sync,
            jruby_builds(&["9.4.6.0", "9.4.8.0", "10.0.0.0"])
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn adds_ruby_builds_found_on_s3() {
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
        let download = server
            .mock_async(|when, then| {
                when.method(GET).path_suffix("/ruby-3.4.1.tgz");
                then.status(200)
                    .header("Last-Modified", "Wed, 16 Dec 2026 12:00:00 GMT")
                    .body("ruby-3.4.1");
            })
            .await;
        let sha7 = server
            .mock_async(|when, then| {
                when.method(HEAD).path_suffix("/ruby-3.4.1-dcb330b.tgz");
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
        let inventory = dir.path().join("ruby_inventory.toml");
        fs::write(&inventory, "artifacts = []").unwrap();

        let result = shared::silence_print(ruby_call(
            &inventory,
            &ruby("3.4.0"),
            RebuildChecksums(false),
            &Hosts {
                ruby_index: RubyLangHost::try_from(server.base_url().as_str()).unwrap(),
                s3_host: S3Host::try_from(server.base_url().as_str()).unwrap(),
                github: GitHubHost::try_from(server.base_url().as_str()).unwrap(),
            },
        ));
        let errors: Vec<String> = result
            .err()
            .into_iter()
            .flatten()
            .map(|error| error.to_string())
            .collect();

        assert_eq!(Vec::<String>::new(), errors);
        index.assert_calls_async(1).await;
        present.assert_calls_async(build_matrix().len()).await;
        download.assert_calls_async(build_matrix().len()).await;
        sha7.assert_calls_async(build_matrix().len()).await;
        missing.assert_calls_async(build_matrix().len()).await;
        insta::assert_snapshot!(
            fs::read_to_string(&inventory)
                .unwrap()
                .replace(server.base_url().as_str(), "[S3_HOST]"),
            @r#"
        [[artifacts]]
        version = "3.4.1"
        os = "linux"
        arch = "amd64"
        url = "[S3_HOST]/heroku-22/amd64/ruby-3.4.1-dcb330b.tgz"
        checksum = "sha256:dcb330b7807128424097fb87446ea4500856aa135bc7c3f414ab0143b104f1f7"

        [artifacts.metadata]
        timestamp = "2026-12-16T12:00:00Z"
        distro_version = "22.04"

        [[artifacts]]
        version = "3.4.1"
        os = "linux"
        arch = "amd64"
        url = "[S3_HOST]/heroku-24/amd64/ruby-3.4.1-dcb330b.tgz"
        checksum = "sha256:dcb330b7807128424097fb87446ea4500856aa135bc7c3f414ab0143b104f1f7"

        [artifacts.metadata]
        timestamp = "2026-12-16T12:00:00Z"
        distro_version = "24.04"

        [[artifacts]]
        version = "3.4.1"
        os = "linux"
        arch = "arm64"
        url = "[S3_HOST]/heroku-24/arm64/ruby-3.4.1-dcb330b.tgz"
        checksum = "sha256:dcb330b7807128424097fb87446ea4500856aa135bc7c3f414ab0143b104f1f7"

        [artifacts.metadata]
        timestamp = "2026-12-16T12:00:00Z"
        distro_version = "24.04"

        [[artifacts]]
        version = "3.4.1"
        os = "linux"
        arch = "amd64"
        url = "[S3_HOST]/heroku-26/amd64/ruby-3.4.1-dcb330b.tgz"
        checksum = "sha256:dcb330b7807128424097fb87446ea4500856aa135bc7c3f414ab0143b104f1f7"

        [artifacts.metadata]
        timestamp = "2026-12-16T12:00:00Z"
        distro_version = "26.04"

        [[artifacts]]
        version = "3.4.1"
        os = "linux"
        arch = "arm64"
        url = "[S3_HOST]/heroku-26/arm64/ruby-3.4.1-dcb330b.tgz"
        checksum = "sha256:dcb330b7807128424097fb87446ea4500856aa135bc7c3f414ab0143b104f1f7"

        [artifacts.metadata]
        timestamp = "2026-12-16T12:00:00Z"
        distro_version = "26.04"
        "#
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn adds_jruby_builds_found_on_s3() {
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

        let present = server
            .mock_async(|when, then| {
                when.method(HEAD).path("/jruby/jruby-9.4.8.0.tgz");
                then.status(200);
            })
            .await;
        let download = server
            .mock_async(|when, then| {
                when.method(GET).path("/jruby/jruby-9.4.8.0.tgz");
                then.status(200)
                    .header("Last-Modified", "Wed, 16 Dec 2026 12:00:00 GMT")
                    .body("jruby-9.4.8.0");
            })
            .await;
        let sha7 = server
            .mock_async(|when, then| {
                when.method(HEAD).path("/jruby/jruby-9.4.8.0-52b5716.tgz");
                then.status(200);
            })
            .await;
        let missing = server
            .mock_async(|when, then| {
                when.method(HEAD).path("/jruby/jruby-10.0.0.0.tgz");
                then.status(404);
            })
            .await;

        let dir = tempfile::tempdir().unwrap();
        let inventory = dir.path().join("jruby_inventory.toml");
        fs::write(&inventory, "artifacts = []").unwrap();

        let result = shared::silence_print(jruby_call(
            &inventory,
            &jruby("9.4.7.0"),
            &GitHubToken::try_from("test-token").unwrap(),
            RebuildChecksums(false),
            &Hosts {
                ruby_index: RubyLangHost::try_from(server.base_url().as_str()).unwrap(),
                s3_host: S3Host::try_from(server.base_url().as_str()).unwrap(),
                github: GitHubHost::try_from(server.base_url().as_str()).unwrap(),
            },
        ));
        let errors: Vec<String> = result
            .err()
            .into_iter()
            .flatten()
            .map(|error| error.to_string())
            .collect();

        assert_eq!(Vec::<String>::new(), errors);
        releases.assert_calls_async(1).await;
        properties_9_4_8_0.assert_calls_async(1).await;
        properties_10_0_0_0.assert_calls_async(1).await;
        present.assert_calls_async(build_matrix().len()).await;
        download.assert_calls_async(build_matrix().len()).await;
        sha7.assert_calls_async(build_matrix().len()).await;
        missing.assert_calls_async(build_matrix().len()).await;
        insta::assert_snapshot!(
            fs::read_to_string(&inventory)
                .unwrap()
                .replace(server.base_url().as_str(), "[S3_HOST]"),
            @r#"
        [[artifacts]]
        version = "9.4.8.0"
        os = "linux"
        arch = "amd64"
        url = "[S3_HOST]/jruby/jruby-9.4.8.0-52b5716.tgz"
        checksum = "sha256:52b571611dc951343f3e98e0281b52aeec3202f7bea94d8a947cdf9ca61246c4"

        [artifacts.metadata]
        timestamp = "2026-12-16T12:00:00Z"
        distro_version = "22.04"

        [[artifacts]]
        version = "9.4.8.0"
        os = "linux"
        arch = "amd64"
        url = "[S3_HOST]/jruby/jruby-9.4.8.0-52b5716.tgz"
        checksum = "sha256:52b571611dc951343f3e98e0281b52aeec3202f7bea94d8a947cdf9ca61246c4"

        [artifacts.metadata]
        timestamp = "2026-12-16T12:00:00Z"
        distro_version = "24.04"

        [[artifacts]]
        version = "9.4.8.0"
        os = "linux"
        arch = "arm64"
        url = "[S3_HOST]/jruby/jruby-9.4.8.0-52b5716.tgz"
        checksum = "sha256:52b571611dc951343f3e98e0281b52aeec3202f7bea94d8a947cdf9ca61246c4"

        [artifacts.metadata]
        timestamp = "2026-12-16T12:00:00Z"
        distro_version = "24.04"

        [[artifacts]]
        version = "9.4.8.0"
        os = "linux"
        arch = "amd64"
        url = "[S3_HOST]/jruby/jruby-9.4.8.0-52b5716.tgz"
        checksum = "sha256:52b571611dc951343f3e98e0281b52aeec3202f7bea94d8a947cdf9ca61246c4"

        [artifacts.metadata]
        timestamp = "2026-12-16T12:00:00Z"
        distro_version = "26.04"

        [[artifacts]]
        version = "9.4.8.0"
        os = "linux"
        arch = "arm64"
        url = "[S3_HOST]/jruby/jruby-9.4.8.0-52b5716.tgz"
        checksum = "sha256:52b571611dc951343f3e98e0281b52aeec3202f7bea94d8a947cdf9ca61246c4"

        [artifacts.metadata]
        timestamp = "2026-12-16T12:00:00Z"
        distro_version = "26.04"
        "#
        );
    }

    #[test]
    fn get_help() {
        insta::assert_snapshot!(shared::help(Args::command(), &[]), @r"
        Updates an inventory file to match the artifacts on Heroku S3

        Usage: inventory_sync [OPTIONS] --gh-token <TOKEN>

        Options:
              --rebuild-checksums
                  Regenerate all version checksums
              --ruby-inventory <RUBY_INVENTORY>
                  Path to the ruby inventory [default: ruby_inventory.toml]
              --jruby-inventory <JRUBY_INVENTORY>
                  Path to the jruby inventory [default: jruby_inventory.toml]
              --min-ruby-version <MIN_RUBY_VERSION>
                  Minimum Ruby version to check (e.g. 3.2.0). All releases >= this version will be synced [default: 3.2.1]
              --min-jruby-version <MIN_JRUBY_VERSION>
                  Minimum JRuby version to check (e.g. 9.4.7.0). All releases >= this version will be synced [default: 9.4.7.0]
              --gh-token <TOKEN>
                  GitHub API token. e.g. `GITHUB_TOKEN=$(gh auth token) <command>` [env: GITHUB_TOKEN]
          -h, --help
                  Print help
        ");
    }
}
