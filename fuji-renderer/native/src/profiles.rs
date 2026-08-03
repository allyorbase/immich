//! Hash-pinned Lightroom profile bundle loading.
//!
//! Profile payloads remain an external deployment mount. The renderer parses
//! them once at startup and shares immutable creative profiles between all
//! requests.

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::fs::{self, File};
use std::io::{self, BufReader, Read};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use sha2::{Digest, Sha256};

use crate::color::{ColorError, CreativeProfile, DcpProfile, RgbTable};

const MAX_PROFILE_BYTES: u64 = 4 * 1024 * 1024;

#[derive(Debug, Clone, Copy)]
struct ProfileSpec {
    slug: &'static str,
    dcp: &'static str,
    rgb_table: Option<&'static str>,
}

const PROFILE_SPECS: [ProfileSpec; 20] = [
    ProfileSpec {
        slug: "provia-standard",
        dcp: "dcp/provia-standard.dcp",
        rgb_table: None,
    },
    ProfileSpec {
        slug: "velvia-vivid",
        dcp: "dcp/velvia-vivid.dcp",
        rgb_table: None,
    },
    ProfileSpec {
        slug: "astia-soft",
        dcp: "dcp/astia-soft.dcp",
        rgb_table: None,
    },
    ProfileSpec {
        slug: "classic-chrome",
        dcp: "dcp/classic-chrome.dcp",
        rgb_table: None,
    },
    ProfileSpec {
        slug: "reala-ace-v2",
        dcp: "dcp/reala-ace-v2.dcp",
        rgb_table: None,
    },
    ProfileSpec {
        slug: "pro-neg-hi",
        dcp: "dcp/pro-neg-hi.dcp",
        rgb_table: None,
    },
    ProfileSpec {
        slug: "pro-neg-std",
        dcp: "dcp/pro-neg-std.dcp",
        rgb_table: None,
    },
    ProfileSpec {
        slug: "classic-neg",
        dcp: "dcp/provia-standard.dcp",
        rgb_table: Some("rgb-tables/classic-neg.rgbtable"),
    },
    ProfileSpec {
        slug: "nostalgic-neg",
        dcp: "dcp/provia-standard.dcp",
        rgb_table: Some("rgb-tables/nostalgic-neg.rgbtable"),
    },
    ProfileSpec {
        slug: "eterna-cinema",
        dcp: "dcp/eterna-cinema.dcp",
        rgb_table: None,
    },
    ProfileSpec {
        slug: "bleach-bypass",
        dcp: "dcp/provia-standard.dcp",
        rgb_table: Some("rgb-tables/bleach-bypass.rgbtable"),
    },
    ProfileSpec {
        slug: "acros",
        dcp: "dcp/acros.dcp",
        rgb_table: None,
    },
    ProfileSpec {
        slug: "acros-g-filter",
        dcp: "dcp/acros-g-filter.dcp",
        rgb_table: None,
    },
    ProfileSpec {
        slug: "acros-r-filter",
        dcp: "dcp/acros-r-filter.dcp",
        rgb_table: None,
    },
    ProfileSpec {
        slug: "acros-ye-filter",
        dcp: "dcp/acros-ye-filter.dcp",
        rgb_table: None,
    },
    ProfileSpec {
        slug: "monochrome",
        dcp: "dcp/monochrome.dcp",
        rgb_table: None,
    },
    ProfileSpec {
        slug: "monochrome-g-filter",
        dcp: "dcp/monochrome-g-filter.dcp",
        rgb_table: None,
    },
    ProfileSpec {
        slug: "monochrome-r-filter",
        dcp: "dcp/monochrome-r-filter.dcp",
        rgb_table: None,
    },
    ProfileSpec {
        slug: "monochrome-ye-filter",
        dcp: "dcp/monochrome-ye-filter.dcp",
        rgb_table: None,
    },
    ProfileSpec {
        slug: "sepia",
        dcp: "dcp/provia-standard.dcp",
        rgb_table: Some("rgb-tables/sepia.rgbtable"),
    },
];

