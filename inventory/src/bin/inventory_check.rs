use bullet_stream::global::print;
use clap::Parser;
use fs_err as fs;
use shared::NonEmpty;
use shared::inventory::{AllowedChanges, inventory_check};
use shared::s3::S3Host;
use std::error::Error;
use std::path::PathBuf;

/// Checks the changed contents of an inventory file exist on Heroku S3 w/ correct checksums
#[derive(Parser, Debug)]
struct Args {
    /// Path to the inventory file to compare against.
    #[arg(long)]
    old: PathBuf,

    /// Path to the new inventory file.
    #[arg(long)]
    new: PathBuf,

    /// By default only additions and changes are allowed. Set this flag to allow removals.
    #[arg(long, env = "ALLOW_INVENTORY_CHANGE")]
    allow_inventory_change: bool,
}

#[derive(Debug, Clone, Default)]
struct Hosts {
    s3_host: S3Host,
}

async fn call(args: &Args, hosts: &Hosts) -> Result<(), NonEmpty<Box<dyn Error>>> {
    let allowed = if args.allow_inventory_change {
        AllowedChanges::Any
    } else {
        AllowedChanges::AddOrChange
    };
    let old = fs::read_to_string(&args.old).map_err(|error| NonEmpty::new(error.into()))?;
    let new = fs::read_to_string(&args.new).map_err(|error| NonEmpty::new(error.into()))?;
    match inventory_check(&old, &new, allowed, &hosts.s3_host)
        .await
        .map_err(|errors| errors.map(|error| Box::new(error) as Box<dyn Error>))?
    {
        Some(changes) => {
            print::bullet(format!("Changes: {}", changes.len()));
            for change in &changes {
                print::sub_bullet(change.to_string());
            }
        }
        None => print::bullet("No changes"),
    }
    Ok(())
}

#[tokio::main]
async fn main() {
    let args = Args::parse();
    if let Err(errors) = call(&args, &Hosts::default()).await {
        print::error("❌ Command failed ❌");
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
    use httpmock::prelude::*;
    use std::str::FromStr;

    #[test]
    fn get_help() {
        insta::assert_snapshot!(shared::help(Args::command(), &[]), @r"
        Checks the changed contents of an inventory file exist on Heroku S3 w/ correct checksums

        Usage: inventory_check [OPTIONS] --old <OLD> --new <NEW>

        Options:
              --old <OLD>               Path to the inventory file to compare against
              --new <NEW>               Path to the new inventory file
              --allow-inventory-change  By default only additions and changes are allowed. Set this flag to allow removals [env: ALLOW_INVENTORY_CHANGE=]
          -h, --help                    Print help
        ");
    }

    fn artifact(host: &str, version: &str, sha256: &str) -> String {
        let sha7 = &sha256[..7];
        indoc::formatdoc! {r#"
            [[artifacts]]
            version = "{version}"
            os = "linux"
            arch = "amd64"
            url = "{host}/heroku-24/amd64/ruby-{version}-{sha7}.tgz"
            checksum = "sha256:{sha256}"

            [artifacts.metadata]
            timestamp = "2026-12-16T12:00:00Z"
            distro_version = "24.04"
        "#}
    }

    fn run(server: &MockServer, old: &str, new: &str) -> Vec<String> {
        let dir = tempfile::tempdir().unwrap();
        let old_path = dir.path().join("old.toml");
        let new_path = dir.path().join("new.toml");
        fs::write(&old_path, old).unwrap();
        fs::write(&new_path, new).unwrap();

        let result = shared::silence_print(call(
            &Args::parse_from([
                "inventory_check",
                "--old",
                &old_path.display().to_string(),
                "--new",
                &new_path.display().to_string(),
            ]),
            &Hosts {
                s3_host: S3Host::from_str(server.base_url().as_str()).unwrap(),
            },
        ));
        result
            .err()
            .iter()
            .flat_map(|errors| errors.iter())
            .map(|error| error.to_string().replace(&server.base_url(), "[S3_HOST]"))
            .collect()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn downloads_only_added_artifacts() {
        let server = MockServer::start_async().await;
        let unchanged = server
            .mock_async(|when, then| {
                when.method(GET)
                    .path("/heroku-24/amd64/ruby-3.4.0-ab4a95a.tgz");
                then.status(200).body("ruby-3.4.0");
            })
            .await;
        let added = server
            .mock_async(|when, then| {
                when.method(GET)
                    .path("/heroku-24/amd64/ruby-3.4.1-dcb330b.tgz");
                then.status(200).body("ruby-3.4.1");
            })
            .await;

        let host = server.base_url();
        let old = artifact(
            &host,
            "3.4.0",
            "ab4a95a69dba00f57f241fdfc5a2e01ace282b7e36640127f88d9110289cd7c2",
        );
        let new = format!(
            "{old}\n{}",
            artifact(
                &host,
                "3.4.1",
                "dcb330b7807128424097fb87446ea4500856aa135bc7c3f414ab0143b104f1f7",
            )
        );

        assert_eq!(Vec::<String>::new(), run(&server, &old, &new));
        unchanged.assert_calls_async(0).await;
        added.assert_calls_async(1).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn rejects_an_added_artifact_with_the_wrong_checksum() {
        let server = MockServer::start_async().await;
        let added = server
            .mock_async(|when, then| {
                when.method(GET)
                    .path("/heroku-24/amd64/ruby-3.4.1-dcb330b.tgz");
                then.status(200).body("corrupted");
            })
            .await;

        let new = artifact(
            &server.base_url(),
            "3.4.1",
            "dcb330b7807128424097fb87446ea4500856aa135bc7c3f414ab0143b104f1f7",
        );

        let errors = run(&server, "artifacts = []", &new);
        added.assert_calls_async(1).await;
        insta::assert_debug_snapshot!(errors, @r#"
        [
            "[S3_HOST]/heroku-24/amd64/ruby-3.4.1-dcb330b.tgz: checksum mismatch, expected sha256:dcb330b7807128424097fb87446ea4500856aa135bc7c3f414ab0143b104f1f7 got sha256:3dbb3963d11aa418de8b61f846c3dbd5af43b40d252842adb823f90936fe6920",
        ]
        "#);
    }
}
