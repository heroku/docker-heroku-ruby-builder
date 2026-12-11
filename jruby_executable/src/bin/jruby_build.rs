use bullet_stream::{global::print, style};
use clap::Parser;
use fs_err::{self as fs, PathExt};
use indoc::formatdoc;
use jruby_executable::jruby_build_properties;
use shared::github::GitHubTokenArg;
use shared::inventory::checksum_from_path;
use shared::jruby_version::JRubyKeys;
use shared::s3::s3_url_exists;
use shared::{
    BaseImage, BuildStatus, TarDownloadPath, download_tar, tar_dir_to_file, untar_to_dir,
    write_job_metadata,
};
use shared::{JRubyVersion, parse_url};
use std::convert::From;
use std::error::Error;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::Instant;

#[derive(clap::ValueEnum, Clone, Debug)]
enum OnConflict {
    Skip,
    Overwrite,
}

#[derive(Parser, Debug)]
struct Args {
    #[arg(long)]
    version: JRubyVersion,

    #[arg(long)]
    base_image: BaseImage,

    #[arg(long)]
    on_conflict: OnConflict,

    #[arg(long = "artifact-dir")]
    artifact_dir: PathBuf,

    #[arg(long = "cache-dir")]
    cache_dir: PathBuf,

    #[arg(long = "job-metadata")]
    job_metadata: Option<PathBuf>,

    #[command(flatten)]
    github: GitHubTokenArg,
}

async fn call(args: &Args) -> Result<BuildStatus, Box<dyn Error>> {
    let Args {
        version,
        base_image,
        on_conflict,
        artifact_dir,
        cache_dir,
        job_metadata: _,
        github,
    } = args;

    let start = Instant::now();
    print::h2("Building JRuby");
    let volume_cache_dir = cache_dir;
    let volume_output_dir = artifact_dir;

    fs::create_dir_all(volume_cache_dir)?;
    fs::create_dir_all(volume_output_dir)?;

    let ruby_stdlib_version = jruby_build_properties(version, &github.token)
        .await?
        .ruby_stdlib_version()?;

    let keys = JRubyKeys::new(version, &ruby_stdlib_version, base_image);
    let primary = volume_output_dir.join(keys.primary_path());
    let heroku_26 = BaseImage::from_str("heroku-26").expect("hard coded value is valid base image");

    let temp_dir = tempfile::tempdir()?;
    let extracted_path = temp_dir.path().join("extracted");
    let tar = temp_dir.path().join("temp.tgz");

    let desired_paths = match on_conflict {
        OnConflict::Skip => {
            let mut missing = Vec::new();
            let mut download = None;
            print::bullet(format!("Checking for prior builds ({on_conflict:?})"));
            for (path, url) in keys
                .relative_paths()
                .iter()
                .map(|relative| volume_output_dir.join(relative))
                .zip(keys.urls())
            {
                if path.fs_err_try_exists()? {
                    print::sub_bullet(format!("Output already exists locally: {}", path.display()));
                } else if s3_url_exists(url.clone()).await?.is_some() {
                    print::sub_bullet(format!("Already exists on S3: {url}"));
                    download.get_or_insert(url);
                } else {
                    print::sub_bullet(format!("Missing: {url}"));
                    missing.push(path);
                }
            }

            if let Some(url) = download {
                print::sub_bullet(format!("Download existing archive {url}"));
                download_tar(&url, &TarDownloadPath(tar.clone())).await?;
            }
            missing
        }
        OnConflict::Overwrite => {
            print::bullet(format!("Skipping existence check ({on_conflict:?})"));
            keys.relative_paths()
                .iter()
                .map(|relative| volume_output_dir.join(relative))
                .collect::<Vec<_>>()
        }
    }
    .into_iter()
    // Only build primary (stackless) URL on one stack
    .filter(|path| *path != primary || *base_image == heroku_26)
    .collect::<Vec<_>>();

    if desired_paths.is_empty() {
        print::bullet("All keys exist, skipping");
        return Ok(BuildStatus::Skipped);
    }

    if !tar.fs_err_try_exists()? {
        let jruby_dir =
            download_and_package_jruby(version, volume_cache_dir, extracted_path).await?;
        tar_dir_to_file(&jruby_dir, &fs::File::create(&tar)?)?;
    }

    print::bullet("Creating archives");
    for path in desired_paths {
        print::sub_bullet(format!("Write {}", path.display()));
        fs::create_dir_all(path.parent().expect("S3 keys have a lexical path parent"))?;
        fs::copy(&tar, &path)?;

        if path == primary {
            let sha_seven_path =
                volume_output_dir.join(keys.sha_seven_path(&checksum_from_path(&tar)?));
            print::sub_bullet(format!("Write {}", sha_seven_path.display()));
            fs::copy(&tar, &sha_seven_path)?;
        }
    }

    print::all_done(&Some(start));
    Ok(BuildStatus::Success)
}

