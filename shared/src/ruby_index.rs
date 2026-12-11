//! Ruby Core's release index, `index.txt`, which lists every source archive on the Ruby download CDN.
//!
//! Ruby Core's release automation updates the index and purges its CDN cache after each upload, so a listed
//! release has a downloadable tarball.

use crate::{Error, MajorMinor, RubyDownloadVersion, UrlParseError, parse_url, with_retries};
use reqwest::Url;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::{Debug, Display};
use std::sync::LazyLock;
use std::time::Duration;

/// ```text
/// name	url	sha1	sha256	sha512
/// ruby-0.49	https://cache.ruby-lang.org/pub/ruby/1.0/ruby-0.49.tar.gz	f48c4e98aeb73b42a887466765d3199c509e0384	4ad1b6c76b19a04231598ecdf6a1ecf4ff1a32da48f6889a77d7b62c0b7ebde2	859951877c73dc7e8e2ba5f62464a43f49e4e6b808c6aa293fd52b78cbd99fd0f8f7612c7c530aeaaf8a8d9cd6d803c62f40557ec9505102c587cb88828b8203
/// ruby-0.50	https://cache.ruby-lang.org/pub/ruby/1.0/ruby-0.50.tar.gz	ee169677848f57950d01ff6515c80f58d3d1063f	8311017f7a0e32c3039e689f7517b87215f4c128fde6808ed6d30e4c55450ee5	53bd9e86c85fc80be28c19807dac061bec944ee4f3f33c715599c52fbc2b13967545e9f752cd011f7eea47d7294d6f6a07a0bec9ddb1472eb878a05944c92b46
/// ...
/// ruby-4.0.3	https://cache.ruby-lang.org/pub/ruby/4.0/ruby-4.0.3.tar.gz	619db0f25713a8f007d5889ae6e66ba0d31118e8	77964acc370d5c8375b9502e5ba6c13c03ef91ab9eb9f521c84fb42b9c9a6b0f	6fd12620869a9a36fa2e1cce302de42f429ab9e9fae1fe3b0901ca1a1b3a606a83feed87f4b76935beb715e8a750cf718f88afef2de4e866ad574b33abb12dbe
/// ruby-4.0.3	https://cache.ruby-lang.org/pub/ruby/4.0/ruby-4.0.3.tar.xz	faf1f3df171d2160116d190ca32b6b00e0338bfa	22cf6005d25bbe496b5ebe9224d63a1aaabfbfe02591bb5d612517c5a7836f29	5816fb264ce76df59f4bfe0cadceb45025fada2e61f2c14024d6b03f63d304820cddf94afcf82a4951fd12f3b0d9148683f856f3f2245d56042fc8407b6cbff5
/// ruby-4.0.3	https://cache.ruby-lang.org/pub/ruby/4.0/ruby-4.0.3.zip	d19d91723d7a19a34b860eee8544093f64c9d92f	a80f1a3162950cfc1ef70f066132005efbb817f7ab6f16dcc244e5f015aabbc2	48b18fc578b5d7cd362a549ff5091c749d0460122f5dc3701fd6dada8016253fe0e85c498e20943e1a7f360b1e9fd073939da00df4b0c8a1afdddc16c43e43bc
/// ruby-4.0.4	https://cache.ruby-lang.org/pub/ruby/4.0/ruby-4.0.4.tar.gz	3633db75e6b4848b509ecccc64704d8f4467f068	f35f6edfa3dabb3f723f9d0cf1906c6512ae77f4e412ab1e68cc6e91d230fa80	b0cc9af75ee25628483a32ecd5ea6477d637ee3c75795f411bc4ebde7d86ab754fddf96385cfc5955b9dbd016418cbd7178c82dad7876b2b7119238f5159ed3a
/// ruby-4.0.4	https://cache.ruby-lang.org/pub/ruby/4.0/ruby-4.0.4.tar.xz	9e070a8a78e6faa35382360b47526042657b236d	6ff9d2d6e75f5a6f997222ecc45f79209d663737eceb3689d1f42ab952673fb7	cccc041379fd4e46a736a5c10ccf81627766a7175113c34754797b915bebcd0ce821d9cd7b42cc616b0a1f9ee38eee5ab7560c1840fa6672819c293e498a3f6f
/// ruby-4.0.4	https://cache.ruby-lang.org/pub/ruby/4.0/ruby-4.0.4.zip	5edc7ce0adc2851a355673a5bb42b75efd4cf2b2	508bc83baed022c20671d69dd264e6783d61b89767b5d387c0f8efea00b62219	b5db7ba616c56bdac9a61362d88d6350c8a8b59b5d812c1395476db73cb60fb403994e0bc3285aa2f57acbef3e30bcfce4bee4c5c8433b39d8f0a7c6dbb9bd29
/// ```
pub static INDEX_URL: LazyLock<Url> = LazyLock::new(|| {
    parse_url("https://cache.ruby-lang.org/pub/ruby/index.txt")
        .expect("internal literal should be a valid URL")
});

