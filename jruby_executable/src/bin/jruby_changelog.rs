use bullet_stream::global::print;
use clap::{Args, Parser, Subcommand};
use indoc::formatdoc;
use jruby_executable::jruby_build_properties;
use shared::RubyDownloadVersion;
use shared::devcenter::{DevCenterHost, NewChangelogItem, Status};
use shared::github::{GitHubHost, GitHubTokenArg};
use shared::{JRubyVersion, devcenter};
use std::{error::Error, io::Write, path::PathBuf};

#[derive(Parser, Debug)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// Print the Dev Center changelog markdown to stdout.
    Print(PrintArgs),
    /// Create the changelog entry via the Dev Center private API.
    Devcenter(DevcenterArgs),
}

#[derive(Args, Debug)]
struct PrintArgs {
    #[arg(long)]
    version: JRubyVersion,
    #[command(flatten)]
    github: GitHubTokenArg,
}

#[derive(Args, Debug)]
struct DevcenterArgs {
    #[arg(long)]
    version: JRubyVersion,
    #[command(flatten)]
    github: GitHubTokenArg,
    /// Whether to create the entry as an unpublished draft or publish it live.
    #[arg(long, value_enum)]
    status: Status,
    /// Optional file to append a Markdown summary (with the entry's URL) to,
    /// e.g. `$GITHUB_STEP_SUMMARY`.
    #[arg(long = "summary-file")]
    summary_file: Option<PathBuf>,

    #[command(flatten)]
    heroku_devcenter: devcenter::HerokuDevcenterTokenArg,
}

#[derive(Debug, Clone, Default)]
struct Hosts {
    github: GitHubHost,
    devcenter: DevCenterHost,
}

/// The `title` and `content` of a changelog entry, kept separate so the Dev
/// Center API receives them in distinct fields.
struct ChangelogParts {
    title: String,
    content: String,
}

