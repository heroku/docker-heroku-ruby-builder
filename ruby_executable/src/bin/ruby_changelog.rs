use bullet_stream::global::print;
use clap::{Args, Parser, Subcommand};
use indoc::formatdoc;
use shared::devcenter::{DevCenterHost, NewChangelogItem, Status};
use shared::{RubyDownloadVersion, devcenter};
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
    version: RubyDownloadVersion,
}

#[derive(Args, Debug)]
struct DevcenterArgs {
    #[arg(long)]
    version: RubyDownloadVersion,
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
    devcenter: DevCenterHost,
}

/// The `title` and `content` of a changelog entry, kept separate so the Dev
/// Center API receives them in distinct fields.
struct ChangelogParts {
    title: String,
    content: String,
}

fn ruby_changelog_parts(version: &RubyDownloadVersion) -> ChangelogParts {
    let gemfile_format = version.bundler_format();

    let title = format!("Ruby version {version} is now available");

    let mut content = formatdoc! {"
        [Ruby v{version}](/articles/ruby-support#ruby-versions) is now available on Heroku. To run your app using this version of Ruby, add the following `ruby` directive to your Gemfile:

        ```ruby
        ruby \"{gemfile_format}\"
        ```

        For more information on [Ruby {version}, you can view the release announcement](https://www.ruby-lang.org/en/news/)."};

    if let Some(full_version) = version.is_prerelease() {
        content.push_str("\n\n");
        content.push_str(&formatdoc! {"
            > Note
            > This version of Ruby is not suitable for production applications.
            > However, it can be used to test that your application is ready for
            > the official release of Ruby {full_version} and
            > to provide feedback to the Ruby core team."});
    }

    ChangelogParts { title, content }
}

fn render_changelog<W>(version: &RubyDownloadVersion, mut io: W) -> Result<W, Box<dyn Error>>
where
    W: Write,
{
    let ChangelogParts { title, content } = ruby_changelog_parts(version);
    writeln!(io, "## {title}\n\n{content}")?;
    Ok(io)
}

async fn create(
    args: &DevcenterArgs,
    hosts: &Hosts,
    mut io: impl Write,
) -> Result<(), Box<dyn Error>> {
    let ChangelogParts { title, content } = ruby_changelog_parts(&args.version);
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
        Command::Print(args) => render_changelog(&args.version, io).map(|_| ()),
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
        ruby_changelog_parts(&RubyDownloadVersion::new(version).unwrap())
    }

    #[test]
    fn regular_release() {
        let mut io = Vec::new();
        let version = RubyDownloadVersion::new("3.3.2").unwrap();

        let output = render_changelog(&version, &mut io).unwrap();
        let actual = String::from_utf8_lossy(output);
        let expected = formatdoc! {"
                ## Ruby version 3.3.2 is now available

                [Ruby v3.3.2](/articles/ruby-support#ruby-versions) is now available on Heroku. To run \
                your app using this version of Ruby, add the following `ruby` directive to your Gemfile:

                ```ruby
                ruby \"3.3.2\"
                ```

                For more information on [Ruby 3.3.2, you can view the release announcement](https://www.ruby-lang.org/en/news/).
            "};
        assert_eq!(expected.trim(), actual.trim());
    }

    #[test]
    fn test_pre_release() {
        let mut io = Vec::new();
        let version = RubyDownloadVersion::new("3.1.0-rc1").unwrap();

        let output = render_changelog(&version, &mut io).unwrap();
        let actual = String::from_utf8_lossy(output);
        let expected = formatdoc! {"
                ## Ruby version 3.1.0-rc1 is now available

                [Ruby v3.1.0-rc1](/articles/ruby-support#ruby-versions) is now available on Heroku. To run \
                your app using this version of Ruby, add the following `ruby` directive to your Gemfile:

                ```ruby
                ruby \"3.1.0.rc1\"
                ```

                For more information on [Ruby 3.1.0-rc1, you can view the release announcement](https://www.ruby-lang.org/en/news/).

                > Note
                > This version of Ruby is not suitable for production applications.
                > However, it can be used to test that your application is ready for
                > the official release of Ruby 3.1.0 and
                > to provide feedback to the Ruby core team.
            "};
        assert_eq!(actual.trim(), expected.trim());
    }

    #[test]
    fn title_is_plain_text_without_heading() {
        let ChangelogParts { title, .. } = parts("3.4.1");
        assert_eq!(title, "Ruby version 3.4.1 is now available");
    }

    #[test]
    fn content_does_not_repeat_the_title_heading() {
        let ChangelogParts { title, content } = parts("3.4.1");
        assert!(!content.starts_with("##"), "content: {content}");
        assert!(
            !content.contains(&title),
            "content should not repeat the title heading: {content}"
        );
    }

    #[test]
    fn prerelease_content_includes_the_warning() {
        let ChangelogParts { content, .. } = parts("3.1.0-rc1");
        assert!(content.contains("> Note"), "content: {content}");
    }

    #[test]
    fn devcenter_requires_status() {
        let result = Cli::try_parse_from(["ruby_changelog", "devcenter", "--version", "3.4.1"]);
        assert!(result.is_err(), "expected --status to be required");
    }

    #[test]
    fn devcenter_parses_status_draft() {
        let cli = Cli::try_parse_from([
            "ruby_changelog",
            "devcenter",
            "--version",
            "3.4.1",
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
            "ruby_changelog",
            "devcenter",
            "--version",
            "3.4.1",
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
            "ruby_changelog",
            "devcenter",
            "--version",
            "3.4.1",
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
            "ruby_changelog",
            "devcenter",
            "--version",
            "3.4.1",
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
        Usage: ruby_changelog <COMMAND>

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

        Usage: ruby_changelog print --version <VERSION>

        Options:
              --version <VERSION>
          -h, --help               Print help
        ");
    }

    #[test]
    fn get_help_devcenter() {
        insta::assert_snapshot!(shared::help(Cli::command(), &["devcenter"]), @r"
        Create the changelog entry via the Dev Center private API

        Usage: ruby_changelog devcenter [OPTIONS] --version <VERSION> --status <STATUS> --devcenter-token <TOKEN>

        Options:
              --version <VERSION>
              --status <STATUS>              Whether to create the entry as an unpublished draft or publish it live [possible values: draft, published]
              --summary-file <SUMMARY_FILE>  Optional file to append a Markdown summary (with the entry's URL) to, e.g. `$GITHUB_STEP_SUMMARY`
              --devcenter-token <TOKEN>      Heroku Dev Center API token. e.g. `HEROKU_DEVCENTER_API_TOKEN=$(heroku auth:token) <command>` [env: HEROKU_DEVCENTER_API_TOKEN]
          -h, --help                         Print help
        ");
    }

    const TITLE: &str = "Ruby version 3.4.1 is now available";

    async fn run_devcenter(server: &MockServer, status: &str) -> (String, String) {
        let dir = tempfile::tempdir().unwrap();
        let summary = dir.path().join("summary.md");
        let cli = Cli::try_parse_from([
            "ruby_changelog",
            "devcenter",
            "--version",
            "3.4.1",
            "--devcenter-token=test-token",
            "--status",
            status,
            "--summary-file",
            summary.to_str().unwrap(),
        ])
        .unwrap();
        let hosts = Hosts {
            devcenter: DevCenterHost::from_str(server.base_url().as_str()).unwrap(),
        };
        let mut stdout = Vec::new();

        call(&cli, &hosts, &mut stdout).await.unwrap();

        let summary = fs_err::read_to_string(&summary)
            .unwrap()
            .replace(&server.base_url(), "[DEVCENTER_HOST]");
        (String::from_utf8(stdout).unwrap(), summary)
    }

    #[tokio::test]
    async fn drafts_a_changelog_entry() {
        let server = MockServer::start_async().await;
        let post = server
            .mock_async(|when, then| {
                when.method(POST)
                    .path("/api/v1/private/changelog_items")
                    .header("authorization", "Basic OnRlc3QtdG9rZW4=")
                    .json_body_includes(format!(r#"{{"changelog_item":{{"title":"{TITLE}"}}}}"#));
                then.status(201).body(format!(
                    r#"{{"id":42,"title":"{TITLE}","published_at":null}}"#
                ));
            })
            .await;

        let (stdout, summary) = run_devcenter(&server, "draft").await;

        post.assert_calls_async(1).await;
        insta::assert_snapshot!(stdout, @"Created changelog item id=42 (draft)");
        insta::assert_snapshot!(summary, @r"
        ### Dev Center changelog

        📝 Drafted (visible to Dev Center admins): Ruby version 3.4.1 is now available [DEVCENTER_HOST]/changelog-items/42
        ");
    }

    #[tokio::test]
    async fn publishes_a_changelog_entry_after_checking_for_duplicates() {
        let server = MockServer::start_async().await;
        let scan = server
            .mock_async(|when, then| {
                when.method(GET)
                    .path("/api/v1/private/changelog_items")
                    .query_param("query", TITLE);
                then.status(200).body(r#"{"results":[],"next_page":null}"#);
            })
            .await;
        let post = server
            .mock_async(|when, then| {
                when.method(POST)
                    .path("/api/v1/private/changelog_items")
                    .json_body_includes(format!(
                        r#"{{"changelog_item":{{"title":"{TITLE}","published":"true"}}}}"#
                    ));
                then.status(201).body(format!(
                    r#"{{"id":7,"title":"{TITLE}","published_at":"2026-12-18T00:00:00Z"}}"#
                ));
            })
            .await;

        let (stdout, summary) = run_devcenter(&server, "published").await;

        scan.assert_calls_async(1).await;
        post.assert_calls_async(1).await;
        insta::assert_snapshot!(stdout, @"Created changelog item id=7 (published)");
        insta::assert_snapshot!(summary, @r"
        ### Dev Center changelog

        📣 Published: Ruby version 3.4.1 is now available [DEVCENTER_HOST]/changelog-items/7
        ");
    }

    #[tokio::test]
    async fn prints_the_changelog() {
        let cli = Cli::try_parse_from(["ruby_changelog", "print", "--version", "3.2.3"]).unwrap();
        let mut stdout = Vec::new();

        call(&cli, &Hosts::default(), &mut stdout).await.unwrap();

        insta::assert_snapshot!(String::from_utf8(stdout).unwrap(), @r#"
        ## Ruby version 3.2.3 is now available

        [Ruby v3.2.3](/articles/ruby-support#ruby-versions) is now available on Heroku. To run your app using this version of Ruby, add the following `ruby` directive to your Gemfile:

        ```ruby
        ruby "3.2.3"
        ```

        For more information on [Ruby 3.2.3, you can view the release announcement](https://www.ruby-lang.org/en/news/).
        "#);
    }
}