const HEADER: [&str; 2] = ["name", "url"];

#[derive(Debug, thiserror::Error)]
pub enum IndexError {
    #[error("expected index header to start with `name` and `url` columns but it was `{0}`")]
    MissingHeader(RawRow),

    #[error("expected a `name` and `url` column in index row `{0}`")]
    RowMissingColumn(RawRow),

    #[error("expected index name to start with `ruby-` in row `{0}`")]
    RowUnexpectedName(RawRow),

    #[error("cannot parse a Ruby version from index\nrow: `{row}`\nerror: {source}")]
    CannotParse { row: RawRow, source: Error },

    #[error("Invalid url for `{0}`: {1}")]
    InvalidUrl(RubyDownloadVersion, UrlParseError),

    #[error("Ruby `{version}` URL expected to match `{expected}` but was `{listed}`")]
    UrlMismatch {
        version: RubyDownloadVersion,
        listed: String,
        expected: Url,
    },

    #[error(
        "Ruby `{version}` was listed without a tgz URL\nExpected: {expected}\nFound:\n{}",
        .urls.iter().map(|url| format!("  - {url}")).collect::<Vec<_>>().join("\n"),
        expected = .version.download_url(),
    )]
    MissingTgz {
        version: RubyDownloadVersion,
        urls: Vec<Url>,
    },
}

/// Full index file
#[derive(Clone, Eq, PartialEq, PartialOrd, Ord)]
pub struct RawIndex(String);

impl Debug for RawIndex {
    // Show first and last 10 lines
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let lines: Vec<&str> = self.0.lines().collect();
        if lines.len() <= 10 {
            return f.debug_tuple("RawIndex").field(&self.0).finish();
        }
        let (head, tail) = (&lines[..5], &lines[lines.len() - 5..]);
        let shown = format!(
            "{}\n... {} lines ...\n{}",
            head.join("\n"),
            lines.len() - 10,
            tail.join("\n")
        );
        f.debug_tuple("RawIndex").field(&shown).finish()
    }
}

/// One row of the index file
#[derive(Clone, Debug, Eq, PartialEq, PartialOrd, Ord)]
pub struct RawRow(String);

impl Display for RawRow {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        Display::fmt(&self.0, f)
    }
}

/// Fetches the body of [`INDEX_URL`].
///
/// # Errors
///
/// Returns [`Error::FailedRequest`] when the request still fails after retries.
pub async fn fetch_index() -> Result<RawIndex, Error> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .user_agent("heroku-ruby-builder")
        .build()
        .map_err(Error::FailedRequest)?;

    with_retries(|| async {
        client
            .get(INDEX_URL.clone())
            .send()
            .await?
            .error_for_status()?
            .text()
            .await
    })
    .await
    .map(RawIndex)
    .map_err(Error::FailedRequest)
}

pub fn known_versions(
    body: &RawIndex,
    minimum_version: &MajorMinor,
) -> (BTreeSet<RubyDownloadVersion>, Vec<IndexError>) {
    let RawIndex(body) = body;
    let mut versions: BTreeMap<RubyDownloadVersion, Vec<Url>> = BTreeMap::new();
    let mut errors = Vec::new();
    let mut lines = body.lines();
    let header = lines.next().unwrap_or_default();
    if header.split('\t').take(2).eq(HEADER) {
        for row in lines.filter(|row| !row.trim().is_empty()) {
            match ruby_url_row(row, minimum_version) {
                Ok(Some((version, url))) => {
                    versions.entry(version).or_default().push(url);
                }
                Ok(None) => {}
                Err(error) => errors.push(error),
            }
        }
    } else {
        errors.push(IndexError::MissingHeader(RawRow(header.to_string())));
    }
    let (with_tgz, without_tgz): (BTreeMap<_, _>, BTreeMap<_, _>) = versions
        .into_iter()
        .partition(|(version, urls)| urls.contains(&version.download_url()));
    errors.extend(
        without_tgz
            .into_iter()
            .map(|(version, urls)| IndexError::MissingTgz { version, urls }),
    );
    (with_tgz.into_keys().collect(), errors)
}