fn jruby_changelog_parts(
    version: &JRubyVersion,
    stdlib_version: &RubyDownloadVersion,
) -> ChangelogParts {
    let title = format!("JRuby version {version} is now available");

    let content = formatdoc! {"
        [JRuby v{version}](/articles/ruby-support-reference#supported-jruby-versions) is now available on Heroku. To run
        your app using this version of Ruby, add the following `ruby` directive to your Gemfile:

        ```ruby
        ruby \"{stdlib_version}\", engine: \"jruby\", engine_version: \"{version}\"
        ```

        The JRuby release notes can be found on the [JRuby website](https://www.jruby.org/news)."};

    ChangelogParts { title, content }
}

fn render_jruby_changelog<W>(
    version: &JRubyVersion,
    stdlib_version: &RubyDownloadVersion,
    mut io: W,
) -> Result<W, Box<dyn Error>>
where
    W: Write,
{
    let ChangelogParts { title, content } = jruby_changelog_parts(version, stdlib_version);
    writeln!(io, "## {title}\n\n{content}")?;
    Ok(io)
}

async fn render(args: &PrintArgs, hosts: &Hosts, io: impl Write) -> Result<(), Box<dyn Error>> {
    let stdlib_version = jruby_build_properties(&args.version, &args.github.token, &hosts.github)
        .await?
        .ruby_stdlib_version()?;
    render_jruby_changelog(&args.version, &stdlib_version, io)?;
    Ok(())
}

async fn create(
    args: &DevcenterArgs,
    hosts: &Hosts,
    mut io: impl Write,
) -> Result<(), Box<dyn Error>> {
    let stdlib_version = jruby_build_properties(&args.version, &args.github.token, &hosts.github)
        .await?
        .ruby_stdlib_version()?;

    let ChangelogParts { title, content } = jruby_changelog_parts(&args.version, &stdlib_version);
    let outcome = devcenter::changelog_item_create(
        &args.heroku_devcenter.token,
        &NewChangelogItem {
            title,
            content,
            status: args.status.clone(),
        },
        Some(hosts.devcenter.host_url()),
    )
    .await?;

    // Print to GHA log
    writeln!(io, "{outcome}")?;
    // Write to workflow summary
    if let Some(path) = args.summary_file.as_deref() {
        fs_err::OpenOptions::new()
            .append(true)
            .create(true)
            .open(path)
            .and_then(|mut file| {
                file.write_all(
                    devcenter::changelog_summary(&outcome, Some(hosts.devcenter.host_url()))
                        .as_bytes(),
                )
            })?;
    }
    Ok(())
}

async fn call(cli: &Cli, hosts: &Hosts, io: impl Write) -> Result<(), Box<dyn Error>> {
    match &cli.command {
        Command::Print(args) => render(args, hosts, io).await,
        Command::Devcenter(args) => create(args, hosts, io).await,
    }
}

#[tokio::main]
async fn main() {
    let cli = Cli::parse();
    if let Err(error) = call(&cli, &Hosts::default(), std::io::stdout()).await {
        print::error(formatdoc! {"
            ❌ Command failed ❌

            {error}
        "});
        std::process::exit(1);
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use clap::CommandFactory;
    use httpmock::prelude::*;
    use pretty_assertions::assert_eq;
    use std::str::FromStr;

    fn parts(version: &str) -> ChangelogParts {
        jruby_changelog_parts(
            &JRubyVersion::parse(version).unwrap(),
            &RubyDownloadVersion::new("3.1.4").unwrap(),
        )
    }

    #[test]
    fn regular_release() {
        let mut io = Vec::new();

        let output = render_jruby_changelog(
            &JRubyVersion::parse("9.4.7.0").unwrap(),
            &RubyDownloadVersion::new("3.1.4").unwrap(),
            &mut io,
        )
        .unwrap();
        let actual = String::from_utf8_lossy(output);
        let expected = formatdoc! {"
                ## JRuby version 9.4.7.0 is now available

                [JRuby v9.4.7.0](/articles/ruby-support-reference#supported-jruby-versions) is now available on Heroku. To run
                your app using this version of Ruby, add the following `ruby` directive to your Gemfile:

                ```ruby
                ruby \"3.1.4\", engine: \"jruby\", engine_version: \"9.4.7.0\"
                ```

                The JRuby release notes can be found on the [JRuby website](https://www.jruby.org/news).
            "};
        assert_eq!(expected.trim(), actual.trim());
    }

    #[test]
    fn title_is_plain_text_without_heading() {
        let ChangelogParts { title, .. } = parts("9.4.7.0");
        assert_eq!(title, "JRuby version 9.4.7.0 is now available");
    }

    #[test]
    fn content_does_not_repeat_the_title_heading() {
        let ChangelogParts { title, content } = parts("9.4.7.0");
        assert!(!content.starts_with("##"), "content: {content}");
        assert!(
            !content.contains(&title),
            "content should not repeat the title heading: {content}"
        );
    }

    #[test]
    fn devcenter_requires_status() {
        let result = Cli::try_parse_from([
            "jruby_changelog",
            "devcenter",
            "--version",
            "9.4.7.0",
            "--gh-token=test-token",
        ]);
        assert!(result.is_err(), "expected --status to be required");
    }

    #[test]
    fn devcenter_parses_status_draft() {
        let cli = Cli::try_parse_from([
            "jruby_changelog",
            "devcenter",
            "--version",
            "9.4.7.0",
            "--gh-token=test-token",
            "--devcenter-token=test-token",
            "--status=draft",
        ])
        .unwrap();
        let Command::Devcenter(args) = cli.command else {
            panic!("expected the devcenter subcommand");
        };
        assert_eq!(args.status, Status::Draft);
    }

    #[test]
    fn devcenter_parses_status_published() {
        let cli = Cli::try_parse_from([
            "jruby_changelog",
            "devcenter",
            "--version",
            "9.4.7.0",
            "--gh-token=test-token",
            "--devcenter-token=test-token",
            "--status",
            "published",
        ])
        .unwrap();
        let Command::Devcenter(args) = cli.command else {
            panic!("expected the devcenter subcommand");
        };
        assert_eq!(args.status, Status::Published);
    }

    #[test]
    fn devcenter_parses_summary_file() {
        let cli = Cli::try_parse_from([
            "jruby_changelog",
            "devcenter",
            "--version",
            "9.4.7.0",
            "--gh-token=test-token",
            "--devcenter-token=test-token",
            "--status",
            "published",
            "--summary-file",
            "/tmp/summary.md",
        ])
        .unwrap();
        let Command::Devcenter(args) = cli.command else {
            panic!("expected the devcenter subcommand");
        };
        assert_eq!(
            args.summary_file.as_deref(),
            Some(std::path::Path::new("/tmp/summary.md"))
        );
    }

    #[test]
    fn devcenter_summary_file_is_optional() {
        let cli = Cli::try_parse_from([
            "jruby_changelog",
            "devcenter",
            "--version",
            "9.4.7.0",
            "--gh-token=test-token",
            "--devcenter-token=test-token",
            "--status",
            "draft",
        ])
        .unwrap();
        let Command::Devcenter(args) = cli.command else {
            panic!("expected the devcenter subcommand");
        };
        assert_eq!(args.summary_file, None);
    }

    #[test]
    fn get_help() {
        insta::assert_snapshot!(shared::help(Cli::command(), &[]), @r"
        Usage: jruby_changelog <COMMAND>

        Commands:
          print      Print the Dev Center changelog markdown to stdout
          devcenter  Create the changelog entry via the Dev Center private API
          help       Print this message or the help of the given subcommand(s)

        Options:
          -h, --help  Print help
        ");
    }

    #[test]
    fn get_help_print() {
        insta::assert_snapshot!(shared::help(Cli::command(), &["print"]), @r"
        Print the Dev Center changelog markdown to stdout

        Usage: jruby_changelog print --version <VERSION> --gh-token <TOKEN>

        Options:
              --version <VERSION>
              --gh-token <TOKEN>   GitHub API token. e.g. `GITHUB_TOKEN=$(gh auth token) <command>` [env: GITHUB_TOKEN]
          -h, --help               Print help
        ");
    }

    #[test]
    fn get_help_devcenter() {
        insta::assert_snapshot!(shared::help(Cli::command(), &["devcenter"]), @r"
        Create the changelog entry via the Dev Center private API

        Usage: jruby_changelog devcenter [OPTIONS] --version <VERSION> --gh-token <TOKEN> --status <STATUS> --devcenter-token <TOKEN>

        Options:
              --version <VERSION>
              --gh-token <TOKEN>             GitHub API token. e.g. `GITHUB_TOKEN=$(gh auth token) <command>` [env: GITHUB_TOKEN]
              --status <STATUS>              Whether to create the entry as an unpublished draft or publish it live [possible values: draft, published]
              --summary-file <SUMMARY_FILE>  Optional file to append a Markdown summary (with the entry's URL) to, e.g. `$GITHUB_STEP_SUMMARY`
              --devcenter-token <TOKEN>      Heroku Dev Center API token. e.g. `HEROKU_DEVCENTER_API_TOKEN=$(heroku auth:token) <command>` [env: HEROKU_DEVCENTER_API_TOKEN]
          -h, --help                         Print help
        ");
    }

    #[tokio::test]
    async fn drafts_a_changelog_entry_with_the_stdlib_version_from_github() {
        let github = MockServer::start_async().await;
        let devcenter = MockServer::start_async().await;
        let properties = github
            .mock_async(|when, then| {
                when.method(GET)
                    .path("/repos/jruby/jruby/contents/default.build.properties")
                    .query_param("ref", "9.4.8.0");
                then.status(200).body("version.ruby=3.1.4\n");
            })
            .await;
        let post = devcenter
            .mock_async(|when, then| {
                when.method(POST)
                    .path("/api/v1/private/changelog_items")
                    .body_includes(r#"ruby \"3.1.4\", engine: \"jruby\", engine_version: \"9.4.8.0\""#);
                then.status(201).body(
                    r#"{"id":42,"title":"JRuby version 9.4.8.0 is now available","published_at":null}"#,
                );
            })
            .await;

        let dir = tempfile::tempdir().unwrap();
        let summary = dir.path().join("summary.md");
        let cli = Cli::try_parse_from([
            "jruby_changelog",
            "devcenter",
            "--version",
            "9.4.8.0",
            "--gh-token=test-token",
            "--devcenter-token=test-token",
            "--status",
            "draft",
            "--summary-file",
            summary.to_str().unwrap(),
        ])
        .unwrap();
        let hosts = Hosts {
            github: GitHubHost::from_str(github.base_url().as_str()).unwrap(),
            devcenter: DevCenterHost::from_str(devcenter.base_url().as_str()).unwrap(),
        };
        let mut stdout = Vec::new();

        call(&cli, &hosts, &mut stdout).await.unwrap();

        properties.assert_calls_async(1).await;
        post.assert_calls_async(1).await;
        insta::assert_snapshot!(String::from_utf8(stdout).unwrap(), @"Created changelog item id=42 (draft)");
        let summary = fs_err::read_to_string(&summary)
            .unwrap()
            .replace(&devcenter.base_url(), "[DEVCENTER_HOST]");
        insta::assert_snapshot!(summary, @r"
        ### Dev Center changelog

        📝 Drafted (visible to Dev Center admins): JRuby version 9.4.8.0 is now available [DEVCENTER_HOST]/changelog-items/42
        ");
    }

    #[tokio::test]
    async fn prints_the_changelog_with_the_stdlib_version_from_github() {
        let github = MockServer::start_async().await;
        let properties = github
            .mock_async(|when, then| {
                when.method(GET)
                    .path("/repos/jruby/jruby/contents/default.build.properties")
                    .query_param("ref", "9.4.8.0");
                then.status(200).body("version.ruby=3.1.4\n");
            })
            .await;
        let cli = Cli::try_parse_from([
            "jruby_changelog",
            "print",
            "--version",
            "9.4.8.0",
            "--gh-token=test-token",
        ])
        .unwrap();
        let hosts = Hosts {
            github: GitHubHost::from_str(github.base_url().as_str()).unwrap(),
            ..Hosts::default()
        };
        let mut stdout = Vec::new();

        call(&cli, &hosts, &mut stdout).await.unwrap();

        properties.assert_calls_async(1).await;
        insta::assert_snapshot!(String::from_utf8(stdout).unwrap(), @r#"
        ## JRuby version 9.4.8.0 is now available

        [JRuby v9.4.8.0](/articles/ruby-support-reference#supported-jruby-versions) is now available on Heroku. To run
        your app using this version of Ruby, add the following `ruby` directive to your Gemfile:

        ```ruby
        ruby "3.1.4", engine: "jruby", engine_version: "9.4.8.0"
        ```

        The JRuby release notes can be found on the [JRuby website](https://www.jruby.org/news).
        "#);
    }
}
