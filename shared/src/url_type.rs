//! Structs and logic for strong [`Url`] based types
//!
//! - [`HttpHost`] A base URL without a path, guranteed to be http/https
//! - [`UrlPath`] A path e.g. for `https://example.com/heroku` the path is `/heroku`

use crate::{NonEmpty, UrlParseError, parse_url};
use std::{cell::RefCell, fmt::Display, net::SocketAddr, ops::Deref, sync::LazyLock};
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

    #[error(
        "Expected `{input}` to round trip unchanged through `set_path().path()` but it did not. Got `{set_path}`"
    )]
    SetPathRoundTrip { input: String, set_path: String },
}

impl TryFrom<&str> for UrlPath {
    type Error = UrlPathError;

    fn try_from(path: &str) -> Result<Self, Self::Error> {
        let base = &*EXAMPLE_DOTCOM;

        set_path_round_trip(base, path)?;
        if let Ok(violations) = NonEmpty::try_from(syntax_violations(base, path)) {
            return Err(UrlPathError::SyntaxViolation {
                input: path.to_owned(),
                violations,
            });
        }
        join_round_trip(base, path)?;

        Ok(UrlPath(path.to_owned()))
    }
}

fn set_path_round_trip(base: &Url, path: &str) -> Result<(), UrlPathError> {
    let mut url = base.clone();
    url.set_path(path);
    if url.path() == path {
        Ok(())
    } else {
        Err(UrlPathError::SetPathRoundTrip {
            input: path.to_owned(),
            set_path: url.path().to_owned(),
        })
    }
}

fn join_round_trip(base: &Url, path: &str) -> Result<(), UrlPathError> {
    let resolved = base
        .join(path)
        .map_err(|source| UrlPathError::InvalidRelative {
            input: path.to_owned(),
            source,
        })?;
    if resolved.path() == path {
        Ok(())
    } else {
        Err(UrlPathError::JoinPathRoundTrip {
            input: path.to_owned(),
            join_path: resolved.path().to_owned(),
        })
    }
}

fn syntax_violations(base: &Url, path: &str) -> Vec<SyntaxViolation> {
    let violations = RefCell::new(Vec::new());
    let record = |violation| violations.borrow_mut().push(violation);
    let _ = Url::options()
        .base_url(Some(base))
        .syntax_violation_callback(Some(&record))
        .parse(path);
    violations.into_inner()
}

