//! JRuby version related logic
//!
//! - [`JRubyVersion`] four-segment version scheme: `major.minor.patch.extra` (e.g. `9.4.7.0`).
//! - [`JRubyKeys`] S3 keys for a given JRuby binary

use crate::inventory::sha_seven;
use crate::s3::{S3Host, s3_url};
use crate::{
    ALL_ARCHITECTURES, BaseImage, MajorMinor, NonEmpty, RubyDownloadVersion, WinnowParseError,
    parse_url,
};
use gem_version::GemVersion;
use sha2::Sha256;
use sha2::digest::Output;
use std::fmt;
use std::path::{Path, PathBuf};
use url::Url;
use winnow::Parser;
use winnow::ascii::dec_uint;
use winnow::combinator::{eof, seq};
use winnow::error::{StrContext, StrContextValue};
use winnow::token::literal;

pub static MAVEN_URL: std::sync::LazyLock<Url> = std::sync::LazyLock::new(|| {
    parse_url("https://repo1.maven.org").expect("internal literal should be a valid URL")
});

/// Desired set of S3 keys to a JRuby binary
#[derive(Debug, Clone, Eq, PartialEq, PartialOrd, Ord, Hash)]
pub struct JRubyKeys(NonEmpty<PathBuf>);

impl JRubyKeys {
    pub fn new(
        version: &JRubyVersion,
        stdlib: &RubyDownloadVersion,
        base_image: &BaseImage,
    ) -> Self {
        let stack_dir = Path::new("").join(base_image.to_string());
        let mut output = NonEmpty::new(Path::new("jruby").join(format!("jruby-{version}.tgz")));
        output.push(stack_dir.join(Self::version_stdlib_tgz(version, stdlib)));
        for cpu_arch in ALL_ARCHITECTURES {
            output.push(
                stack_dir
                    .join(cpu_arch.to_string())
                    .join(Self::version_stdlib_tgz(version, stdlib)),
            );
        }
        Self(output)
    }

    pub fn primary_path(&self) -> &Path {
        self.0.first()
    }

    pub fn primary_url(&self, host: &S3Host) -> Url {
        s3_url(self.primary_path(), Some(host.host_url()))
    }

    pub fn sha_seven_path(&self, sha256: &Output<Sha256>) -> PathBuf {
        let primary = self.primary_path();
        let stem = primary
            .file_stem()
            .expect("primary path has a file name")
            .to_str()
            .expect("all S3 keys are UTF-8");
        primary.with_file_name(format!("{stem}-{}.tgz", sha_seven(sha256)))
    }

    fn version_stdlib_tgz(version: &JRubyVersion, stdlib: &RubyDownloadVersion) -> String {
        format!("ruby-{stdlib}-jruby-{version}.tgz")
    }

    pub fn relative_paths(&self) -> &NonEmpty<PathBuf> {
        &self.0
    }

    pub fn urls(&self, host: &S3Host) -> Vec<Url> {
        self.0
            .iter()
            .map(|path| s3_url(path, Some(host.host_url())))
            .collect()
    }
}

/// A parsed JRuby version: four numeric segments, `major.minor.patch.extra`.
///
/// Ordering is field-wise (major, then minor, then patch, then extra), so
/// `9.4.7.0 < 9.4.15.0 < 10.1.0.0`. Construct one by parsing a string via
/// [`JRubyVersion::parse`] or [`str::parse`]; the fields are kept private so
/// every value is guaranteed to have come through validation.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct JRubyVersion {
    major: u32,
    minor: u32,
    patch: u32,
    extra: u32,
}

impl JRubyVersion {
    /// Parse a version string like `9.4.7.0`. An ergonomic alternative to
    /// `FromStr`; delegates to it, so there is a single parsing implementation.
    pub fn parse(s: &str) -> Result<Self, WinnowParseError> {
        s.parse()
    }

    pub fn download_url(&self) -> Url {
        let mut url = MAVEN_URL.clone();
        url.set_path(&format!(
            "maven2/org/jruby/jruby-dist/{self}/jruby-dist-{self}-bin.tar.gz"
        ));
        url
    }
}

impl From<&JRubyVersion> for MajorMinor {
    fn from(version: &JRubyVersion) -> Self {
        MajorMinor {
            major: version.major,
            minor: version.minor,
        }
    }
}

impl From<&JRubyVersion> for GemVersion {
    fn from(version: &JRubyVersion) -> Self {
        version
            .to_string()
            .parse()
            .expect("four numeric segments are a valid GemVersion")
    }
}

impl TryFrom<&GemVersion> for JRubyVersion {
    type Error = WinnowParseError;

    fn try_from(value: &GemVersion) -> Result<Self, Self::Error> {
        value.to_string().parse()
    }
}

