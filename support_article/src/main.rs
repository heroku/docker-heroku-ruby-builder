//! Generate the version tables in the Dev Center article "Heroku Ruby Support"
//!
//! ```term
//! $ cargo run --bin support_article -- --help
//! ```

use bullet_stream::global::print;
use clap::{Args, Parser, Subcommand};
use fs_err as fs;
use indoc::formatdoc;
use shared::devcenter::ArticleId;
use shared::github::{self, GitHubTokenArg};
use shared::inventory::{RubyInventory, version_target};
use shared::ruby_lang::{BRANCHES_URL, ruby_lang_branches};
use shared::{BuildTarget, JRubyVersion, MajorMinor, RubyDownloadVersion, devcenter};
use std::collections::BTreeSet;
use std::error::Error;
use std::path::PathBuf;
use support_article::jruby_table::{self, JRubyTable};
use support_article::ruby_table::{self, RubyTable};

type BoxError = Box<dyn Error + Send + Sync>;

#[derive(Parser, Debug)]
#[command(
    bin_name = "support_article",
    about = "Generate the Ruby and JRuby version tables in the Heroku Ruby Support Dev Center article"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// Print the generated table HTML.
    Print(PrintArgs),

    /// Create the Dev Center article via the Dev Center private API.
    Devcenter(DevcenterArgs),
}

#[derive(Args, Debug)]
struct TableArgs {
    #[command(flatten)]
    github: GitHubTokenArg,

    /// Oldest Ruby `MAJOR.MINOR` line to list, such as `3.1`.
    #[arg(long, default_value_t = MajorMinor::from(&*shared::MIN_RUBY_VERSION))]
    minimum_ruby_major_minor: MajorMinor,

    /// Oldest JRuby `MAJOR.MINOR` line to list, such as `9.4`.
    #[arg(long, default_value_t = MajorMinor::from(&*shared::MIN_JRUBY_VERSION))]
    minimum_jruby_major_minor: MajorMinor,

    /// Path to the ruby inventory.
    #[arg(long, default_value = "ruby_inventory.toml")]
    ruby_inventory: PathBuf,

    /// Path to the jruby inventory.
    #[arg(long, default_value = "jruby_inventory.toml")]
    jruby_inventory: PathBuf,
}

#[derive(Args, Debug)]
struct PrintArgs {
    #[command(flatten)]
    tables: TableArgs,
}

#[derive(Args, Debug)]
struct DevcenterArgs {
    #[command(flatten)]
    tables: TableArgs,
}

struct Tables {
    ruby: RubyTable,
    jruby: JRubyTable,
}

async fn generate(args: TableArgs) -> Result<Tables, BoxError> {
    let gh_token = &args.github.token;
    print::bullet(format!("Fetching {}", *BRANCHES_URL));
    let branches = ruby_lang_branches(
        github::get_raw_with_retry(&BRANCHES_URL, gh_token)
            .await?
            .body,
    )?;

    print::bullet("Reading Ruby inventory");
    let inventory = fs::read_to_string(&args.ruby_inventory)?.parse::<RubyInventory>()?;
    let held: BTreeSet<(RubyDownloadVersion, BuildTarget)> =
        version_target::<RubyDownloadVersion, _>(&inventory)
            .map_err(|errors| errors.summary("Failed reading Ruby inventory versions"))?
            .into_keys()
            .collect();
    let ruby_builds = ruby_table::builds(held, args.minimum_ruby_major_minor);
    let ruby = RubyTable::new(&branches, &ruby_builds, args.minimum_ruby_major_minor)?;
    for row in &ruby.rows {
        print::sub_bullet(format!("{} ({:?})", row.major_minor, row.lifecycle));
    }

    print::bullet("Reading JRuby inventory");
    let inventory = fs::read_to_string(&args.jruby_inventory)?.parse::<RubyInventory>()?;
    let held: BTreeSet<(JRubyVersion, BuildTarget)> = version_target::<JRubyVersion, _>(&inventory)
        .map_err(|errors| errors.summary("Failed reading JRuby inventory versions"))?
        .into_keys()
        .collect();

    let jruby_builds = jruby_table::builds(held, args.minimum_jruby_major_minor, gh_token).await?;
    let jruby = JRubyTable::new(&jruby_builds, args.minimum_jruby_major_minor)?;
    for row in &jruby.rows {
        print::sub_bullet(row.major_minor.to_string());
    }

    Ok(Tables { ruby, jruby })
}

