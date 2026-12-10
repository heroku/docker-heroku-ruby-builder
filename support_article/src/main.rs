//! Generate the version tables in the Dev Center article "Heroku Ruby Support"
//!
//! ```term
//! $ cargo run --bin support_article -- --help
//! ```

use bullet_stream::global::print;
use clap::{Args, Parser, Subcommand};
use fs_err as fs;
use futures_util::TryFutureExt;
use indoc::formatdoc;
use shared::devcenter::{ArticleId, ArticleRead, Status};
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

    /// Publish changes to the Dev Center article via the private API.
    Devcenter(DevcenterArgs),
}

#[derive(Args, Debug)]
struct TableArgs {
    #[command(flatten)]
    github: GitHubTokenArg,

    /// Oldest Ruby `MAJOR.MINOR` line to list, such as `3.1`.
    #[arg(long, default_value_t = MajorMinor { major: 3, minor: 1 })]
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

    /// Whether to update the live, published article or stage a draft.
    #[arg(long, value_enum)]
    status: Status,

    #[command(flatten)]
    heroku_devcenter: devcenter::HerokuDevcenterTokenArg,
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
    print::h1("Heroku Ruby Support reference");

    let tables = generate(args.tables).await?;
    print::h2("Ruby Table");
    print::plain(tables.ruby.render()?);

    print::h2("JRuby Table");
    print::plain(tables.jruby.render()?);

    print::h2("Devcenter article");
    let id = ArticleId(698); // https://devcenter.heroku.com/articles/ruby-support-reference
    let token = args.heroku_devcenter.token;
    let article = devcenter::article_get(&token, id, None).await?;
    let content = replace_ruby_support(&article, &tables.ruby, &tables.jruby)?;

    match args.status {
        Status::Draft => {
            let staged = devcenter::staging_article_prepare(&token, &article, None)
                .and_then(|staging| {
                    devcenter::staging_article_update(&token, staging, &content, None)
                })
                .await?;
            print::bullet(format!("Staged {}", staged.edit_url(None)));
            print::sub_bullet(format!("Diff {}", staged.diff_url(None)));
        }
        Status::Published => {
            let updated = devcenter::article_update(&token, id, &content, None).await?;
            print::bullet(format!("Updated {}", updated.url()));
        }
    }

    Ok(())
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

/// Replaces markers embedded in <https://devcenter.heroku.com/admin/articles/698/edit> for embedding
/// the Ruby/JRuby tables <https://devcenter.heroku.com/articles/ruby-support-reference>
fn replace_ruby_support(
    article: &ArticleRead,
    ruby: &RubyTable,
    jruby: &JRubyTable,
) -> Result<String, BoxError> {
    let (before, after) = split_generated(article.content(), "ruby_versions_table")?;
    let replaced = format!("{before}\n{}\n{after}", ruby.render()?);
    let (before, after) = split_generated(&replaced, "jruby_versions_table")?;
    Ok(format!("{before}\n{}\n{after}", jruby.render()?))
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
    use shared::BaseImage;
    use shared::ruby_lang::BranchStatus;
    use support_article::jruby_table::{JRubyBuild, JRubyRelease};
    use support_article::ruby_table::RubyBuild;

    #[test]
    fn replace_ruby_support_replaces_both_tables_and_keeps_the_rest() {
        let heroku_24 = || BTreeSet::from([BaseImage::new("heroku-24").unwrap()]);
        let ruby = RubyTable::new(
            &[("3.4".parse().unwrap(), BranchStatus::NormalMaintenance)],
            &[RubyBuild {
                version: RubyDownloadVersion::new("3.4.1").unwrap(),
                base_images: heroku_24(),
            }],
            "3.4".parse().unwrap(),
        )
        .unwrap();
        let jruby = JRubyTable::new(
            &[JRubyBuild {
                release: JRubyRelease {
                    version: JRubyVersion::parse("10.0.2.0").unwrap(),
                    ruby_compat: RubyDownloadVersion::new("3.4.2").unwrap(),
                },
                base_images: heroku_24(),
            }],
            "10.0".parse().unwrap(),
        )
        .unwrap();
        let article = ArticleRead::new(
            ArticleId(698),
            indoc::indoc! {"
            Intro
            <!-- BEGIN GENERATED ruby_versions_table -->
            old ruby table
            <!-- END GENERATED ruby_versions_table -->
            Middle
            <!-- BEGIN GENERATED jruby_versions_table -->
            old jruby table
            <!-- END GENERATED jruby_versions_table -->
            Outro
        "},
        );

        let content = replace_ruby_support(&article, &ruby, &jruby)
            .unwrap()
            .replace(&ruby.render().unwrap(), "{ruby table}")
            .replace(&jruby.render().unwrap(), "{jruby table}");
        insta::assert_snapshot!(content, @r"
        Intro
        <!-- BEGIN GENERATED ruby_versions_table -->
        {ruby table}
        <!-- END GENERATED ruby_versions_table -->
        Middle
        <!-- BEGIN GENERATED jruby_versions_table -->
        {jruby table}
        <!-- END GENERATED jruby_versions_table -->
        Outro
        ");
    }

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
          devcenter  Publish changes to the Dev Center article via the private API
          help       Print this message or the help of the given subcommand(s)

        Options:
          -h, --help  Print help
        ");
    }

    #[test]
    fn get_print_help_devcenter() {
        insta::assert_snapshot!(shared::help(Cli::command(), &["devcenter"]), @r"
        Publish changes to the Dev Center article via the private API

        Usage: support_article devcenter [OPTIONS] --gh-token <TOKEN> --status <STATUS> --devcenter-token <TOKEN>

        Options:
              --gh-token <TOKEN>
                  GitHub API token. e.g. `GITHUB_TOKEN=$(gh auth token) <command>` [env: GITHUB_TOKEN]
              --minimum-ruby-major-minor <MINIMUM_RUBY_MAJOR_MINOR>
                  Oldest Ruby `MAJOR.MINOR` line to list, such as `3.1` [default: 3.1]
              --minimum-jruby-major-minor <MINIMUM_JRUBY_MAJOR_MINOR>
                  Oldest JRuby `MAJOR.MINOR` line to list, such as `9.4` [default: 9.4]
              --ruby-inventory <RUBY_INVENTORY>
                  Path to the ruby inventory [default: ruby_inventory.toml]
              --jruby-inventory <JRUBY_INVENTORY>
                  Path to the jruby inventory [default: jruby_inventory.toml]
              --status <STATUS>
                  Whether to update the live, published article or stage a draft [possible values: draft, published]
              --devcenter-token <TOKEN>
                  Heroku Dev Center API token. e.g. `HEROKU_DEVCENTER_API_TOKEN=$(heroku auth:token) <command>` [env: HEROKU_DEVCENTER_API_TOKEN]
          -h, --help
                  Print help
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
                  Oldest Ruby `MAJOR.MINOR` line to list, such as `3.1` [default: 3.1]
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