async fn download_and_package_jruby(
    version: &JRubyVersion,
    volume_cache_dir: &Path,
    extracted_path: PathBuf,
) -> Result<PathBuf, Box<dyn Error + 'static>> {
    let download_path =
        TarDownloadPath(volume_cache_dir.join(format!("jruby-dist-{version}-bin.tar.gz")));
    if download_path.as_ref().fs_err_try_exists()? {
        print::bullet(format!(
            "Using cached JRuby archive {}",
            download_path.as_ref().display()
        ));
    } else {
        let url = parse_url(& format!(
            "https://repo1.maven.org/maven2/org/jruby/jruby-dist/{version}/jruby-dist-{version}-bin.tar.gz" )
        ).expect("format string is valid URL");
        print::bullet("Download JRuby");
        print::sub_bullet(format!("To {}", download_path.as_ref().to_string_lossy()));
        print::sub_bullet(format!("From {}", style::url(&url)));

        let timer = print::sub_start_timer("Downloading");
        download_tar(&url, &download_path).await?;
        timer.done();
    }
    untar_to_dir(&download_path, &extracted_path)?;
    let jruby_dir = extracted_path.join(format!("jruby-{version}"));
    print::bullet("Removing unnecessary files");
    for pattern in &["*.bat", "*.dll", "*.exe"] {
        for path in glob::glob(&jruby_dir.join("bin").join(pattern).to_string_lossy())?
            .collect::<Result<Vec<_>, _>>()?
        {
            print::sub_bullet(format!("Remove {}", path.display()));
            fs::remove_file(path)?;
        }
    }
    let path = jruby_dir.join("lib").join("target");
    if path.fs_err_try_exists()? {
        print::sub_bullet(format!("Remove recursive {}", path.display()));
        fs::remove_dir_all(&path)?;
    }
    print::bullet("Checking for `ruby` binstub");
    let ruby_bin = jruby_dir.join("bin").join("ruby");
    if ruby_bin.fs_err_try_exists()? {
        print::sub_bullet("File exists")
    } else {
        print::sub_bullet("Create ruby symlink to jruby");
        fs::os::unix::fs::symlink("jruby", ruby_bin)?;
    }
    Ok(jruby_dir)
}

#[tokio::main]
async fn main() {
    let args = Args::parse();
    let metadata = args.job_metadata.as_deref();
    match call(&args).await {
        Ok(status) => {
            if let Err(e) = write_job_metadata(metadata, "status", status.as_str()) {
                print::error(format!("Failed to write job metadata: {e}"));
            }
        }
        Err(error) => {
            if let Err(e) = write_job_metadata(metadata, "status", "error") {
                print::error(format!("Failed to write job metadata: {e}"));
            }
            print::error(formatdoc! {"
                ❌ Command failed ❌

                {error}
            "});
            std::process::exit(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn get_help() {
        insta::assert_snapshot!(shared::help(Args::command(), &[]), @r"
        Usage: jruby_build [OPTIONS] --version <VERSION> --base-image <BASE_IMAGE> --on-conflict <ON_CONFLICT> --artifact-dir <ARTIFACT_DIR> --cache-dir <CACHE_DIR> --gh-token <TOKEN>

        Options:
              --version <VERSION>
              --base-image <BASE_IMAGE>
              --on-conflict <ON_CONFLICT>    [possible values: skip, overwrite]
              --artifact-dir <ARTIFACT_DIR>
              --cache-dir <CACHE_DIR>
              --job-metadata <JOB_METADATA>
              --gh-token <TOKEN>             GitHub API token. e.g. `GITHUB_TOKEN=$(gh auth token) <command>` [env: GITHUB_TOKEN]
          -h, --help                         Print help
        ");
    }
}
