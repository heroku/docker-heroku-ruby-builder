use libherokubuildpack::inventory::artifact::Arch;
use std::cmp::Ordering;
use std::fmt::Display;
use std::str::FromStr;

use serde::{Deserialize, Serialize};
pub const ALL_ARCHITECTURES: &[Arch] = &[Arch::Amd64, Arch::Arm64];

static KNOWN_BASE_IMAGES: &[(&str, usize, &[Arch])] = &[
    ("heroku-22", 22, &[Arch::Amd64]),
    ("heroku-24", 24, &[Arch::Amd64, Arch::Arm64]),
    ("heroku-26", 26, &[Arch::Amd64, Arch::Arm64]),
];

#[derive(Debug, thiserror::Error)]
#[error("Invalid base image {0} must be one of {known}", known = KNOWN_BASE_IMAGES.iter().map(|(name, _, _)| format!("'{name}'")).collect::<Vec<_>>().join(", "))]
pub struct BaseImageError(String);

#[derive(Debug, thiserror::Error)]
#[error("distro_version {0} is not a known base image")]
pub struct UnknownDistroVersion(pub DistroVersion);

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct BaseImage {
    /// e.g. `26`
    distro_number: usize,
    /// e.g. `heroku-26`
    name: String,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct DistroVersion(String);

impl Display for DistroVersion {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl BaseImage {
    pub fn new(s: &str) -> Result<Self, BaseImageError> {
        KNOWN_BASE_IMAGES
            .iter()
            .find(|&&(name, _, _)| name == s)
            .map(|&(name, version, _)| Self {
                name: name.to_owned(),
                distro_number: version,
            })
            .ok_or_else(|| BaseImageError(s.to_owned()))
    }

    pub fn distro_version(&self) -> DistroVersion {
        DistroVersion(format!("{}.04", self.distro_number))
    }

    pub fn has_legacy_path(&self) -> bool {
        self.name == "heroku-22"
    }

    /// Every supported base image, oldest first.
    pub fn all() -> Vec<BaseImage> {
        KNOWN_BASE_IMAGES
            .iter()
            .map(|&(name, _, _)| BaseImage::new(name).expect("known base image"))
            .collect()
    }

    /// The architectures Ruby binaries are built for on this base image.
    pub fn archs(&self) -> &'static [Arch] {
        KNOWN_BASE_IMAGES
            .iter()
            .find(|&&(name, _, _)| name == self.name)
            .map(|&(_, _, archs)| archs)
            .expect("base images are only constructed from KNOWN_BASE_IMAGES")
    }
}

impl Display for BaseImage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.name)
    }
}

impl BaseImage {
    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn distro_number(&self) -> usize {
        self.distro_number
    }
}

impl TryFrom<&DistroVersion> for BaseImage {
    type Error = UnknownDistroVersion;

    fn try_from(distro_version: &DistroVersion) -> Result<Self, Self::Error> {
        BaseImage::all()
            .into_iter()
            .find(|base_image| &base_image.distro_version() == distro_version)
            .ok_or_else(|| UnknownDistroVersion(distro_version.clone()))
    }
}

impl FromStr for BaseImage {
    type Err = BaseImageError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        BaseImage::new(s)
    }
}

/// Every target Ruby binaries are built for.
pub fn build_matrix() -> Vec<BuildTarget> {
    BaseImage::all()
        .into_iter()
        .flat_map(|base_image| {
            base_image.archs().iter().map(move |arch| BuildTarget {
                base_image: base_image.clone(),
                arch: *arch,
            })
        })
        .collect()
}

/// One architecture of a base image that Ruby binaries are built for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildTarget {
    pub base_image: BaseImage,
    pub arch: Arch,
}

impl BuildTarget {
    /// [`Arch`] doesn't implement [`Ord`], so its name stands in for it.
    fn sort_key(&self) -> (&BaseImage, String) {
        (&self.base_image, self.arch.to_string())
    }
}

/// Orders by base image, then by architecture name.
impl Ord for BuildTarget {
    fn cmp(&self, other: &Self) -> Ordering {
        self.sort_key().cmp(&other.sort_key())
    }
}

impl PartialOrd for BuildTarget {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use std::collections::BTreeSet;

    #[test]
    fn base_images_sort_by_distro_number() {
        let heroku_98 = BaseImage {
            name: "heroku-98".to_owned(),
            distro_number: 98,
        };
        let heroku_100 = BaseImage {
            name: "heroku-100".to_owned(),
            distro_number: 100,
        };
        assert!(heroku_98 < heroku_100);
    }

    #[test]
    fn base_image_round_trips_through_distro_version() {
        for base_image in BaseImage::all() {
            assert_eq!(
                BaseImage::try_from(&base_image.distro_version()).unwrap(),
                base_image
            );
        }
        assert_eq!(
            BaseImage::try_from(&DistroVersion("20.04".to_owned()))
                .unwrap_err()
                .to_string(),
            "distro_version 20.04 is not a known base image"
        );
    }

    #[test]
    fn build_targets_order_by_base_image_then_arch() {
        let target = |name: &str, arch| BuildTarget {
            base_image: BaseImage::new(name).unwrap(),
            arch,
        };
        let targets = BTreeSet::from([
            target("heroku-24", Arch::Arm64),
            target("heroku-24", Arch::Amd64),
            target("heroku-22", Arch::Amd64),
            target("heroku-24", Arch::Arm64),
        ]);

        assert_eq!(
            targets.into_iter().collect::<Vec<_>>(),
            vec![
                target("heroku-22", Arch::Amd64),
                target("heroku-24", Arch::Amd64),
                target("heroku-24", Arch::Arm64),
            ]
        );
    }
}