impl fmt::Display for JRubyVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}.{}.{}.{}",
            self.major, self.minor, self.patch, self.extra
        )
    }
}

impl serde::Serialize for JRubyVersion {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_string())
    }
}

impl std::str::FromStr for JRubyVersion {
    type Err = WinnowParseError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        parse_version.parse(s).map_err(|e| WinnowParseError {
            input: s.to_owned(),
            offset: e.offset(),
            inner: e.into_inner(),
        })
    }
}

/// A single version segment: a non-negative integer with no sign or whitespace.
fn segment(input: &mut &str) -> winnow::Result<u32> {
    dec_uint
        .context(StrContext::Expected(StrContextValue::Description(
            "non-negative integer",
        )))
        .parse_next(input)
}

/// The literal `.` separator between segments.
fn dot(input: &mut &str) -> winnow::Result<()> {
    literal('.')
        .context(StrContext::Expected(StrContextValue::CharLiteral('.')))
        .void()
        .parse_next(input)
}

fn parse_version(input: &mut &str) -> winnow::Result<JRubyVersion> {
    seq! {JRubyVersion {
        major: segment,
        _: dot,
        minor: segment,
        _: dot,
        patch: segment,
        _: dot,
        extra: segment,
        _: eof.context(StrContext::Expected(StrContextValue::Description("end of input"))),
    }}
    .context(StrContext::Label(
        "JRuby version (`<major>.<minor>.<patch>.<extra>`)",
    ))
    .parse_next(input)
}

#[cfg(test)]
mod tests {
    use super::*;
    use indoc::indoc;
    use std::str::FromStr;

    #[test]
    fn test_download_url() {
        assert_eq!(
            JRubyVersion::parse("9.4.7.0")
                .unwrap()
                .download_url()
                .as_str(),
            "https://repo1.maven.org/maven2/org/jruby/jruby-dist/9.4.7.0/jruby-dist-9.4.7.0-bin.tar.gz"
        );
    }

    #[test]
    fn test_jruby_keys() {
        let keys = JRubyKeys::new(
            &JRubyVersion::parse("9.4.7.0").unwrap(),
            &RubyDownloadVersion::new("4.0.10").unwrap(),
            &BaseImage::new("heroku-26").unwrap(),
        );

        assert_eq!(
            keys.relative_paths(),
            &[
                "jruby/jruby-9.4.7.0.tgz",
                "heroku-26/ruby-4.0.10-jruby-9.4.7.0.tgz",
                "heroku-26/amd64/ruby-4.0.10-jruby-9.4.7.0.tgz",
                "heroku-26/arm64/ruby-4.0.10-jruby-9.4.7.0.tgz"
            ]
            .map(PathBuf::from)
        );
        assert_eq!(keys.primary_path(), Path::new("jruby/jruby-9.4.7.0.tgz"));

        let sha256 = <Sha256 as sha2::Digest>::digest(b"jruby");
        assert_eq!(
            keys.sha_seven_path(&sha256),
            PathBuf::from(format!(
                "jruby/jruby-9.4.7.0-{}.tgz",
                &hex::encode(sha256)[..7]
            ))
        );

        assert_eq!(
            keys.urls(&S3Host::default()),
            &[
                "https://heroku-buildpack-ruby.s3.dualstack.us-east-1.amazonaws.com/jruby/jruby-9.4.7.0.tgz",
                "https://heroku-buildpack-ruby.s3.dualstack.us-east-1.amazonaws.com/heroku-26/ruby-4.0.10-jruby-9.4.7.0.tgz",
                "https://heroku-buildpack-ruby.s3.dualstack.us-east-1.amazonaws.com/heroku-26/amd64/ruby-4.0.10-jruby-9.4.7.0.tgz",
                "https://heroku-buildpack-ruby.s3.dualstack.us-east-1.amazonaws.com/heroku-26/arm64/ruby-4.0.10-jruby-9.4.7.0.tgz"
            ]
            .map(|string| crate::parse_url(string).unwrap())
        );
        assert_eq!(
            keys.urls(&S3Host::from_str("http://127.0.0.1:1234").unwrap()),
            &[
                "http://127.0.0.1:1234/jruby/jruby-9.4.7.0.tgz",
                "http://127.0.0.1:1234/heroku-26/ruby-4.0.10-jruby-9.4.7.0.tgz",
                "http://127.0.0.1:1234/heroku-26/amd64/ruby-4.0.10-jruby-9.4.7.0.tgz",
                "http://127.0.0.1:1234/heroku-26/arm64/ruby-4.0.10-jruby-9.4.7.0.tgz"
            ]
            .map(|string| crate::parse_url(string).unwrap())
        );
        assert_eq!(
            keys.primary_url(&S3Host::default()).as_str(),
            "https://heroku-buildpack-ruby.s3.dualstack.us-east-1.amazonaws.com/jruby/jruby-9.4.7.0.tgz"
        );
        assert_eq!(
            keys.primary_url(&S3Host::from_str("http://127.0.0.1:1234").unwrap())
                .as_str(),
            "http://127.0.0.1:1234/jruby/jruby-9.4.7.0.tgz"
        );
    }