impl Deref for UrlPath {
    type Target = str;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

/// Either a domain with an optional port or an ip address with a port
/// Does NOT carry a scheme
#[derive(Debug, Clone, PartialEq, Eq)]
enum QualifiedHost {
    /// Carries optional port
    Domain(String),
    Ip(SocketAddr),
}

impl Display for QualifiedHost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            QualifiedHost::Domain(domain) => write!(f, "{domain}"),
            QualifiedHost::Ip(addr) => write!(f, "{addr}"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum QualifiedHostError {
    #[error("expected URL `{0}` to have a host, but it did not")]
    CannotBeBase(Url),

    #[error("expected URL `{0}` with an IP address host to have an explicit port")]
    IpMissingPort(Url),
}

/// see [`QualifiedHost`]
fn qualified_host(url: &Url) -> Result<QualifiedHost, QualifiedHostError> {
    let host = url
        .host()
        .ok_or_else(|| QualifiedHostError::CannotBeBase(url.clone()))?;
    match (host, url.port()) {
        (url::Host::Domain(domain), Some(port)) => {
            Ok(QualifiedHost::Domain(format!("{domain}:{port}")))
        }
        (url::Host::Domain(domain), None) => Ok(QualifiedHost::Domain(domain.to_owned())),
        (_, None) => Err(QualifiedHostError::IpMissingPort(url.clone())),
        (url::Host::Ipv4(addr), Some(port)) => {
            Ok(QualifiedHost::Ip(SocketAddr::from((addr, port))))
        }
        (url::Host::Ipv6(addr), Some(port)) => {
            Ok(QualifiedHost::Ip(SocketAddr::from((addr, port))))
        }
    }
}

/// Valid base of web requests
///
/// Contains `<scheme>://<qualified-host> where scheme must be http or https
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct HttpHost(Url);

impl Deref for HttpHost {
    type Target = Url;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl Display for HttpHost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        Display::fmt(&self.0, f)
    }
}

impl HttpHost {
    pub fn at_path(&self, path: &UrlPath) -> Url {
        let mut url = self.0.to_owned();
        url.set_path(&path.deref());
        url
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum HttpHostError {
    #[error("expected URL `{0}` to have an `http` or `https` scheme, but it was `{scheme}`", scheme = .0.scheme())]
    SchemeNotHttp(Url),

    #[error(transparent)]
    Host(#[from] QualifiedHostError),

    #[error(transparent)]
    InvalidUrl(#[from] UrlParseError),

    #[error(
        "Expected URL to only contain scheme and qualified host `{expected}`, but it contained more `{actual}`"
    )]
    ExpectedActual { expected: HttpHost, actual: Url },
}

impl TryFrom<&str> for HttpHost {
    type Error = HttpHostError;

    fn try_from(url: &str) -> Result<Self, Self::Error> {
        let url = parse_url(url).map_err(HttpHostError::InvalidUrl)?;
        HttpHost::try_from(&url)
    }
}

impl TryFrom<&Url> for HttpHost {
    type Error = HttpHostError;

    fn try_from(url: &Url) -> Result<Self, Self::Error> {
        let scheme = url.scheme();
        if !matches!(scheme, "https" | "http") {
            return Err(HttpHostError::SchemeNotHttp(url.clone()));
        }
        let host = qualified_host(url).map_err(HttpHostError::Host)?;
        let http_host = HttpHost(
            parse_url(&format!("{scheme}://{host}")).expect("schem://host is always a valid url"),
        );

        if http_host
            .0
            .as_str()
            .strip_suffix("/")
            .unwrap_or(&http_host.0.as_str())
            == url.as_str().strip_suffix("/").unwrap_or(url.as_str())
        {
            Ok(http_host)
        } else {
            Err(HttpHostError::ExpectedActual {
                expected: http_host,
                actual: url.clone(),
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn host(input: &str) -> Result<String, QualifiedHostError> {
        qualified_host(&parse_url(input).unwrap()).map(|host| host.to_string())
    }

    #[test]
    fn qualified_host_keeps_domain_port() {
        assert_eq!(
            Ok("localhost:5000".to_string()),
            host("http://localhost:5000/path")
        );
        assert_eq!(Ok("example.com".to_string()), host("https://example.com"));
        assert_eq!(
            Ok("example.com".to_string()),
            host("https://example.com:443")
        );
    }

    #[test]
    fn qualified_host_formats_ip_with_port() {
        assert_eq!(
            Ok("127.0.0.1:5000".to_string()),
            host("http://127.0.0.1:5000")
        );
        assert_eq!(Ok("[::1]:5000".to_string()), host("http://[::1]:5000"));
    }

    #[test]
    fn qualified_host_errors_when_ip_has_no_port() {
        let url = parse_url("http://127.0.0.1").unwrap();
        assert_eq!(
            Err(QualifiedHostError::IpMissingPort(url)),
            host("http://127.0.0.1")
        );
    }

    #[test]
    fn qualified_host_errors_without_host() {
        let url = parse_url("file:///tmp/example").unwrap();
        assert_eq!(
            Err(QualifiedHostError::CannotBeBase(url)),
            host("file:///tmp/example")
        );
    }

    #[test]
    fn syntax_violations_reports_what_set_path_accepts() {
        let violations = |path| syntax_violations(&EXAMPLE_DOTCOM, path);

        assert_eq!(
            Vec::<SyntaxViolation>::new(),
            violations("/pub/ruby/index.txt")
        );
        assert_eq!(vec![SyntaxViolation::PercentDecode], violations("/a%zz"));
        assert_eq!(vec![SyntaxViolation::NonUrlCodePoint], violations("/a|b"));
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
    fn syntax_violations_does_not_report_valid_but_surprising_input() {
        let violations = |path| syntax_violations(&EXAMPLE_DOTCOM, path);

        // Valid syntax, but `?` starts a query and `//` starts a host
        assert_eq!(Vec::<SyntaxViolation>::new(), violations("/a?b"));
        assert_eq!(Vec::<SyntaxViolation>::new(), violations("//evil.com/x"));
        // Parse fails, but with no violation
        assert_eq!(Vec::<SyntaxViolation>::new(), violations("//[bad/x"));
    }

    #[test]
    fn set_path_round_trip_rejects_what_set_path_changes() {
        let round_trip = |path| set_path_round_trip(&EXAMPLE_DOTCOM, path);

        assert_eq!(Ok(()), round_trip("/pub/ruby/index.txt"));
        assert_eq!(
            Err(UrlPathError::SetPathRoundTrip {
                input: "/a?b".to_string(),
                set_path: "/a%3Fb".to_string(),
            }),
            round_trip("/a?b")
        );
        assert!(round_trip("/a b").is_err());
        assert!(round_trip("/./a").is_err());
        assert!(round_trip("pub").is_err());
        assert!(round_trip("").is_err());
    }

    #[test]
    fn set_path_round_trip_accepts_what_later_checks_catch() {
        let round_trip = |path| set_path_round_trip(&EXAMPLE_DOTCOM, path);

        // Caught by `join_round_trip`
        assert_eq!(Ok(()), round_trip("//evil.com/x"));
        // Caught by `syntax_violations`
        assert_eq!(Ok(()), round_trip("/a%zz"));
    }

    #[test]
    fn join_round_trip_rejects_paths_that_read_as_a_host() {
        let round_trip = |path| join_round_trip(&EXAMPLE_DOTCOM, path);

        assert_eq!(Ok(()), round_trip("/pub/ruby/index.txt"));
        assert_eq!(
            Err(UrlPathError::JoinPathRoundTrip {
                input: "//evil.com/x".to_string(),
                join_path: parse_url("http://evil.com/x").unwrap().path().to_owned(),
            }),
            round_trip("//evil.com/x")
        );
        assert!(matches!(
            round_trip("//example.com/x"),
            Err(UrlPathError::JoinPathRoundTrip { .. })
        ));
        assert!(matches!(
            round_trip("//[bad/x"),
            Err(UrlPathError::InvalidRelative { .. })
        ));
    }

    #[test]
    fn join_round_trip_accepts_what_only_syntax_violations_catches() {
        let round_trip = |path| join_round_trip(&EXAMPLE_DOTCOM, path);

        assert_eq!(Ok(()), round_trip("/a%zz"));
    }
}
