use fs_err::{self as fs, File, PathExt};
use fun_run::CommandWithName;
use libherokubuildpack::inventory::artifact::Arch;
use reqwest::header::HeaderMap;
use reqwest::{StatusCode, Url};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::LazyLock;
use std::time::Duration;

pub const MIN_RUBY_VERSION: &str = "3.2.1";
pub const MIN_JRUBY_VERSION: &str = "9.4.7.0";
pub static S3_BASE_URL: &str = "https://heroku-buildpack-ruby.s3.dualstack.us-east-1.amazonaws.com";
pub static S3_BASE: LazyLock<Url> =
    LazyLock::new(|| parse_url(S3_BASE_URL).expect("static variable is valid url"));

pub const MAX_RETRY_ATTEMPTS: u8 = 3;
#[cfg(not(test))]
pub const RETRY_DELAY: Duration = Duration::from_secs(1);
// Avoid real sleeps in unit tests; retry logic is still exercised, just without wall-clock delay.
#[cfg(test)]
pub const RETRY_DELAY: Duration = Duration::from_millis(0);

pub async fn with_retries<T, E, F, Fut>(f: F) -> Result<T, E>
where
    F: Fn() -> Fut,
    Fut: std::future::Future<Output = Result<T, E>>,
{
    with_retries_if(|_| true, f).await
}

/// Like [`with_retries`], but retries only errors for which `should_retry`
/// returns `true`; any other error is returned immediately.
pub async fn with_retries_if<T, E, F, Fut, P>(should_retry: P, f: F) -> Result<T, E>
where
    F: Fn() -> Fut,
    Fut: std::future::Future<Output = Result<T, E>>,
    P: Fn(&E) -> bool,
{
    let mut attempts = 0;
    loop {
        attempts += 1;
        match f().await {
            Ok(val) => return Ok(val),
            Err(error) => {
                if attempts >= MAX_RETRY_ATTEMPTS || !should_retry(&error) {
                    return Err(error);
                }
                tokio::time::sleep(RETRY_DELAY).await;
            }
        }
    }
}

mod base_image;
pub mod devcenter;
mod download_ruby_version;
pub mod github;
pub mod inventory;
pub mod jruby_version;
mod major_minor;
pub mod maybe_err;
mod non_empty;
pub mod ruby_lang;

pub use base_image::{
    ALL_ARCHITECTURES, BaseImage, BuildTarget, UnknownDistroVersion, build_matrix,
};
pub use download_ruby_version::RubyDownloadVersion;
pub use jruby_version::JRubyVersion;
pub use major_minor::{MajorMinor, MajorMinorError};
pub use non_empty::{NonEmpty, NonEmptyError};

/// Appends the given string after the filename and before the `ends_with`
///
/// ```
/// use std::path::Path;
/// use shared::append_filename_with;
///
/// let path = Path::new("/tmp/file.txt");
/// let out = append_filename_with(path, "-lol", ".txt").unwrap();
/// assert_eq!(Path::new("/tmp/file-lol.txt"), out);
/// ```
///
/// Raises an error if the files doesn't exist or if the file name doesn't end with `ends_with`
pub fn append_filename_with(path: &Path, append: &str, ends_with: &str) -> Result<PathBuf, Error> {
    let parent = path
        .parent()
        .ok_or_else(|| Error::Other(format!("Cannot determine parent from {}", path.display())))?;
    let file_name = path
        .file_name()
        .ok_or_else(|| {
            Error::Other(format!(
                "Cannot determine file name from {}",
                path.display()
            ))
        })?
        .to_string_lossy();

    if !file_name.ends_with(ends_with) {
        Err(Error::Other(format!(
            "File name {file_name} does not end with {ends_with}"
        )))?;
    }
    let file_base = file_name.trim_end_matches(ends_with);

    Ok(parent.join(format!("{file_base}{append}{ends_with}")))
}

#[derive(Debug, Clone)]
pub struct TarDownloadPath(pub PathBuf);

impl AsRef<Path> for TarDownloadPath {
    fn as_ref(&self) -> &Path {
        &self.0
    }
}

pub fn untar_to_dir(tar_path: &TarDownloadPath, workspace: &Path) -> Result<(), Error> {
    fs::create_dir_all(workspace).map_err(Error::FsError)?;

    // Shelling out due to https://github.com/alexcrichton/tar-rs/issues/369
    let mut cmd = Command::new("bash");
    cmd.arg("-c");
    cmd.arg(format!(
        "tar xzf {tar_file} -C {out_dir}",
        tar_file = tar_path.as_ref().display(),
        out_dir = workspace.display()
    ));
    cmd.named_output().map_err(Error::CmdError)?;

    Ok(())
}