async fn devcenter_call(args: DevcenterArgs) -> Result<(), BoxError> {
    todo!()
}

/// before/after contents of a generated tag with given name, includes the matched tag
fn split_generated<'a>(contents: &'a str, name: &str) -> Result<(&'a str, &'a str), BoxError> {
    let begin = &format!("<!-- BEGIN GENERATED {name} -->");
    let end = &format!("<!-- END GENERATED {name} -->");
    let start = contents.find(begin).ok_or(format!(
        "Article is missing `{begin}`. Contents:\n\n{contents}"
    ))? + begin.len();
    let stop = start
        + contents[start..].find(end).ok_or(format!(
            "Article is missing `{end}` after `{begin}`. Contents:\n\n{contents}",
        ))?;
    Ok((&contents[..start], &contents[stop..]))
}

async fn print_call(args: PrintArgs) -> Result<(), BoxError> {
    print::h1("Heroku Ruby Support reference");

    let tables = generate(args.tables).await?;
    let ruby = tables.ruby.render()?;
    let jruby = tables.jruby.render()?;
    print::h2("Ruby Table");
    bullet_stream::global::with_locked_writer(std::io::stdout(), || {
        print::plain(ruby);
    });

    print::h2("JRuby Table");
    bullet_stream::global::with_locked_writer(std::io::stdout(), || {
        print::plain(jruby);
    });
    Ok(())
}

#[tokio::main]
async fn main() {
    let cli = Cli::parse();
    let result = match cli.command {
        Command::Devcenter(args) => devcenter_call(args).await,
        Command::Print(args) => print_call(args).await,
    };

    if let Err(error) = result {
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
    fn split_generated_keeps_markers() {
        let contents = "a<!-- BEGIN GENERATED x -->in the middle<!-- END GENERATED x -->b";
        assert_eq!(
            split_generated(contents, "x").unwrap(),
            ("a<!-- BEGIN GENERATED x -->", "<!-- END GENERATED x -->b")
        );
    }

    #[test]
    fn split_generated_errors_without_begin() {
        let contents = "a<!-- END GENERATED x -->b";
        assert_eq!(
            split_generated(contents, "x").unwrap_err().to_string(),
            "Article is missing `<!-- BEGIN GENERATED x -->`. Contents:\n\na<!-- END GENERATED x -->b"
        );
    }

    #[test]
    fn split_generated_errors_without_end_after_begin() {
        let contents = "<!-- END GENERATED x -->a<!-- BEGIN GENERATED x -->b";
        assert_eq!(
            split_generated(contents, "x").unwrap_err().to_string(),
            "Article is missing `<!-- END GENERATED x -->` after `<!-- BEGIN GENERATED x -->`. Contents:\n\n<!-- END GENERATED x -->a<!-- BEGIN GENERATED x -->b"
        );
    }

    #[test]
    fn get_help() {
        insta::assert_snapshot!(shared::help(Cli::command(), &[]), @r"
        Generate the Ruby and JRuby version tables in the Heroku Ruby Support Dev Center article

        Usage: support_article <COMMAND>

        Commands:
          print      Print the generated table HTML
          devcenter  Create the Dev Center article via the Dev Center private API
          help       Print this message or the help of the given subcommand(s)

        Options:
          -h, --help  Print help
        ");
    }

    #[test]
    fn get_print_help() {
        insta::assert_snapshot!(shared::help(Cli::command(), &["print"]), @r"
        Print the generated table HTML

        Usage: support_article print [OPTIONS] --gh-token <TOKEN>

        Options:
              --gh-token <TOKEN>
                  GitHub API token. e.g. `GITHUB_TOKEN=$(gh auth token) <command>` [env: GITHUB_TOKEN]
              --minimum-ruby-major-minor <MINIMUM_RUBY_MAJOR_MINOR>
                  Oldest Ruby `MAJOR.MINOR` line to list, such as `3.1` [default: 3.2]
              --minimum-jruby-major-minor <MINIMUM_JRUBY_MAJOR_MINOR>
                  Oldest JRuby `MAJOR.MINOR` line to list, such as `9.4` [default: 9.4]
              --ruby-inventory <RUBY_INVENTORY>
                  Path to the ruby inventory [default: ruby_inventory.toml]
              --jruby-inventory <JRUBY_INVENTORY>
                  Path to the jruby inventory [default: jruby_inventory.toml]
          -h, --help
                  Print help
        ");
    }
}
