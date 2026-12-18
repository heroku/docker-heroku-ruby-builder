use bullet_stream::global::{self, print};
use clap::Parser;
use fs_err::PathExt;
use indoc::formatdoc;
use jruby_executable::jruby_build_properties;
use libherokubuildpack::inventory::artifact::Arch;
use shared::JRubyVersion;
use shared::github::{GitHubHost, GitHubTokenArg};
use shared::jruby_version::JRubyKeys;
use shared::{BaseImage, source_dir};
use std::error::Error;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

static INNER_OUTPUT: &str = "/tmp/output";

#[derive(Parser, Debug)]
struct RubyArgs {
    #[arg(long)]
    arch: Arch,

    #[arg(long)]
    version: JRubyVersion,

    #[arg(long = "base-image")]
    base_image: BaseImage,

    #[arg(long = "artifact-dir")]
    artifact_dir: PathBuf,

    #[command(flatten)]
    github: GitHubTokenArg,
}

async fn jruby_check(args: &RubyArgs) -> Result<(), Box<dyn Error>> {
    let RubyArgs {
        arch,
        version,
        base_image,
        artifact_dir,
        github,
    } = args;

    let jruby_stdlib_version =
        jruby_build_properties(version, &github.token, &GitHubHost::default())
            .await?
            .ruby_stdlib_version()?;

    // Log progress to STDERR, print results to STDOUT directly
    let start = Instant::now();
    print::h2(format!(
        "Prepare: Checking JRuby version ({version} linux/{arch} stdlib {jruby_stdlib_version}) for {base_image}",
    ));
    let distro_number = base_image.distro_number();

    let dockerfile_path = source_dir()
        .join("dockerfiles")
        .join("jruby_check")
        .join("Dockerfile");

    let image_name = format!("heroku/jruby-builder:{base_image}");

    print::bullet(format!("Dockerfile for {image_name}"));

    print::sub_stream_with("Using", |mut stream, _| {
        write!(stream, "{}", dockerfile_path.display())
    })?;

    let outside_output = artifact_dir;

    print::bullet(format!("Docker image {image_name}"));
    let mut docker_build = Command::new("docker");
    docker_build.arg("build");
    docker_build.args(["--platform", &format!("linux/{arch}")]);
    docker_build.args(["--progress", "plain"]);
    docker_build.args(["--build-arg", &format!("STACK_VERSION={distro_number}")]);
    docker_build.args(["--tag", &image_name]);
    docker_build.args(["--file", &dockerfile_path.display().to_string()]);
    docker_build.arg(source_dir().to_str().expect("Path to str"));
    print::sub_stream_cmd(docker_build)?;

    let keys = JRubyKeys::new(version, &jruby_stdlib_version, base_image);
    let mut outputs = Vec::new();
    for relative in keys.relative_paths() {
        if !outside_output.join(relative).fs_err_try_exists()? {
            print::bullet(format!("Not found {}, skipping", relative.display()));
            continue;
        }
        let inner_jruby_path = Path::new(INNER_OUTPUT).join(relative);

        let mut cmd = Command::new("docker");
        cmd.arg("run");
        cmd.arg("--rm");
        cmd.args(["--platform", &format!("linux/{arch}")]);
        cmd.args([
            "--volume",
            &format!(
                "{outside_output}:{INNER_OUTPUT}",
                outside_output = outside_output.display()
            ),
        ]);
        cmd.arg(&image_name);
        cmd.args(["bash", "-c"]);
        cmd.arg(
            [
                "mkdir /tmp/unzipped",
                &format!("tar xzf {} -C /tmp/unzipped", inner_jruby_path.display()),
                "export PATH=\"tmp/unzipped/bin:$PATH\"",
                "echo -n 'Rubygems version: '",
                "gem -v",
                "echo -n 'Ruby version: '",
                "ruby -v",
            ]
            .join(" && "),
        );

        print::bullet(format!("Versions for {}", relative.display()));
        outputs.push((relative, print::sub_stream_cmd(cmd)?));
    }

    if outputs.is_empty() {
        return Err(format!(
            "No JRuby archive found in {}. Looked for:\n{}",
            outside_output.display(),
            keys.relative_paths()
                .iter()
                .map(|relative| format!("- {}", relative.display()))
                .collect::<Vec<_>>()
                .join("\n")
        )
        .into());
    }

    print::all_done(&Some(start));

    print::plain("");

    // Print results to STDOUT for github summary
    println!("## JRuby {version} stdlib {jruby_stdlib_version} linux/{arch} for {base_image}");
    println!();
    global::with_locked_writer(std::io::stdout(), || {
        for (relative, output) in outputs {
            print::bullet(relative.display().to_string());
            for line in output.stdout_lossy().lines() {
                print::sub_bullet(line);
            }
        }
    });
    Ok(())
}

#[tokio::main]
async fn main() {
    let args = RubyArgs::parse();
    if let Err(error) = jruby_check(&args).await {
        print::error(formatdoc! {"
            ❌ Command failed ❌

            {error}
        "});
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn get_help() {
        insta::assert_snapshot!(shared::help(RubyArgs::command(), &[]), @r"
        Usage: jruby_check --arch <ARCH> --version <VERSION> --base-image <BASE_IMAGE> --artifact-dir <ARTIFACT_DIR> --gh-token <TOKEN>

        Options:
              --arch <ARCH>
              --version <VERSION>
              --base-image <BASE_IMAGE>
              --artifact-dir <ARTIFACT_DIR>
              --gh-token <TOKEN>             GitHub API token. e.g. `GITHUB_TOKEN=$(gh auth token) <command>` [env: GITHUB_TOKEN]
          -h, --help                         Print help
        ");
    }
}