#[derive(thiserror::Error, Debug)]
pub enum Error {
    #[error("Command failed {0}")]
    CmdError(fun_run::CmdError),

    #[error("Invalid version {version} for stack {stack}. {reason}")]
    InvalidVersionForStack {
        version: String,
        stack: String,
        reason: String,
    },

    #[error("Cannot convert to integer {0}")]
    ParseIntError(std::num::ParseIntError),

    #[error("Failed to download {0}")]
    FailedRequest(reqwest::Error),

    #[error(transparent)]
    InvalidVersion(WinnowParseError),

    #[error("Ruby version {version} is not a valid gem version: {source}")]
    NotAGemVersion {
        version: String,
        source: gem_version::VersionError,
    },

    #[error("Error {0}")]
    FsError(std::io::Error),

    #[error("Could not copy body from {url} to {file} due to error {source}")]
    UrlToFileError {
        url: String,
        file: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("S3 check task failed: {0}")]
    S3CheckTask(#[source] tokio::task::JoinError),

    #[error(transparent)]
    S3Head(S3HeadError),

    #[error("Error {0}")]
    Other(String),
}

pub fn source_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .fs_err_canonicalize()
        .expect("Canonicalize source dir")
}

pub fn validate_version_for_stack(
    ruby_version: &RubyDownloadVersion,
    base_image: &BaseImage,
) -> Result<(), Error> {
    if base_image.name() == "heroku-22" && ruby_version.major() == 3 && ruby_version.minor() == 0 {
        return Err(Error::InvalidVersionForStack {
            version: ruby_version.bundler_format(),
            stack: base_image.to_string(),
            reason:
                "Cannot use Ruby 3.0 on Heroku 22 due to https://bugs.ruby-lang.org/issues/18658"
                    .to_string(),
        });
    }

    Ok(())
}

/// A string that failed to parse as a [`Url`].
#[derive(Debug, thiserror::Error)]
#[error("cannot parse `{input}` as a URL: {source}")]
pub struct UrlParseError {
    pub input: String,
    pub source: url::ParseError,
}

/// Winnow parse error
///
/// Holds the structured winnow [`ContextError`](winnow::error::ContextError)
#[derive(Debug)]
pub struct WinnowParseError {
    input: String,
    offset: usize,
    inner: winnow::error::ContextError,
}

impl std::fmt::Display for WinnowParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        writeln!(f, "{}", self.input)?;
        write!(f, "{:offset$}^", "", offset = self.offset)?;
        writeln!(f)?;
        write!(f, "{}", self.inner)
    }
}

impl std::error::Error for WinnowParseError {}

impl From<winnow::error::ParseError<&str, winnow::error::ContextError>> for WinnowParseError {
    fn from(error: winnow::error::ParseError<&str, winnow::error::ContextError>) -> Self {
        Self {
            input: (*error.input()).to_owned(),
            offset: error.offset(),
            inner: error.into_inner(),
        }
    }
}

/// Parse `input` as a [`Url`], keeping `input` in the error since [`url::ParseError`] omits it.
pub fn parse_url(input: &str) -> Result<Url, UrlParseError> {
    #[expect(clippy::disallowed_methods)]
    let parsed = Url::parse(input);
    parsed.map_err(|source| UrlParseError {
        input: input.to_owned(),
        source,
    })
}

/// The S3 URL of the object at `path`, relative to the bucket root.
pub fn s3_url(path: &Path) -> Url {
    let mut url = parse_url(S3_BASE_URL).expect("internal constant should be a valid URL");
    url.path_segments_mut()
        .expect("valid base URL")
        .extend(path.iter().map(|segment| segment.to_string_lossy()));
    url
}

/// Whether an artifact is on S3.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum S3Status {
    Present,
    Missing,
}

/// The S3 status of an artifact for each target in [`build_matrix`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct S3Presence(BTreeMap<BuildTarget, S3Status>);

impl S3Presence {
    /// Build targets without the artifact, ordered by base image then architecture.
    pub fn missing(&self) -> impl Iterator<Item = &BuildTarget> {
        self.0
            .iter()
            .filter(|(_, status)| **status == S3Status::Missing)
            .map(|(target, _)| target)
    }

