use crate::url_type::{HttpHost, HttpHostError};
use crate::{BaseImage, BuildTarget, Error, build_matrix, parse_url, with_retries};
use reqwest::header::HeaderMap;
use reqwest::{StatusCode, Url};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::LazyLock;
use std::time::Duration;

pub static S3_BASE: LazyLock<Url> = LazyLock::new(|| {
    parse_url("https://heroku-buildpack-ruby.s3.dualstack.us-east-1.amazonaws.com")
        .expect("static variable is valid url")
});

#[derive(Debug, Clone, Eq, PartialEq)]
pub struct S3Host(HttpHost);

impl TryFrom<&str> for S3Host {
    type Error = HttpHostError;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        let host = HttpHost::try_from(value)?;
        Ok(S3Host(host))
    }
}

impl S3Host {
    pub fn new(host: HttpHost) -> Self {
        Self(host)
    }

    pub fn host_url(&self) -> &Url {
        &self.0
    }
}

impl Default for S3Host {
    fn default() -> Self {
        Self(HttpHost::try_from(&*S3_BASE).expect("static variable is valid host"))
    }
}

/// The S3 URL of the object at `path`, relative to the bucket root.
pub fn s3_url(path: &Path, host: Option<&Url>) -> Url {
    let mut url = host.unwrap_or(&S3_BASE).clone();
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

#[cfg(test)]
mod test {
    use super::*;
    use libherokubuildpack::inventory::artifact::Arch;

    #[test]
    fn s3_url_joins_path_segments() {
        assert_eq!(
            s3_url(Path::new("heroku-24/amd64/ruby-3.4.1.tgz"), None),
            S3_BASE.join("heroku-24/amd64/ruby-3.4.1.tgz").unwrap()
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
}
