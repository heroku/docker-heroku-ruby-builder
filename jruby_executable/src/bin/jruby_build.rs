use bullet_stream::{global::print, style};
use clap::Parser;
use fs_err::{self as fs, PathExt};
use indoc::formatdoc;
use jruby_executable::jruby_build_properties;
use libherokubuildpack::inventory::artifact::Arch;
use shared::JRubyVersion;
use shared::github::GitHubTokenArg;
use shared::inventory::sha256_from_path;
use shared::{
    BaseImage, BuildStatus, TarDownloadPath, append_filename_with, download_tar,
    output_jruby_tar_path, output_target_dir, s3_url, s3_url_exists, tar_dir_to_file, untar_to_dir,
    write_job_metadata,
};
use std::convert::From;
use std::error::Error;
use std::path::PathBuf;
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

async fn jruby_build(args: &Args) -> Result<BuildStatus, Box<dyn Error>> {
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
    let expected_output = output_jruby_tar_path(
        volume_output_dir,
        version,
        &ruby_stdlib_version,
        base_image,
        None,
    );

    // TODO: Right now if a new architecture is released, this won't build it.
    // Continue uploading to the root, (no arch) but introduce per-arch check so
    // if one arch is missing a binary it (and only it) will be produced in the
    // output.
    //
    // WARNING: Because this task is triggered by jruby_release_check.rs, and that
    // logic checks architectures, but the logic here doesn't (yet). So there's
    // a possibility for an infinite loop. However every release >= 9.4.7.0 (the
    // scheduled minimum) already has its per-arch objects.
    match on_conflict {
        OnConflict::Skip => {
            if expected_output.fs_err_try_exists()? {
                print::bullet(format!(
                    "Output already exists locally: {}, skipping",
                    expected_output.display()
                ));
                return Ok(BuildStatus::Skipped);
            }

            let url = s3_url(expected_output.strip_prefix(volume_output_dir)?);

            print::bullet(format!("Checking if already uploaded: {url}"));
            if s3_url_exists(url.clone()).await? {
                print::bullet(format!("Already exists: {url}, skipping"));
                return Ok(BuildStatus::Skipped);
            }
        }
        OnConflict::Overwrite => {}
    }

    let temp_dir = tempfile::tempdir()?;
    let extracted_path = temp_dir.path().join("extracted");

    let download_path =
        TarDownloadPath(volume_cache_dir.join(format!("jruby-dist-{version}-bin.tar.gz")));

    if download_path.as_ref().fs_err_try_exists()? {
        print::bullet(format!(
            "Using cached JRuby archive {}",
            download_path.as_ref().display()
        ));
    } else {
        let url = format!(
            "https://repo1.maven.org/maven2/org/jruby/jruby-dist/{version}/jruby-dist-{version}-bin.tar.gz"
        );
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

    print::bullet("Creating tgz archives");
    fs::create_dir_all(output_target_dir(volume_output_dir, base_image, None))?;

    let tar_file = fs::File::create(&expected_output)?;

    let timer = print::sub_start_timer(format!("Write {}", tar_file.path().display()));
    tar_dir_to_file(&jruby_dir, &tar_file)?;
    timer.done();

    let tar_path = tar_file.path();
    let sha = sha256_from_path(tar_path)?;
    let sha_seven = sha.chars().take(7).collect::<String>();
    let sha_seven_path = append_filename_with(tar_path, &format!("-{sha_seven}"), ".tgz")?;

    print::sub_bullet(format!("Write {}", sha_seven_path.display(),));
    fs::copy(tar_file.path(), &sha_seven_path)?;

    let stackless_dir = volume_output_dir.join("jruby");
    fs::create_dir_all(&stackless_dir)?;
    for file_name in [
        format!("jruby-{version}.tgz"),
        format!("jruby-{version}-{sha_seven}.tgz"),
    ] {
        let path = stackless_dir.join(file_name);
        print::sub_bullet(format!("Write {}", path.display()));
        fs::copy(tar_file.path(), &path)?;
    }

    // Can be removed once manifest file support is fully rolled out
    // because jruby is architecture independent. However the
    // current lookup code in the buildpack is not.
    for cpu_arch in [Arch::Amd64, Arch::Arm64] {
        fs::create_dir_all(output_target_dir(
            volume_output_dir,
            base_image,
            Some(&cpu_arch),
        ))?;

        let path = output_jruby_tar_path(
            volume_output_dir,
            version,
            &ruby_stdlib_version,
            base_image,
            Some(&cpu_arch),
        );
        print::sub_bullet(format!("Write {}", path.display()));
        fs::copy(tar_file.path(), &path)?;
    }

    print::all_done(&Some(start));
    Ok(BuildStatus::Success)
}

#[tokio::main]
async fn main() {
    let args = Args::parse();
    let metadata = args.job_metadata.as_deref();
    match jruby_build(&args).await {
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