    /// Base images with the artifact present for every one of their architectures.
    pub fn complete_base_images(&self) -> Vec<BaseImage> {
        BaseImage::all()
            .into_iter()
            .filter(|base_image| {
                base_image.archs().iter().all(|arch| {
                    let target = BuildTarget {
                        base_image: base_image.clone(),
                        arch: *arch,
                    };
                    self.0.get(&target) == Some(&S3Status::Present)
                })
            })
            .collect()
    }
}

/// Check concurrently whether the artifact at `url_for(target)` exists for each target in [`build_matrix`].
pub async fn s3_presence(url_for: impl Fn(&BuildTarget) -> Url) -> Result<S3Presence, Error> {
    let mut set = tokio::task::JoinSet::new();
    for target in build_matrix() {
        let url = url_for(&target);
        set.spawn(async move {
            s3_url_exists(url)
                .await
                .map(|headers| (target, headers.is_some()))
        });
    }

    let mut presence = BTreeMap::new();
    while let Some(result) = set.join_next().await {
        let (target, exists) = result.map_err(Error::S3CheckTask)??;
        let status = if exists {
            S3Status::Present
        } else {
            S3Status::Missing
        };
        presence.insert(target, status);
    }
    Ok(S3Presence(presence))
}

/// Performs an HTTP HEAD request to check if a URL returns a successful status.
pub async fn s3_url_exists(url: Url) -> Result<Option<HeaderMap>, Error> {
    with_retries(|| s3_url_exists_inner(url.clone()))
        .await
        .map_err(Error::S3Head)
}

pub async fn s3_head_urls(
    urls: impl IntoIterator<Item = Url>,
) -> (Vec<(Url, Option<HeaderMap>)>, Vec<S3HeadError>) {
    let mut set = tokio::task::JoinSet::new();
    for url in urls {
        set.spawn(async move {
            with_retries(|| s3_url_exists_inner(url.clone()))
                .await
                .map(|headers| (url, headers))
        });
    }

    let mut heads = Vec::new();
    let mut errors = Vec::new();
    while let Some(joined) = set.join_next().await {
        match joined {
            Ok(Ok(head)) => heads.push(head),
            Ok(Err(error)) => errors.push(error),
            Err(join_error) => errors.push(S3HeadError::JoinError(join_error)),
        }
    }
    (heads, errors)
}

/// A failed HEAD request to S3.
#[derive(Debug, thiserror::Error)]
pub enum S3HeadError {
    #[error("Failed to request S3: {0}")]
    Request(#[source] reqwest::Error),

    #[error("Unexpected status {status} checking {url}")]
    UnexpectedStatus { status: StatusCode, url: Url },

    #[error("S3 async task failed: {0}")]
    JoinError(#[source] tokio::task::JoinError),
}

async fn s3_url_exists_inner(url: Url) -> Result<Option<HeaderMap>, S3HeadError> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .build()
        .map_err(S3HeadError::Request)?;
    let response = client
        .head(url.clone())
        .send()
        .await
        .map_err(S3HeadError::Request)?;
    match response.status() {
        status if status.is_success() => Ok(Some(response.headers().clone())),
        StatusCode::NOT_FOUND | StatusCode::FORBIDDEN => Ok(None),
        status => Err(S3HeadError::UnexpectedStatus { status, url }),
    }
}

pub async fn download_tar(url: &str, path: &TarDownloadPath) -> Result<HeaderMap, Error> {
    with_retries(|| download_tar_inner(url, path)).await
}

async fn download_tar_inner(url: &str, path: &TarDownloadPath) -> Result<HeaderMap, Error> {
    use tokio::io::AsyncWriteExt;

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(300))
        .build()
        .map_err(Error::FailedRequest)?;
    let mut response = client
        .get(url)
        .send()
        .await
        .map_err(Error::FailedRequest)?
        .error_for_status()
        .map_err(Error::FailedRequest)?;
    let headers = response.headers().clone();

    // fs_err::tokio keeps the path-annotated error messages the codebase relies on.
    let mut dest = fs_err::tokio::File::create(path.as_ref())
        .await
        .map_err(Error::FsError)?;
    while let Some(chunk) = response.chunk().await.map_err(Error::FailedRequest)? {
        dest.write_all(&chunk)
            .await
            .map_err(|err| Error::UrlToFileError {
                url: url.to_string(),
                file: path.as_ref().to_path_buf(),
                source: err,
            })?;
    }
    dest.flush().await.map_err(Error::FsError)?;
    Ok(headers)
}