const REQUIRED_SHA256: [(&str, &str); 22] = [
    (
        "dcp/adobe-standard.dcp",
        "a8eb3c16ddfce3e2a18c76a473fe1c920063244547356cabccf57a60c0aca2dd",
    ),
    (
        "dcp/adobe-standard-x100vi.dcp",
        "679f6ecb7b03d461f4c3452f6e801300571b9e2780ef74228c60db78c5c9eecc",
    ),
    (
        "dcp/acros.dcp",
        "d312500ffeabdad66ca55b9be2cb599910db5169a0015a32d8d9e8144f2e24d9",
    ),
    (
        "dcp/acros-g-filter.dcp",
        "5cd8eade772ee25aae3d52b14152a26c4e3fa6f0fc799f220eb5e5dd03adaf28",
    ),
    (
        "dcp/acros-r-filter.dcp",
        "ef591b0433765eb301ea6c49ab2d6d88976e45f29f3bacd9b785484d67ed52d6",
    ),
    (
        "dcp/acros-ye-filter.dcp",
        "821916237cfd07f6a956236ee79f7423ad14fbca6749550fa9cdc4bed35cef17",
    ),
    (
        "dcp/astia-soft.dcp",
        "fd97aa7b94c94f49e86e2fb31be2fd487cbf52d79ac035d4d79303f26b4c948c",
    ),
    (
        "dcp/classic-chrome.dcp",
        "80046c8b6fd623aaef36cbf95f42bfa8a0525b0e49fa50ad9c289cdc3852d2d8",
    ),
    (
        "dcp/eterna-cinema.dcp",
        "8705c628f17dab4a14a13e87d2b0330d33b55c5990cecc30dd50110b4b76afde",
    ),
    (
        "dcp/monochrome.dcp",
        "1967312fce5e5696dec3ee8e043d8c6c4062fbef9300f938435a1df83a9bfcfa",
    ),
    (
        "dcp/monochrome-g-filter.dcp",
        "2edd2750ae68a737878bf0d9e49bab32434beec1acfbd073d9dcb9eb080507c2",
    ),
    (
        "dcp/monochrome-r-filter.dcp",
        "3c7d55a53550ef3f5a73e2ff52da57ddafdef18578b9fd8e46e12ca4eff0bdb5",
    ),
    (
        "dcp/monochrome-ye-filter.dcp",
        "e084cf2cbdc94533b2a768d527376eb78bbf33c7d941d2f68d775edd4a7f669f",
    ),
    (
        "dcp/pro-neg-hi.dcp",
        "263c26a7dec7b07af2f01380daca2381477b23606b5d69385888651a91708db2",
    ),
    (
        "dcp/pro-neg-std.dcp",
        "2f36973c65a54f3556142139b8256c91115c310cf982c8c9e65ce6be8b95f30e",
    ),
    (
        "dcp/provia-standard.dcp",
        "f3d355c90739e2379537691c0ef4e4c552e452bc5f9a2eb0e7e8623da38398ca",
    ),
    (
        "dcp/reala-ace-v2.dcp",
        "59a59d1d5be465af1ae49917710a8af011c833b434355cf9b3c81d0205c65f23",
    ),
    (
        "dcp/velvia-vivid.dcp",
        "953484543eebb43b75bad202570ef182aee2abba5b3ba59f9bfcf00e796302f5",
    ),
    (
        "rgb-tables/bleach-bypass.rgbtable",
        "669324358aa733d6fc45789526a7ca49e5895743cc1945d5b8d5b0c5ac568068",
    ),
    (
        "rgb-tables/classic-neg.rgbtable",
        "cf203fb3ab0b7d1b2deeda418e4f903ca56ab5a5e4d368e378bd272662f383c9",
    ),
    (
        "rgb-tables/nostalgic-neg.rgbtable",
        "bbd4ef2db38f5ce253dc699c086ca945ccd85d9dc109f66d345b15e8569e0ec6",
    ),
    (
        "rgb-tables/sepia.rgbtable",
        "51e2e05bb5cdf3e7625c88323694c2296c83463107517f60cec5594ec4ee1bab",
    ),
];

#[derive(Debug)]
pub enum ProfileBundleError {
    Io(io::Error),
    InvalidRoot(String),
    Missing(String),
    Symlink(String),
    TooLarge(String),
    HashMismatch(String),
    Color { path: String, source: ColorError },
    UnknownProfile(String),
    UnsupportedCamera(String),
}

impl fmt::Display for ProfileBundleError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(formatter, "profile I/O failed: {error}"),
            Self::InvalidRoot(message) => formatter.write_str(message),
            Self::Missing(path) => write!(formatter, "required profile is missing: {path}"),
            Self::Symlink(path) => write!(formatter, "profile must not be a symlink: {path}"),
            Self::TooLarge(path) => write!(
                formatter,
                "profile exceeds {MAX_PROFILE_BYTES} bytes: {path}"
            ),
            Self::HashMismatch(path) => write!(
                formatter,
                "profile hash does not match the pinned bundle: {path}"
            ),
            Self::Color { path, source } => {
                write!(formatter, "cannot parse profile {path}: {source}")
            }
            Self::UnknownProfile(slug) => write!(formatter, "unknown profile slug: {slug}"),
            Self::UnsupportedCamera(model) => {
                write!(formatter, "no Adobe Standard profile for camera {model:?}")
            }
        }
    }
}

