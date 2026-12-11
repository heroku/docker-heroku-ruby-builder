//! Ruby Core's release index, `index.txt`, which lists every source archive on the Ruby download CDN.
//!
//! Ruby Core's release automation updates the index and purges its CDN cache after each upload, so a listed
//! release has a downloadable tarball.

use crate::maybe_err::ResultVec;
use crate::{Error, RubyDownloadVersion, parse_url, with_retries};
use reqwest::Url;
use std::fmt::{Debug, Display};
use std::sync::LazyLock;
use std::time::Duration;

pub static INDEX_URL: LazyLock<Url> = LazyLock::new(|| {
    parse_url("https://cache.ruby-lang.org/pub/ruby/index.txt")
        .expect("internal literal should be a valid URL")
});

/// Releases before Ruby 2.0 use names like `1.1b9_01` and `1.9.0-0` that are not `major.minor.patch` versions.
const FIRST_PARSED_MAJOR: u32 = 2;

const HEADER: [&str; 2] = ["name", "url"];

#[derive(Debug, thiserror::Error)]
pub enum IndexEntryError {
    #[error("expected index header to start with `name` and `url` columns but it was `{0}`")]
    MissingHeader(RawRow),

    #[error("expected a `name` and `url` column in index row `{0}`")]
    RowMissingColumn(RawRow),

    #[error("expected index name to start with `ruby-` in row `{0}`")]
    RowUnexpectedName(RawRow),

    #[error("cannot parse a Ruby version from index\nrow: `{row}`\nerror: {source}")]
    CannotParse { row: RawRow, source: Error },

    #[error("Ruby {version} is listed at {listed} in the index but is downloaded from {expected}")]
    UrlMismatch {
        version: RubyDownloadVersion,
        listed: String,
        expected: Url,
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

/// Parses every Ruby 2.0+ release with a `.tar.gz` source tarball from the tab separated body of [`INDEX_URL`].
///
/// Fault tolerant. A row that cannot be parsed becomes an error without dropping the other releases.
pub fn index_versions(body: &RawIndex) -> ResultVec<RubyDownloadVersion, IndexEntryError> {
    let RawIndex(body) = body;
    let mut lines = body.lines();
    match lines.next() {
        Some(header) if header.split('\t').take(2).eq(HEADER) => lines
            .filter(|row| !row.trim().is_empty())
            .filter_map(|row| index_version(row).transpose())
            .collect(),
        header => vec![Err(IndexEntryError::MissingHeader(RawRow(
            header.unwrap_or_default().to_string(),
        )))]
        .into_iter()
        .collect(),
    }
}

/// Returns `None` for rows that are not a `.tar.gz` of a Ruby 2.0+ release.
fn index_version(row: &str) -> Result<Option<RubyDownloadVersion>, IndexEntryError> {
    let mut columns = row.split('\t');
    let (Some(name), Some(url)) = (columns.next(), columns.next()) else {
        return Err(IndexEntryError::RowMissingColumn(RawRow(row.to_string())));
    };
    if !url.ends_with(".tar.gz") {
        return Ok(None);
    }

    let raw_version = name
        .strip_prefix("ruby-")
        .ok_or_else(|| IndexEntryError::RowUnexpectedName(RawRow(row.to_string())))?;
    let major = raw_version
        .split_once('.')
        .and_then(|(major, _)| major.parse::<u32>().ok());
    if major.is_some_and(|major| major < FIRST_PARSED_MAJOR) {
        return Ok(None);
    }

    let version =
        RubyDownloadVersion::new(raw_version).map_err(|source| IndexEntryError::CannotParse {
            row: RawRow(row.to_string()),
            source,
        })?;
    let expected = version.download_url();
    if url != expected.to_string() {
        return Err(IndexEntryError::UrlMismatch {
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

    fn versions(body: &str) -> (Vec<String>, Vec<IndexEntryError>) {
        let mut errors = Vec::new();
        let versions = index_versions(&RawIndex(body.to_string()))
            .unwrap_drain_errs(&mut errors)
            .iter()
            .map(ToString::to_string)
            .collect();
        (versions, errors)
    }

    #[test]
    fn index_versions_reads_tar_gz_rows() {
        let body = indoc::indoc! {"
            name\turl\tsha1\tsha256\tsha512
            ruby-4.0.10\thttps://cache.ruby-lang.org/pub/ruby/4.0/ruby-4.0.10.tar.gz\ta\tb\tc
            ruby-4.0.10\thttps://cache.ruby-lang.org/pub/ruby/4.0/ruby-4.0.10.tar.xz\ta\tb\tc
            ruby-4.0.10\thttps://cache.ruby-lang.org/pub/ruby/4.0/ruby-4.0.10.zip\ta\tb\tc
            ruby-4.1.0-preview2\thttps://cache.ruby-lang.org/pub/ruby/4.1/ruby-4.1.0-preview2.tar.gz\ta\tb\tc
            ruby-2.0.0-p0\thttps://cache.ruby-lang.org/pub/ruby/2.0/ruby-2.0.0-p0.tar.gz\ta\tb\tc
        "};

        let (versions, errors) = versions(body);
        assert_eq!(versions, vec!["4.0.10", "4.1.0-preview2", "2.0.0-p0"]);
        assert!(errors.is_empty(), "{errors:?}");
    }

    #[test]
    fn index_versions_skips_releases_before_ruby_2() {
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
    fn index_versions_returns_partial_result_on_parse_failure() {
        let body = indoc::indoc! {"
            name\turl\tsha1\tsha256\tsha512
            ruby-4.doesnotparse.5\thttps://cache.ruby-lang.org/pub/ruby/4.0/ruby-4.doesnotparse.5.tar.gz\ta\tb\tc
            ruby-4.0.5\thttps://cache.ruby-lang.org/pub/ruby/4.0/ruby-4.0.5.tar.gz\ta\tb\tc
        "};

        let (versions, errors) = versions(body);
        assert_eq!(versions, vec!["4.0.5"]);
        assert_eq!(1, errors.len());
        assert_matches!(&errors[0], IndexEntryError::CannotParse { .. });
    }

    #[test]
    fn index_versions_errors_when_url_is_not_the_download_url() {
        let body = indoc::indoc! {"
            name\turl\tsha1\tsha256\tsha512
            ruby-4.0.5\thttps://example.com/ruby-4.0.5.tar.gz\ta\tb\tc
        "};

        let (versions, errors) = versions(body);
        assert!(versions.is_empty());
        assert_matches!(&errors[..], [IndexEntryError::UrlMismatch { .. }]);
    }

    #[test]
    fn index_versions_errors_on_malformed_rows() {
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
                IndexEntryError::RowMissingColumn(_),
                IndexEntryError::RowUnexpectedName(_)
            ]
        );
    }

    #[test]
    fn index_versions_errors_without_header() {
        for body in ["", "<html>Not Found</html>", "name\turlx\tsha1"] {
            let (versions, errors) = versions(body);
            assert!(versions.is_empty());
            assert_matches!(&errors[..], [IndexEntryError::MissingHeader(_)], "{body:?}");
        }
    }
}