pub fn output_target_dir(
    base: &Path,
    base_image: &BaseImage,
    cpu_architecture: Option<&Arch>,
) -> PathBuf {
    let target = if let Some(arch) = cpu_architecture {
        PathBuf::from(base_image.to_string()).join(arch.to_string())
    } else {
        PathBuf::from(base_image.to_string())
    };
    base.join(target)
}

pub fn output_ruby_tar_path(
    output: &Path,
    version: &RubyDownloadVersion,
    base_image: &BaseImage,
    cpu_architecture: Option<&Arch>,
) -> PathBuf {
    output_target_dir(output, base_image, cpu_architecture)
        .join(format!("ruby-{}.tgz", version.bundler_format()))
}

pub fn tar_dir_to_file(compiled_dir: &Path, tar_file: &File) -> Result<(), Error> {
    let enc = flate2::write::GzEncoder::new(tar_file, flate2::Compression::best());

    let mut tar = tar::Builder::new(enc);
    // When set to true,  `follow_symlinks` will duplicate internal symlinks which increases the resulting file size
    tar.follow_symlinks(false);
    tar.append_dir_all("", compiled_dir)
        .map_err(Error::FsError)?;
    tar.finish().map_err(Error::FsError)?;

    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BuildStatus {
    Success,
    Skipped,
}

impl BuildStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            BuildStatus::Success => "success",
            BuildStatus::Skipped => "skipped",
        }
    }
}

/// Appends `key=value` to the given file path. Used to write structured
/// metadata (e.g. to `$GITHUB_OUTPUT`) from build binaries.
///
/// Returns `Ok(())` when `path` is `None` (no-op), so callers can pass
/// the optional `--job-metadata` argument directly.
pub fn write_job_metadata(path: Option<&Path>, key: &str, value: &str) -> std::io::Result<()> {
    let Some(path) = path else { return Ok(()) };
    fs::OpenOptions::new()
        .append(true)
        .create(true)
        .open(path)
        .and_then(|mut file| writeln!(file, "{key}={value}"))
}

pub fn update_shebang(contents: String) -> Option<String> {
    if let Some(shebang) = contents.lines().next() {
        if shebang.starts_with("#!") && shebang.contains("/ruby") {
            Some(contents.replacen(shebang, "#!/usr/bin/env ruby", 1))
        } else {
            None
        }
    } else {
        None
    }
}

/// Returns help text for given command
#[track_caller]
pub fn help(cmd: clap::Command, args: &[&str]) -> String {
    let bin_name = std::path::Path::new(std::panic::Location::caller().file())
        .file_stem()
        .and_then(std::ffi::OsStr::to_str)
        .unwrap();

    cmd.try_get_matches_from(
        std::iter::once(bin_name)
            .chain(args.iter().copied())
            .chain(["--help"]),
    )
    .unwrap_err()
    .to_string()
    .lines()
    .map(str::trim_end)
    .collect::<Vec<_>>()
    .join("\n")
}

#[cfg(test)]
mod test {
    use super::*;
    use std::io::Read;
    use std::str::FromStr;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::thread;
    use tempfile::tempdir;
    use tiny_http::{Response, Server};

    #[test]
    fn minimum_versions_parse() {
        RubyDownloadVersion::new(MIN_RUBY_VERSION).unwrap();
        JRubyVersion::parse(MIN_JRUBY_VERSION).unwrap();
    }

    #[test]
    fn s3_url_joins_path_segments() {
        assert_eq!(
            s3_url(Path::new("heroku-24/amd64/ruby-3.4.1.tgz")).as_str(),
            format!("{S3_BASE_URL}/heroku-24/amd64/ruby-3.4.1.tgz")
        );
    }

    #[test]
    fn complete_base_images_need_every_arch() {
        let heroku_22 = BaseImage::new("heroku-22").unwrap();
        let heroku_24 = BaseImage::new("heroku-24").unwrap();
        let target = |base_image: &BaseImage, arch| BuildTarget {
            base_image: base_image.clone(),
            arch,
        };
        let presence = S3Presence(BTreeMap::from([
            (target(&heroku_22, Arch::Amd64), S3Status::Present),
            (target(&heroku_24, Arch::Amd64), S3Status::Present),
            (target(&heroku_24, Arch::Arm64), S3Status::Missing),
        ]));
        assert_eq!(presence.complete_base_images(), vec![heroku_22]);
        assert_eq!(
            presence.missing().collect::<Vec<_>>(),
            vec![&target(&heroku_24, Arch::Arm64)]
        );
    }