impl std::error::Error for ProfileBundleError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::Color { source, .. } => Some(source),
            _ => None,
        }
    }
}

impl From<io::Error> for ProfileBundleError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

#[derive(Debug)]
pub struct LoadedProfile {
    pub slug: &'static str,
    pub creative: CreativeProfile,
    pub baseline_exposure_ev: f64,
}

#[derive(Debug)]
pub struct ProfileBundle {
    root: PathBuf,
    profiles: HashMap<&'static str, Arc<LoadedProfile>>,
    adobe_standard: BTreeMap<&'static str, Arc<DcpProfile>>,
}

impl ProfileBundle {
    pub fn load(root: &Path) -> Result<Self, ProfileBundleError> {
        let root_metadata = fs::symlink_metadata(root).map_err(|error| {
            if error.kind() == io::ErrorKind::NotFound {
                ProfileBundleError::InvalidRoot(format!(
                    "profile root does not exist: {}",
                    root.display()
                ))
            } else {
                ProfileBundleError::Io(error)
            }
        })?;
        if !root_metadata.is_dir() || root_metadata.file_type().is_symlink() {
            return Err(ProfileBundleError::InvalidRoot(
                "profile root must be a non-symlink directory".to_owned(),
            ));
        }
        let root = root.canonicalize()?;
        for directory in ["dcp", "rgb-tables"] {
            let path = root.join(directory);
            let metadata = fs::symlink_metadata(&path).map_err(|error| {
                if error.kind() == io::ErrorKind::NotFound {
                    ProfileBundleError::Missing(directory.to_owned())
                } else {
                    ProfileBundleError::Io(error)
                }
            })?;
            if !metadata.is_dir() || metadata.file_type().is_symlink() {
                return Err(ProfileBundleError::Symlink(directory.to_owned()));
            }
        }
        let mut payloads = HashMap::new();
        for (relative, expected_hash) in REQUIRED_SHA256 {
            let path = root.join(relative);
            let metadata = fs::symlink_metadata(&path).map_err(|error| {
                if error.kind() == io::ErrorKind::NotFound {
                    ProfileBundleError::Missing(relative.to_owned())
                } else {
                    ProfileBundleError::Io(error)
                }
            })?;
            if metadata.file_type().is_symlink() {
                return Err(ProfileBundleError::Symlink(relative.to_owned()));
            }
            if !metadata.is_file() {
                return Err(ProfileBundleError::Missing(relative.to_owned()));
            }
            if metadata.len() > MAX_PROFILE_BYTES {
                return Err(ProfileBundleError::TooLarge(relative.to_owned()));
            }
            let (actual_hash, bytes) = read_and_hash(&path, metadata.len() as usize)?;
            if actual_hash != expected_hash {
                return Err(ProfileBundleError::HashMismatch(relative.to_owned()));
            }
            payloads.insert(relative, bytes);
        }

        let mut parsed_dcps: HashMap<&'static str, DcpProfile> = HashMap::new();
        for spec in PROFILE_SPECS {
            if !parsed_dcps.contains_key(spec.dcp) {
                let dcp =
                    DcpProfile::from_bytes(payloads[spec.dcp].as_slice()).map_err(|source| {
                        ProfileBundleError::Color {
                            path: spec.dcp.to_owned(),
                            source,
                        }
                    })?;
                parsed_dcps.insert(spec.dcp, dcp);
            }
        }
        let mut profiles = HashMap::with_capacity(PROFILE_SPECS.len());
        for spec in PROFILE_SPECS {
            let dcp = parsed_dcps[spec.dcp].clone();
            let baseline_exposure_ev = dcp.baseline_exposure_offset().unwrap_or(0.0);
            let rgb_table = spec
                .rgb_table
                .map(|relative| {
                    RgbTable::from_bytes(payloads[relative].as_slice()).map_err(|source| {
                        ProfileBundleError::Color {
                            path: relative.to_owned(),
                            source,
                        }
                    })
                })
                .transpose()?;
            let creative = CreativeProfile::new(dcp, rgb_table).map_err(|source| {
                ProfileBundleError::Color {
                    path: spec.dcp.to_owned(),
                    source,
                }
            })?;
            profiles.insert(
                spec.slug,
                Arc::new(LoadedProfile {
                    slug: spec.slug,
                    creative,
                    baseline_exposure_ev,
                }),
            );
        }
        let adobe_standard = BTreeMap::from([
            (
                "X-T5",
                Arc::new(
                    DcpProfile::from_bytes(payloads["dcp/adobe-standard.dcp"].as_slice()).map_err(
                        |source| ProfileBundleError::Color {
                            path: "dcp/adobe-standard.dcp".to_owned(),
                            source,
                        },
                    )?,
                ),
            ),
            (
                "X100VI",
                Arc::new(
                    DcpProfile::from_bytes(payloads["dcp/adobe-standard-x100vi.dcp"].as_slice())
                        .map_err(|source| ProfileBundleError::Color {
                            path: "dcp/adobe-standard-x100vi.dcp".to_owned(),
                            source,
                        })?,
                ),
            ),
        ]);
        Ok(Self {
            root,
            profiles,
            adobe_standard,
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn profile(&self, slug: &str) -> Result<Arc<LoadedProfile>, ProfileBundleError> {
        self.profiles
            .get(slug)
            .cloned()
            .ok_or_else(|| ProfileBundleError::UnknownProfile(slug.to_owned()))
    }

    pub fn adobe_standard(
        &self,
        camera_model: &str,
    ) -> Result<Arc<DcpProfile>, ProfileBundleError> {
        self.adobe_standard
            .get(camera_model)
            .cloned()
            .ok_or_else(|| ProfileBundleError::UnsupportedCamera(camera_model.to_owned()))
    }

    pub fn profile_count(&self) -> usize {
        self.profiles.len()
    }
}

fn read_and_hash(path: &Path, capacity: usize) -> Result<(String, Vec<u8>), ProfileBundleError> {
    let mut source = BufReader::new(File::open(path)?);
    let mut digest = Sha256::new();
    let mut bytes = Vec::with_capacity(capacity);
    let mut block = [0u8; 64 * 1024];
    loop {
        let count = source.read(&mut block)?;
        if count == 0 {
            break;
        }
        digest.update(&block[..count]);
        bytes.extend_from_slice(&block[..count]);
    }
    Ok((format!("{:x}", digest.finalize()), bytes))
}

#[cfg(test)]
mod tests {
    use std::env;

    use super::*;

    #[test]
    fn profile_specification_has_twenty_unique_slugs() {
        let slugs = PROFILE_SPECS
            .iter()
            .map(|spec| spec.slug)
            .collect::<std::collections::HashSet<_>>();
        assert_eq!(PROFILE_SPECS.len(), 20);
        assert_eq!(slugs.len(), 20);
    }

    #[test]
    fn optionally_loads_the_complete_hash_pinned_bundle() {
        let Some(root) = env::var_os("FUJI_PROFILE_ROOT") else {
            return;
        };
        let bundle = ProfileBundle::load(Path::new(&root)).expect("load real profile bundle");
        assert_eq!(bundle.profile_count(), 20);
        assert_eq!(
            bundle
                .profile("provia-standard")
                .expect("Provia")
                .baseline_exposure_ev,
            0.15
        );
        assert_eq!(
            bundle
                .profile("reala-ace-v2")
                .expect("Reala Ace")
                .baseline_exposure_ev,
            0.2
        );
        assert!(bundle
            .profile("nostalgic-neg")
            .expect("Nostalgic")
            .creative
            .rgb_table()
            .is_some());
        let x_t5 = bundle.adobe_standard("X-T5").expect("X-T5 Adobe Standard");
        assert_eq!(x_t5.unique_camera_model(), Some("Fujifilm X-T5"));
        assert_eq!(x_t5.profile_name(), Some("Adobe Standard"));
        assert_eq!(x_t5.calibration_illuminant(0), Some(17));
        assert_eq!(x_t5.calibration_illuminant(1), Some(21));
        assert_eq!(x_t5.color_matrix(0).expect("ColorMatrix1")[0][0], 1.324);
        assert_eq!(x_t5.forward_matrix(1).expect("ForwardMatrix2")[2][2], 0.727);

        let x100vi = bundle
            .adobe_standard("X100VI")
            .expect("X100VI Adobe Standard");
        assert_eq!(x100vi.unique_camera_model(), Some("Fujifilm X100VI"));
        assert_eq!(x100vi.profile_name(), Some("Adobe Standard"));
    }
}