    #[test]
    fn test_parse_valid_version() {
        let v = JRubyVersion::parse("9.4.7.0").unwrap();
        assert_eq!(v.major, 9);
        assert_eq!(v.minor, 4);
        assert_eq!(v.patch, 7);
        assert_eq!(v.extra, 0);
        assert_eq!(MajorMinor::from(&v), MajorMinor { major: 9, minor: 4 });
    }

    #[test]
    fn test_parse_invalid_versions() {
        assert!(JRubyVersion::parse("9.4.7").is_err());
        assert!(JRubyVersion::parse("9.4").is_err());
        assert!(JRubyVersion::parse("9").is_err());
        assert!(JRubyVersion::parse("").is_err());
        assert!(JRubyVersion::parse("9.4.7.0.1").is_err());
        assert!(JRubyVersion::parse("a.b.c.d").is_err());

        // A leading `+` is accepted by `u32::from_str` but is not a valid
        // JRuby version; winnow's `dec_uint` rejects it.
        assert!(JRubyVersion::parse("+9.4.1.0").is_err());
        // Leading whitespace, empty segments, a trailing dot, and `u32`
        // overflow are all rejected.
        assert!(JRubyVersion::parse(" 0.0.0.0").is_err());
        assert!(JRubyVersion::parse("9..7.0").is_err());
        assert!(JRubyVersion::parse("9.4.7.").is_err());
        assert!(JRubyVersion::parse("99999999999.0.0.0").is_err());
    }

    #[test]
    fn test_parse_error_renders_caret_diagnostic() {
        assert_eq!(
            indoc! {"
                +9.4.1.0
                ^
                invalid JRuby version (`<major>.<minor>.<patch>.<extra>`)
                expected non-negative integer"},
            JRubyVersion::parse("+9.4.1.0").unwrap_err().to_string(),
        );

        assert_eq!(
            indoc! {"
                9..1.0
                  ^
                invalid JRuby version (`<major>.<minor>.<patch>.<extra>`)
                expected non-negative integer"},
            JRubyVersion::parse("9..1.0").unwrap_err().to_string(),
        );

        assert_eq!(
            indoc! {"
                9.4.7.0 |
                       ^
                invalid JRuby version (`<major>.<minor>.<patch>.<extra>`)
                expected end of input"},
            JRubyVersion::parse("9.4.7.0 |").unwrap_err().to_string(),
        );
    }

    #[test]
    fn test_into_gem_version() {
        let v = JRubyVersion::parse("9.4.7.0").unwrap();
        assert_eq!(GemVersion::from(&v).to_string(), "9.4.7.0");
    }

    #[test]
    fn test_version_display() {
        assert_eq!(
            "9.4.7.0",
            JRubyVersion::parse("9.4.7.0").unwrap().to_string()
        );

        assert_eq!(
            "10.1.0.0",
            JRubyVersion::parse("10.1.0.0").unwrap().to_string()
        );
    }

    #[test]
    fn test_version_ordering() {
        let v940 = JRubyVersion::parse("9.4.0.0").unwrap();
        let v947 = JRubyVersion::parse("9.4.7.0").unwrap();
        let v9415 = JRubyVersion::parse("9.4.15.0").unwrap();
        let v94151 = JRubyVersion::parse("9.4.15.1").unwrap();
        let v1010 = JRubyVersion::parse("10.1.0.0").unwrap();

        assert!(v947 > v940);
        assert!(v9415 > v947);
        assert!(v94151 > v9415);
        assert!(v1010 > v94151);
        assert!(v940 < v947);
        assert_eq!(v947, JRubyVersion::parse("9.4.7.0").unwrap());
    }

    #[test]
    fn test_version_serialize_json() {
        let v = JRubyVersion::parse("9.4.7.0").unwrap();
        let json = serde_json::to_string(&v).unwrap();
        assert_eq!(json, "\"9.4.7.0\"");

        let versions = vec![
            JRubyVersion::parse("10.1.0.0").unwrap(),
            JRubyVersion::parse("9.4.15.0").unwrap(),
        ];
        let json = serde_json::to_string_pretty(&versions).unwrap();
        assert_eq!(json, "[\n  \"10.1.0.0\",\n  \"9.4.15.0\"\n]");
    }
}
