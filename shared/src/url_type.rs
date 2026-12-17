//! Structs and logic for strong [`Url`] based types
//!
//! - [`UrlOrigin`] A base URL without a path, guaranteed to be http/https
//! - [`UrlPath`] A path e.g. for `https://example.com/heroku` the path is `/heroku`

use crate::{NonEmpty, UrlParseError, parse_url};
use std::{cell::RefCell, fmt::Display, ops::Deref, sync::LazyLock};
use url::{SyntaxViolation, Url};

static EXAMPLE_DOTCOM: LazyLock<Url> =
    LazyLock::new(|| parse_url("http://example.com").expect("static variable is valid url"));

/// Path part of a Url e.g. for `https://example.com/heroku` the path is `/heroku`
///
/// Guaranteed to never be empty, but may be a bare slash `/`
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct UrlPath(String);

impl Display for UrlPath {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        Display::fmt(&self.0, f)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum UrlPathError {
    #[error(
        "expected `{input}` to be a valid URL path, but it has syntax violations: {list}",
        list = .violations.iter().map(ToString::to_string).collect::<Vec<_>>().join(", ")
    )]
    SyntaxViolation {
        input: String,
        violations: NonEmpty<SyntaxViolation>,
    },

    #[error("expected `{input}` to be a valid relative URL path, but it is not: {source}")]
    InvalidRelative {
        input: String,
        #[source]
        source: url::ParseError,
    },

    #[error(
        "Expected `{input}` to round trip unchanged through `join().path()` but it did not. Got `{join_path}`"
    )]
    JoinPathRoundTrip { input: String, join_path: String },
}

impl TryFrom<&str> for UrlPath {
    type Error = UrlPathError;

    fn try_from(path: &str) -> Result<Self, Self::Error> {
        join_path_syntax_violations(&EXAMPLE_DOTCOM, path)?;

        Ok(UrlPath(path.to_owned()))
    }
}

fn join_path_syntax_violations(base: &Url, path: &str) -> Result<Url, UrlPathError> {
    let violations = RefCell::new(Vec::new());
    let record = |violation| violations.borrow_mut().push(violation);
    // Functionally the same logic as Url::join()
    let parsed = Url::options()
        .base_url(Some(base))
        .syntax_violation_callback(Some(&record))
        .parse(path);
    if let Ok(violations) = NonEmpty::try_from(violations.into_inner()) {
        Err(UrlPathError::SyntaxViolation {
            input: path.to_owned(),
            violations,
        })
    } else {
        let join_path = parsed.map_err(|source| UrlPathError::InvalidRelative {
            input: path.to_owned(),
            source,
        })?;

        if join_path.path() != path {
            Err(UrlPathError::JoinPathRoundTrip {
                input: path.to_owned(),
                join_path: join_path.path().to_owned(),
            })
        } else {
            Ok(join_path)
        }
    }
}

impl Deref for UrlPath {
    type Target = str;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

/// Valid base of web requests
///
/// Must be `http` or `https`. Does not contain any path, query, or fragment.
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct UrlOrigin(Url);

impl Deref for UrlOrigin {
    type Target = Url;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl Display for UrlOrigin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        Display::fmt(&self.0, f)
    }
}