fn ruby_url_row(
    row: &str,
    minimum_version: &MajorMinor,
) -> Result<Option<(RubyDownloadVersion, Url)>, IndexError> {
    let mut columns = row.split('\t');
    let (Some(name), Some(url)) = (columns.next(), columns.next()) else {
        return Err(IndexError::RowMissingColumn(RawRow(row.to_string())));
    };
    let raw_version = name
        .strip_prefix("ruby-")
        .ok_or_else(|| IndexError::RowUnexpectedName(RawRow(row.to_string())))?;
    let major = raw_version
        .split_once('.')
        .and_then(|(major, _)| major.parse::<u32>().ok());
    if major.is_some_and(|major| major < minimum_version.major) {
        return Ok(None);
    }

    let version =
        RubyDownloadVersion::new(raw_version).map_err(|source| IndexError::CannotParse {
            row: RawRow(row.to_string()),
            source,
        })?;

    if &MajorMinor::from(&version) >= minimum_version {
        let url =
            parse_url(url).map_err(|source| IndexError::InvalidUrl(version.clone(), source))?;
        Ok(Some((version, url)))
    } else {
        Ok(None)
    }
}

/// Returns `None` for rows that are not a `.tar.gz` of a Ruby 2.0+ release.
fn index_version(
    row: &str,
    minimum_version: &MajorMinor,
) -> Result<Option<RubyDownloadVersion>, IndexError> {
    let mut columns = row.split('\t');
    let (Some(name), Some(url)) = (columns.next(), columns.next()) else {
        return Err(IndexError::RowMissingColumn(RawRow(row.to_string())));
    };
    if !url.ends_with(".tar.gz") {
        return Ok(None);
    }

    let raw_version = name
        .strip_prefix("ruby-")
        .ok_or_else(|| IndexError::RowUnexpectedName(RawRow(row.to_string())))?;
    let major = raw_version
        .split_once('.')
        .and_then(|(major, _)| major.parse::<u32>().ok());
    if major.is_some_and(|major| major < minimum_version.major) {
        return Ok(None);
    }

    let version =
        RubyDownloadVersion::new(raw_version).map_err(|source| IndexError::CannotParse {
            row: RawRow(row.to_string()),
            source,
        })?;
    if &MajorMinor::from(&version) < minimum_version {
        return Ok(None);
    }
    let expected = version.download_url();
    if url != expected.to_string() {
        return Err(IndexError::UrlMismatch {
            version,
            listed: url.to_string(),
            expected,
        });
    }
    Ok(Some(version))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::assert_matches;

    fn versions(body: &str) -> (Vec<String>, Vec<IndexError>) {
        let minimum = MajorMinor { major: 2, minor: 0 };
        let (versions, errors) = known_versions(&RawIndex(body.to_string()), &minimum);
        (versions.iter().map(ToString::to_string).collect(), errors)
    }

    #[test]
    fn known_versions_reads_tar_gz_rows() {
        let body = indoc::indoc! {"
            name\turl\tsha1\tsha256\tsha512
            ruby-4.0.10\thttps://cache.ruby-lang.org/pub/ruby/4.0/ruby-4.0.10.tar.gz\ta\tb\tc
            ruby-4.0.10\thttps://cache.ruby-lang.org/pub/ruby/4.0/ruby-4.0.10.tar.xz\ta\tb\tc
            ruby-4.0.10\thttps://cache.ruby-lang.org/pub/ruby/4.0/ruby-4.0.10.zip\ta\tb\tc
            ruby-4.1.0-preview2\thttps://cache.ruby-lang.org/pub/ruby/4.1/ruby-4.1.0-preview2.tar.gz\ta\tb\tc
            ruby-2.0.0-p0\thttps://cache.ruby-lang.org/pub/ruby/2.0/ruby-2.0.0-p0.tar.gz\ta\tb\tc
        "};

        let (versions, errors) = versions(body);
        assert_eq!(versions, vec!["2.0.0-p0", "4.0.10", "4.1.0-preview2"]);
        assert!(errors.is_empty(), "{errors:?}");
    }

    #[test]
    fn known_versions_skips_releases_before_ruby_2() {
        let body = indoc::indoc! {"
            name\turl\tsha1\tsha256\tsha512
            ruby-0.49\thttps://cache.ruby-lang.org/pub/ruby/1.0/ruby-0.49.tar.gz\ta\tb\tc
            ruby-1.1b9_01\thttps://cache.ruby-lang.org/pub/ruby/1.1b/ruby-1.1b9_01.tar.gz\ta\tb\tc
            ruby-1.9.0-0\thttps://cache.ruby-lang.org/pub/ruby/1.9/ruby-1.9.0-0.tar.gz\ta\tb\tc
            ruby-3.4.1\thttps://cache.ruby-lang.org/pub/ruby/3.4/ruby-3.4.1.tar.gz\ta\tb\tc
        "};

        let (versions, errors) = versions(body);
        assert_eq!(versions, vec!["3.4.1"]);
        assert!(errors.is_empty(), "{errors:?}");
    }

    #[test]
    fn known_versions_returns_partial_result_on_parse_failure() {
        let body = indoc::indoc! {"
            name\turl\tsha1\tsha256\tsha512
            ruby-4.doesnotparse.5\thttps://cache.ruby-lang.org/pub/ruby/4.0/ruby-4.doesnotparse.5.tar.gz\ta\tb\tc
            ruby-4.0.5\thttps://cache.ruby-lang.org/pub/ruby/4.0/ruby-4.0.5.tar.gz\ta\tb\tc
        "};

        let (versions, errors) = versions(body);
        assert_eq!(versions, vec!["4.0.5"]);
        assert_eq!(1, errors.len());
        assert_matches!(&errors[0], IndexError::CannotParse { .. });
    }

    #[test]
    fn known_versions_errors_when_tgz_url_is_not_the_download_url() {
        let body = indoc::indoc! {"
            name\turl\tsha1\tsha256\tsha512
            ruby-4.0.5\thttps://example.com/ruby-4.0.5.tar.gz\ta\tb\tc
        "};

        let (versions, errors) = versions(body);
        assert!(versions.is_empty());
        assert_matches!(&errors[..], [IndexError::MissingTgz { .. }]);
    }

    #[test]
    fn known_versions_errors_on_malformed_rows() {
        let body = indoc::indoc! {"
            name\turl\tsha1\tsha256\tsha512
            ruby-4.0.5
            jruby-4.0.5\thttps://cache.ruby-lang.org/pub/ruby/4.0/ruby-4.0.5.tar.gz\ta\tb\tc
        "};

        let (versions, errors) = versions(body);
        assert!(versions.is_empty());
        assert_matches!(
            &errors[..],
            [
                IndexError::RowMissingColumn(_),
                IndexError::RowUnexpectedName(_)
            ]
        );
    }

    #[test]
    fn known_versions_errors_without_header() {
        for body in ["", "<html>Not Found</html>", "name\turlx\tsha1"] {
            let (versions, errors) = versions(body);
            assert!(versions.is_empty());
            assert_matches!(&errors[..], [IndexError::MissingHeader(_)], "{body:?}");
        }
    }

    #[test]
    fn known_versions_errors_when_release_has_no_tgz() {
        let body = indoc::indoc! {"
            name\turl\tsha1\tsha256\tsha512
            ruby-4.0.5\thttps://cache.ruby-lang.org/pub/ruby/4.0/ruby-4.0.5.tar.gz\ta\tb\tc
            ruby-4.1.0\thttps://cache.ruby-lang.org/pub/ruby/4.1/ruby-4.1.0.tar.xz\ta\tb\tc
            ruby-4.1.0\thttps://cache.ruby-lang.org/pub/ruby/4.1/ruby-4.1.0.zip\ta\tb\tc
        "};

        let (versions, errors) = versions(body);
        assert_eq!(versions, vec!["4.0.5"]);
        assert_matches!(
            &errors[..],
            [IndexError::MissingTgz { version, urls, .. }]
                if version.to_string() == "4.1.0" && urls.len() == 2
        );
    }

    #[test]
    fn known_versions_skips_releases_below_minimum() {
        let body = indoc::indoc! {"
            name\turl\tsha1\tsha256\tsha512
            ruby-3.1.4\thttps://cache.ruby-lang.org/pub/ruby/3.1/ruby-3.1.4.tar.xz\ta\tb\tc
            ruby-3.2.0\thttps://cache.ruby-lang.org/pub/ruby/3.2/ruby-3.2.0.tar.gz\ta\tb\tc
        "};

        let minimum = MajorMinor { major: 3, minor: 2 };
        let (versions, errors) = known_versions(&RawIndex(body.to_string()), &minimum);
        let versions: Vec<String> = versions.iter().map(ToString::to_string).collect();
        assert_eq!(versions, vec!["3.2.0"]);
        assert!(errors.is_empty(), "{errors:?}");
    }
}