    #[test]
    fn test_update_shebang_with_ruby_shebang() {
        let contents = "#!/path/to/ruby\nprint 'Hello, world!'\n";
        let updated_contents = update_shebang(contents.to_string());
        assert_eq!(
            updated_contents,
            Some("#!/usr/bin/env ruby\nprint 'Hello, world!'\n".to_string())
        );
    }

    #[test]
    fn test_update_shebang_without_ruby_shebang() {
        let contents = "#!/path/to/python\nprint('Hello, world!')\n";
        let updated_contents = update_shebang(contents.to_string());
        assert_eq!(updated_contents, None);
    }

    #[test]
    fn test_update_shebang_with_empty_contents() {
        let contents = "";
        let updated_contents = update_shebang(contents.to_string());
        assert_eq!(updated_contents, None);
    }

    #[test]
    fn test_validate_version_for_stack() {
        assert!(
            validate_version_for_stack(
                &RubyDownloadVersion::from_str("2.7.3").unwrap(),
                &BaseImage::new("heroku-22").unwrap()
            )
            .is_ok()
        );

        assert!(
            validate_version_for_stack(
                &RubyDownloadVersion::from_str("3.0.0").unwrap(),
                &BaseImage::new("heroku-22").unwrap()
            )
            .is_err()
        );
    }

    #[test]
    fn test_output_tar_path_pre_24() {
        let output = PathBuf::from("/tmp");
        let version = RubyDownloadVersion::from_str("2.7.3").unwrap();
        let base_image = BaseImage::new("heroku-22").unwrap();

        let tar_path = output_ruby_tar_path(&output, &version, &base_image, None);

        // assert!(tar_path.is_absolute());
        assert_eq!(PathBuf::from("/tmp/heroku-22/ruby-2.7.3.tgz"), tar_path);
    }