impl UrlOrigin {
    pub fn at_path(&self, path: &UrlPath) -> Url {
        let mut url = self.0.to_owned();
        url.set_path(path.deref());
        url
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum UrlOriginError {
    #[error("expected URL `{0}` to have an `http` or `https` scheme, but it was `{scheme}`", scheme = .0.scheme())]
    SchemeNotHttp(Url),

    #[error(transparent)]
    InvalidUrl(#[from] UrlParseError),

    #[error("expected URL `{actual}` to be an origin `{expected}`, but it was not")]
    NotOrigin { expected: UrlOrigin, actual: Url },
}

impl TryFrom<&str> for UrlOrigin {
    type Error = UrlOriginError;

    fn try_from(url: &str) -> Result<Self, Self::Error> {
        UrlOrigin::try_from(&parse_url(url)?)
    }
}

impl TryFrom<&Url> for UrlOrigin {
    type Error = UrlOriginError;

    fn try_from(url: &Url) -> Result<Self, Self::Error> {
        if !matches!(url.scheme(), "http" | "https") {
            return Err(UrlOriginError::SchemeNotHttp(url.clone()));
        }
        let origin = UrlOrigin(
            parse_url(&url.origin().ascii_serialization())
                .expect("http(s) origin serialization is a valid URL"),
        );
        if origin.0 == *url {
            Ok(origin)
        } else {
            Err(UrlOriginError::NotOrigin {
                expected: origin,
                actual: url.clone(),
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn url(input: &str) -> Url {
        parse_url(input).unwrap()
    }

    #[test]
    fn url_origin_accepts_domain_with_and_without_port() {
        for input in [
            "http://localhost:5000",
            "https://example.com",
            "https://example.com/",
        ] {
            assert!(
                UrlOrigin::try_from(input).is_ok(),
                "expected `{input}` to be an origin"
            );
        }
    }

    #[test]
    fn url_origin_drops_default_port() {
        assert_eq!(
            "https://example.com/",
            UrlOrigin::try_from("https://example.com:443")
                .unwrap()
                .as_str()
        );
    }

    #[test]
    fn url_origin_accepts_ip_with_and_without_port() {
        for input in [
            "http://127.0.0.1:5000",
            "http://[::1]:5000",
            "http://127.0.0.1",
        ] {
            assert!(
                UrlOrigin::try_from(input).is_ok(),
                "expected `{input}` to be an origin"
            );
        }
    }

    #[test]
    fn url_origin_errors_when_scheme_not_http() {
        assert_eq!(
            Err(UrlOriginError::SchemeNotHttp(url("file:///tmp/example"))),
            UrlOrigin::try_from("file:///tmp/example")
        );
    }

    #[test]
    fn url_origin_errors_with_more_than_origin() {
        assert_eq!(
            Err(UrlOriginError::NotOrigin {
                expected: UrlOrigin::try_from("http://localhost:5000").unwrap(),
                actual: url("http://localhost:5000/path"),
            }),
            UrlOrigin::try_from("http://localhost:5000/path")
        );
        for input in [
            "https://example.com/?q=1",
            "https://example.com/#frag",
            "https://user:pass@example.com",
        ] {
            assert!(
                matches!(
                    UrlOrigin::try_from(input),
                    Err(UrlOriginError::NotOrigin { .. })
                ),
                "expected `{input}` to not be an origin"
            );
        }
    }

    #[test]
    fn url_origin_errors_on_invalid_url() {
        assert!(matches!(
            UrlOrigin::try_from("not a url"),
            Err(UrlOriginError::InvalidUrl(_))
        ));
    }

    #[test]
    fn url_origin_at_path() {
        assert_eq!(
            url("http://localhost:5000/pub/ruby/index.txt"),
            UrlOrigin::try_from("http://localhost:5000")
                .unwrap()
                .at_path(&UrlPath::try_from("/pub/ruby/index.txt").unwrap())
        );
    }

    #[test]
    fn join_path_syntax_violations_accepts_a_plain_path() {
        assert_eq!(
            Ok(parse_url("http://example.com/pub/ruby/index.txt").unwrap()),
            join_path_syntax_violations(&EXAMPLE_DOTCOM, "/pub/ruby/index.txt")
        );
    }

    #[test]
    fn join_path_syntax_violations_reports_violations() {
        let violations = |path| match join_path_syntax_violations(&EXAMPLE_DOTCOM, path) {
            Err(UrlPathError::SyntaxViolation { violations, .. }) => {
                violations.into_iter().collect::<Vec<_>>()
            }
            other => panic!("expected `{path}` to have syntax violations, got {other:?}"),
        };

        assert_eq!(vec![SyntaxViolation::PercentDecode], violations("/a%zz"));
        assert_eq!(vec![SyntaxViolation::NonUrlCodePoint], violations("/a|b"));
        assert_eq!(vec![SyntaxViolation::NonUrlCodePoint], violations("/a b"));
        assert_eq!(
            vec![SyntaxViolation::EmbeddedCredentials],
            violations("//user@evil.com/x")
        );
        assert_eq!(
            vec![SyntaxViolation::ExpectedDoubleSlash],
            violations("///x")
        );
        assert_eq!(
            vec![
                SyntaxViolation::NonUrlCodePoint,
                SyntaxViolation::PercentDecode
            ],
            violations("/a|b%zz")
        );
    }

    #[test]
    fn join_path_syntax_violations_rejects_paths_join_changes() {
        let parse = |path| join_path_syntax_violations(&EXAMPLE_DOTCOM, path);

        // `?` starts a query
        assert_eq!(
            Err(UrlPathError::JoinPathRoundTrip {
                input: "/a?b".to_string(),
                join_path: "/a".to_string(),
            }),
            parse("/a?b")
        );
        // `//` starts a host
        assert_eq!(
            Err(UrlPathError::JoinPathRoundTrip {
                input: "//evil.com/x".to_string(),
                join_path: "/x".to_string(),
            }),
            parse("//evil.com/x")
        );
        assert!(matches!(
            parse("//example.com/x"),
            Err(UrlPathError::JoinPathRoundTrip { .. })
        ));
        // Dot segments are removed
        assert_eq!(
            Err(UrlPathError::JoinPathRoundTrip {
                input: "/./a".to_string(),
                join_path: "/a".to_string(),
            }),
            parse("/./a")
        );
        // No leading `/` resolves against the base path
        assert_eq!(
            Err(UrlPathError::JoinPathRoundTrip {
                input: "pub".to_string(),
                join_path: "/pub".to_string(),
            }),
            parse("pub")
        );
        assert_eq!(
            Err(UrlPathError::JoinPathRoundTrip {
                input: "".to_string(),
                join_path: "/".to_string(),
            }),
            parse("")
        );
    }

    #[test]
    fn join_path_syntax_violations_rejects_invalid_relative() {
        // Parse fails, but with no violation
        assert!(matches!(
            join_path_syntax_violations(&EXAMPLE_DOTCOM, "//[bad/x"),
            Err(UrlPathError::InvalidRelative { .. })
        ));
    }
}