    #[test]
    fn test_output_tar_path_post_24() {
        let output = PathBuf::from("/tmp");
        let version = RubyDownloadVersion::from_str("2.7.3").unwrap();
        let base_image = BaseImage::new("heroku-24").unwrap();
        let cpu_architecture = Arch::Amd64;

        let tar_path =
            output_ruby_tar_path(&output, &version, &base_image, Some(&cpu_architecture));

        assert_eq!(
            PathBuf::from("/tmp/heroku-24/amd64/ruby-2.7.3.tgz"),
            tar_path
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_with_retries_succeeds_first_attempt() {
        let attempts = AtomicUsize::new(0);
        let result: Result<&str, &str> = with_retries(|| {
            attempts.fetch_add(1, Ordering::SeqCst);
            async { Ok("ok") }
        })
        .await;

        assert_eq!(result, Ok("ok"));
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_with_retries_succeeds_after_transient_failures() {
        let attempts = AtomicUsize::new(0);
        let result: Result<&str, &str> = with_retries(|| {
            let attempt = attempts.fetch_add(1, Ordering::SeqCst) + 1;
            async move {
                if attempt < MAX_RETRY_ATTEMPTS as usize {
                    Err("transient")
                } else {
                    Ok("ok")
                }
            }
        })
        .await;

        assert_eq!(result, Ok("ok"));
        assert_eq!(attempts.load(Ordering::SeqCst), MAX_RETRY_ATTEMPTS as usize);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_with_retries_gives_up_after_max_attempts() {
        let attempts = AtomicUsize::new(0);
        let result: Result<&str, &str> = with_retries(|| {
            attempts.fetch_add(1, Ordering::SeqCst);
            async { Err("always fails") }
        })
        .await;

        assert_eq!(result, Err("always fails"));
        assert_eq!(attempts.load(Ordering::SeqCst), MAX_RETRY_ATTEMPTS as usize);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_download_tar() {
        let server = Server::http("127.0.0.1:0").unwrap();
        let addr = format!("http://{}", server.server_addr());

        let response = Response::from_string("Hello, world!");
        thread::spawn(move || {
            let _ = server.recv().unwrap().respond(response);
        });

        let dir = tempdir().unwrap();
        let tar_path = TarDownloadPath(dir.path().join("file.tar"));

        download_tar(&addr, &tar_path).await.unwrap();

        let mut file = fs::File::open(tar_path.as_ref()).unwrap();
        let mut contents = String::new();
        file.read_to_string(&mut contents).unwrap();

        assert_eq!(contents, "Hello, world!");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_download_tar_404() {
        let server = Server::http("127.0.0.1:0").unwrap();
        let addr = format!("http://{}", server.server_addr());

        let response = Response::empty(tiny_http::StatusCode(404));
        thread::spawn(move || {
            let _ = server.recv().unwrap().respond(response);
        });

        let dir = tempdir().unwrap();
        let tar_path = TarDownloadPath(dir.path().join("file.tar"));

        let result = download_tar(&addr, &tar_path).await;

        assert!(result.is_err());
    }

    #[test]
    fn test_ruby_version_bundler_format() {
        assert_eq!(
            "3.1.2".to_string(),
            RubyDownloadVersion::new("3.1.2").unwrap().bundler_format()
        );

        assert_eq!(
            "3.1.2.preview1".to_string(),
            RubyDownloadVersion::new("3.1.2-preview1")
                .unwrap()
                .bundler_format()
        );
    }

    #[test]
    fn test_ruby_dir_format() {
        assert_eq!(
            "ruby-3.1.2".to_string(),
            RubyDownloadVersion::new("3.1.2").unwrap().dir_name_format()
        );

        assert_eq!(
            "ruby-3.1.2-preview1".to_string(),
            RubyDownloadVersion::new("3.1.2-preview1")
                .unwrap()
                .dir_name_format()
        );
    }

    #[test]
    fn bad_ruby_version() {
        assert!(RubyDownloadVersion::new("3.-1.2-preview1").is_err());
        assert!(RubyDownloadVersion::new("3.1").is_err());
        assert!(RubyDownloadVersion::new("3").is_err());
        assert!(RubyDownloadVersion::new("3-1").is_err());
    }

    #[test]
    fn test_ruby_download_url() {
        assert_eq!(
            "https://cache.ruby-lang.org/pub/ruby/3.0/ruby-3.0.2.tar.gz".to_string(),
            RubyDownloadVersion::new("3.0.2").unwrap().download_url()
        );

        assert_eq!(
            "https://cache.ruby-lang.org/pub/ruby/3.1/ruby-3.1.2.tar.gz".to_string(),
            RubyDownloadVersion::new("3.1.2").unwrap().download_url()
        );

        assert_eq!(
            "https://cache.ruby-lang.org/pub/ruby/3.1/ruby-3.1.2-preview1.tar.gz".to_string(),
            RubyDownloadVersion::new("3.1.2-preview1")
                .unwrap()
                .download_url()
        );
    }

    #[test]
    fn test_untar_to_dir() {
        let tempdir = tempfile::tempdir().unwrap();
        let temp_path = tempdir.path().join("ruby-3.3.1");
        fs::create_dir_all(&temp_path).unwrap();
        fs::write(temp_path.join("array.c"), "").unwrap();

        let bin_path = temp_path.join("bin");
        fs::create_dir_all(&bin_path).unwrap();
        fs::write(bin_path.join("gem"), "").unwrap();

        let temptar_dir = tempfile::tempdir().unwrap();
        let tar_path = temptar_dir.path().join("ruby-source-3.3.1.tgz");

        tar_dir_to_file(tempdir.path(), &fs::File::create(&tar_path).unwrap()).unwrap();

        let temp_out = tempfile::tempdir().unwrap();
        untar_to_dir(&TarDownloadPath(tar_path), temp_out.path()).unwrap();

        let filenames = filenames_in_path(temp_out.as_ref());
        assert_eq!(vec!["ruby-3.3.1".to_string()], filenames);

        let filenames = filenames_in_path(&temp_out.path().join("ruby-3.3.1"));
        assert!(filenames.iter().any(|name| *name == "array.c"));
    }

    #[test]
    fn test_build_status_as_str() {
        assert_eq!(BuildStatus::Success.as_str(), "success");
        assert_eq!(BuildStatus::Skipped.as_str(), "skipped");
    }

    #[test]
    fn test_write_job_metadata_writes_key_value() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("metadata");

        write_job_metadata(Some(&path), "status", "success").unwrap();
        write_job_metadata(Some(&path), "status", "skipped").unwrap();

        let contents = fs::read_to_string(&path).unwrap();
        assert_eq!(contents, "status=success\nstatus=skipped\n");
    }

    #[test]
    fn test_write_job_metadata_none_is_noop() {
        write_job_metadata(None, "status", "success").unwrap();
    }

    fn filenames_in_path(path: &Path) -> Vec<String> {
        let mut filenames = fs::read_dir(path)
            .unwrap()
            .filter_map(|entry| {
                entry.ok().and_then(|e| {
                    e.path()
                        .file_name()
                        .and_then(|n| n.to_str().map(String::from))
                })
            })
            .collect::<Vec<String>>();

        filenames.sort();
        filenames
    }
}
