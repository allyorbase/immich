use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::{BufReader, Read};
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use crate::raf::parse_raf_metadata;

use super::camera_linear::camera_to_linear_prophoto_matrix;
use super::ffi::Api;
use super::geometry::GeometryPlan;
use super::{
    uses_camera_profile_coordinates, CameraLinearOptions, CameraLinearRaw, DecodeMetadata,
    DecodeOptions, DecodedRaw, HeadroomNormalization, OutputOrientation, RawDecodeError,
    RawInspection, WhiteBalance,
};

pub const SUPPORTED_LIBRAW_VERSION: [u32; 3] = [0, 21, 2];
pub const SUPPORTED_RAWPY_VERSION: &str = "0.21.0";
const HEADROOM_USER_SATURATION: u32 = 65_535;
const SUPPORTED_CAMERAS: [&str; 2] = ["X-T5", "X100VI"];
type RafGeometry = ([u32; 2], [u32; 2], [u32; 2]);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PinnedLibrary {
    prefix: &'static str,
    filename: &'static str,
    sha256: &'static str,
}

// rawpy 0.21.0 manylinux wheel members. The aarch64 set was audited read-only
// in Metta's production renderer image on 2026-08-02; every DT_SONAME is the
// exact filename recorded here. The x86_64 set is the local oracle bundle.
const X86_64_LIBRAW: PinnedLibrary = PinnedLibrary {
    prefix: "libraw_r-",
    filename: "libraw_r-d8e0001f.so.23.0.0",
    sha256: "d332fd8868ce6accf6822f680257def580be8ca9d5b149750c2e808a7ceb577a",
};
const X86_64_DEPENDENCIES: [PinnedLibrary; 4] = [
    PinnedLibrary {
        prefix: "libgomp-",
        filename: "libgomp-a34b3233.so.1.0.0",
        sha256: "3a7eaece7231911be2fbb1b3e7cb4cb5c2e0f84e0c2bb73739472b5a1feec8c1",
    },
    PinnedLibrary {
        prefix: "libjpeg-",
        filename: "libjpeg-ba92ed0a.so.9.4.0",
        sha256: "ea7a0ee1f6df3216a60702dda5d1c1952f4d3d7e28d724e853d12a0302ce632b",
    },
    PinnedLibrary {
        prefix: "liblcms2-",
        filename: "liblcms2-1754e5ba.so.2.0.10",
        sha256: "eecd70db23b1fdc32eef732f328549910c85a4cecd305a1ce8d73c81a85c85dd",
    },
    PinnedLibrary {
        prefix: "libjasper-",
        filename: "libjasper-1de4fc75.so.4.0.0",
        sha256: "2db2c9a39737841bd4ce766d2d0bf9910cefc9899a719905ac8b5c1d55af3bd6",
    },
];

const AARCH64_LIBRAW: PinnedLibrary = PinnedLibrary {
    prefix: "libraw_r-",
    filename: "libraw_r-2b223eab.so.23.0.0",
    sha256: "ca7a0c73812072ff398cea215b721963a49fa34d184e078975a40f2fd27ee534",
};
const AARCH64_DEPENDENCIES: [PinnedLibrary; 4] = [
    PinnedLibrary {
        prefix: "libgomp-",
        filename: "libgomp-d22c30c5.so.1.0.0",
        sha256: "053187ea2b36543b67d37805ff3e8188f5d57674b31f698fe87cfe2221a43ed9",
    },
    PinnedLibrary {
        prefix: "libjpeg-",
        filename: "libjpeg-bb5d9b88.so.9.4.0",
        sha256: "ef52b05c2ceee6585f478bf7806b93dac60f0a2e5b6b4093e956af954a9826f1",
    },
    PinnedLibrary {
        prefix: "liblcms2-",
        filename: "liblcms2-cee87515.so.2.0.10",
        sha256: "f0335522f18538596404ce898828e7ef7aafb2ad7937e8564a73372094539490",
    },
    PinnedLibrary {
        prefix: "libjasper-",
        filename: "libjasper-28e96e29.so.4.0.0",
        sha256: "2b1de6bb86e398cec748106785a2f824fd32adced48f1bb4536484aed863ea30",
    },
];

fn expected_bundle() -> Result<(&'static PinnedLibrary, &'static [PinnedLibrary]), RawDecodeError> {
    match std::env::consts::ARCH {
        "x86_64" => Ok((&X86_64_LIBRAW, &X86_64_DEPENDENCIES)),
        "aarch64" => Ok((&AARCH64_LIBRAW, &AARCH64_DEPENDENCIES)),
        architecture => Err(RawDecodeError::Unsupported(format!(
            "LibRaw ABI is not validated for architecture {architecture}"
        ))),
    }
}

pub struct InstalledLibRaw {
    api: Api,
    library_path: PathBuf,
    library_sha256: String,
    rawpy_version: String,
    libraw_version: [u32; 3],
    libraw_version_text: String,
}

impl InstalledLibRaw {
    /// Load the exact native LibRaw bundle distributed by rawpy 0.21.0.
    ///
    /// The rawpy wheel is only the pinned native-library distribution. This
    /// renderer neither imports Python nor has a Python runtime fallback. The
    /// LibRaw library and every bundled dependency are selected by exact
    /// filename and SHA-256 before any code is loaded.
    pub fn load(library_path: &Path) -> Result<Self, RawDecodeError> {
        if std::env::var_os("OMP_NUM_THREADS").as_deref() != Some("1".as_ref()) {
            return Err(RawDecodeError::Installation(
                "deterministic decoding requires OMP_NUM_THREADS=1 before LibRaw is loaded"
                    .to_owned(),
            ));
        }
        reject_symlink_or_non_file(library_path, "LibRaw library")?;
        let supplied_parent = library_path.parent().ok_or_else(|| {
            RawDecodeError::Installation("LibRaw path has no parent directory".to_owned())
        })?;
        reject_symlink_or_non_directory(supplied_parent, "rawpy.libs directory")?;
        let library_path = fs::canonicalize(library_path)?;
        let library_directory = library_path.parent().ok_or_else(|| {
            RawDecodeError::Installation("LibRaw path has no parent directory".to_owned())
        })?;
        if library_directory
            .file_name()
            .and_then(|value| value.to_str())
            != Some("rawpy.libs")
        {
            return Err(RawDecodeError::Installation(
                "LibRaw must reside in an installed rawpy.libs directory".to_owned(),
            ));
        }
        let site_packages = library_directory.parent().ok_or_else(|| {
            RawDecodeError::Installation("rawpy.libs has no site-packages parent".to_owned())
        })?;
        let rawpy_version = read_rawpy_version(site_packages)?;
        if rawpy_version != SUPPORTED_RAWPY_VERSION {
            return Err(RawDecodeError::Installation(format!(
                "rawpy {rawpy_version} is not supported; expected {SUPPORTED_RAWPY_VERSION}"
            )));
        }
        let (main_specification, dependency_specifications) = expected_bundle()?;
        let pinned_main = pinned_bundle_file(library_directory, main_specification)?;
        if pinned_main != library_path {
            return Err(RawDecodeError::Installation(format!(
                "requested LibRaw {} is not the sole pinned bundle member {}",
                library_path.display(),
                pinned_main.display()
            )));
        }
        let library_sha256 = main_specification.sha256.to_owned();
        let dependency_paths = dependency_specifications
            .iter()
            .map(|specification| pinned_bundle_file(library_directory, specification))
            .collect::<Result<Vec<_>, _>>()?;
        let api = Api::load(&library_path, &dependency_paths)?;
        let libraw_version_text = api.version_text()?;
        let libraw_version = parse_libraw_version(&libraw_version_text)?;
        if libraw_version != SUPPORTED_LIBRAW_VERSION {
            return Err(RawDecodeError::Installation(format!(
                "LibRaw {libraw_version_text} is not supported; expected 0.21.2"
            )));
        }
        Ok(Self {
            api,
            library_path,
            library_sha256,
            rawpy_version,
            libraw_version,
            libraw_version_text,
        })
    }

    pub fn library_path(&self) -> &Path {
        &self.library_path
    }

    pub fn library_sha256(&self) -> &str {
        &self.library_sha256
    }

    /// Inspect camera/color/geometry metadata without unpacking or demosaicing.
    ///
    /// Opening the RAF parses its metadata but does not allocate LibRaw's full
    /// image buffer. Callers can resolve Temperature/Tint from
    /// `camera_white_balance`, then perform exactly one full `decode` call with
    /// the resulting user multipliers.
    pub fn inspect(&self, raw_path: &Path) -> Result<RawInspection, RawDecodeError> {
        let source_path = fs::canonicalize(raw_path)?;
        let raf = parse_raf_metadata(&source_path)
            .map_err(|error| RawDecodeError::Raf(error.to_string()))?;
        validate_supported_raf_camera(&raf.camera_model)?;

        let mut context = self.api.context()?;
        context.open(&source_path)?;
        let source_geometry = context.geometry_source();
        let (full_mosaic_size, active_origin, active_size) = raf_geometry(&raf)?;
        if source_geometry.full_mosaic_size != full_mosaic_size {
            return Err(RawDecodeError::Raf(format!(
                "LibRaw and RAF full-mosaic geometry disagree: {:?} != {:?}",
                source_geometry.full_mosaic_size, full_mosaic_size
            )));
        }
        let identified_camera = context.identified_camera();
        validate_identified_camera(&identified_camera)?;
        let orientation = OutputOrientation::from_libraw(context.flip())?;
        let geometry = GeometryPlan::new(source_geometry, active_origin, active_size)?;
        let camera_white_balance = validate_white_balance(context.camera_multipliers())?;
        let daylight_white_balance = validate_white_balance(context.pre_multipliers())?;
        let rgb_camera_matrix = context.rgb_camera_matrix();
        if rgb_camera_matrix
            .iter()
            .flatten()
            .any(|value| !value.is_finite())
        {
            return Err(RawDecodeError::Unsupported(
                "LibRaw returned a non-finite camera matrix".to_owned(),
            ));
        }
        let (black_levels, white_level) = context.color_levels()?;
        Ok(RawInspection {
            source_path,
            rawpy_version: self.rawpy_version.clone(),
            libraw_version: self.libraw_version,
            libraw_version_text: self.libraw_version_text.clone(),
            libraw_library: self.library_path.clone(),
            libraw_library_sha256: self.library_sha256.clone(),
            identified_camera,
            camera_white_balance,
            daylight_white_balance,
            rgb_camera_matrix,
            geometry,
            orientation,
            black_levels,
            white_level,
        })
    }

    pub fn decode(
        &self,
        raw_path: &Path,
        options: DecodeOptions,
    ) -> Result<DecodedRaw, RawDecodeError> {
        let applied_override = match options.white_balance {
            WhiteBalance::Camera => None,
            WhiteBalance::User(values) => Some(validate_white_balance(values)?),
        };
        let source_path = fs::canonicalize(raw_path)?;
        let raf = parse_raf_metadata(&source_path)
            .map_err(|error| RawDecodeError::Raf(error.to_string()))?;
        if !SUPPORTED_CAMERAS.contains(&raf.camera_model.as_str()) {
            return Err(RawDecodeError::Unsupported(format!(
                "full-sensor decoder supports X-T5 and X100VI, got {:?}",
                raf.camera_model
            )));
        }

        let mut context = self.api.context()?;
        context.open(&source_path)?;
        let source_geometry = context.geometry_source();
        let full_mosaic_size = raf
            .raw_image_full_size
            .map(|size| [size.width, size.height])
            .ok_or_else(|| RawDecodeError::Raf("missing RawImageFullSize tag 0x0100".to_owned()))?;
        let active_origin = raf
            .raw_image_crop_top_left
            .map(|origin| [origin.left, origin.top])
            .ok_or_else(|| {
                RawDecodeError::Raf("missing RawImageCropTopLeft tag 0x0110".to_owned())
            })?;
        // The validated Camera Raw geometry path deliberately consumes Fuji's
        // explicit 0x0112 width,height pair, not the adjacent generic crop
        // tag. Keeping this requirement here preserves the Python oracle's
        // behavior while sharing the authoritative bounded RAF parser.
        let active_size = raf
            .raw_image_size_tag_0x0112
            .map(|size| [size.width, size.height])
            .ok_or_else(|| {
                RawDecodeError::Raf("missing Camera Raw active-size tag 0x0112".to_owned())
            })?;
        if source_geometry.full_mosaic_size != full_mosaic_size {
            return Err(RawDecodeError::Raf(format!(
                "LibRaw and RAF full-mosaic geometry disagree: {:?} != {:?}",
                source_geometry.full_mosaic_size, full_mosaic_size
            )));
        }
        let identified_camera = context.identified_camera();
        if ![
            identified_camera.model.as_str(),
            identified_camera.normalized_model.as_str(),
        ]
        .iter()
        .any(|model| SUPPORTED_CAMERAS.contains(model))
        {
            return Err(RawDecodeError::Unsupported(format!(
                "LibRaw did not identify a supported Fuji source: model={:?}, normalized={:?}",
                identified_camera.model, identified_camera.normalized_model
            )));
        }
        let orientation = OutputOrientation::from_libraw(context.flip())?;
        let geometry = GeometryPlan::new(source_geometry, active_origin, active_size)?;
        let headroom = if options.preserve_highlight_headroom {
            let (black_levels, white_level) = context.color_levels()?;
            headroom_normalization(black_levels, white_level)?
        } else {
            HeadroomNormalization {
                enabled: false,
                libraw_user_saturation: None,
                black_levels: None,
                white_level: None,
                normalization_divisor: 65_535,
                uint16_to_linear_scale: 1.0 / 65_535.0,
            }
        };
        context.apply_geometry(&geometry)?;
        context.set_half_size(options.half_size);
        if options.preserve_highlight_headroom {
            context.set_user_saturation(HEADROOM_USER_SATURATION as i32);
        }
        let camera_white_balance = validate_white_balance(context.camera_multipliers())?;
        let applied_white_balance = applied_override.unwrap_or(camera_white_balance);
        // Lightroom's X100VI camera profiles consume LibRaw's raw camera-color
        // coordinates directly.  Applying LibRaw's generic ProPhoto matrix
        // first produces the severe yellow cast seen in the live preview.  The
        // X-T5 profiles were calibrated against the existing ProPhoto decode,
        // so keep that path byte-for-byte unchanged.
        if uses_camera_profile_coordinates(&raf.camera_model) {
            context.configure_camera_color(applied_white_balance);
        } else {
            context.configure_color(applied_white_balance);
        }
        let processed = context.process()?;
        let actual_size = processed.dimensions()?;
        let scale = if options.half_size { 2 } else { 1 };
        if geometry.target_size.iter().any(|value| value % scale != 0) {
            return Err(RawDecodeError::Raf(format!(
                "active dimensions are not divisible by decode scale {scale}"
            )));
        }
        let native_size = [
            geometry.target_size[0] / scale,
            geometry.target_size[1] / scale,
        ];
        let expected_size = if orientation.swaps_dimensions() {
            [native_size[1], native_size[0]]
        } else {
            native_size
        };
        if actual_size != expected_size {
            return Err(RawDecodeError::Unsupported(format!(
                "LibRaw output dimensions {actual_size:?} disagree with expected {expected_size:?}"
            )));
        }
        let pixels = processed.copy_pixels()?;
        drop(processed);
        let metadata = DecodeMetadata {
            source_path,
            rawpy_version: self.rawpy_version.clone(),
            libraw_version: self.libraw_version,
            libraw_version_text: self.libraw_version_text.clone(),
            libraw_library: self.library_path.clone(),
            libraw_library_sha256: self.library_sha256.clone(),
            identified_camera,
            camera_white_balance,
            applied_white_balance,
            geometry,
            orientation,
            half_size: options.half_size,
            headroom,
        };
        Ok(DecodedRaw {
            width: actual_size[0],
            height: actual_size[1],
            pixels,
            metadata,
        })
    }

    /// Decode a neutral-multiplier, camera-color RGB16 preview cache.
    ///
    /// This is intentionally a separate mode, leaving the exact direct
    /// ProPhoto decode unchanged. See `CameraLinearTransform`: because LibRaw
    /// normally applies WB before X-Trans demosaicing, recoloring this cache is
    /// a bounded interactive-preview approximation and must not replace the
    /// direct decode for final output.
    pub fn decode_camera_linear(
        &self,
        raw_path: &Path,
        options: CameraLinearOptions,
    ) -> Result<CameraLinearRaw, RawDecodeError> {
        self.decode_camera_color(raw_path, options, [1.0; 4])
    }

    fn decode_camera_color(
        &self,
        raw_path: &Path,
        options: CameraLinearOptions,
        applied_white_balance: [f32; 4],
    ) -> Result<CameraLinearRaw, RawDecodeError> {
        let applied_white_balance = validate_white_balance(applied_white_balance)?;
        let source_path = fs::canonicalize(raw_path)?;
        let raf = parse_raf_metadata(&source_path)
            .map_err(|error| RawDecodeError::Raf(error.to_string()))?;
        validate_supported_raf_camera(&raf.camera_model)?;

        let mut context = self.api.context()?;
        context.open(&source_path)?;
        let source_geometry = context.geometry_source();
        let (full_mosaic_size, active_origin, active_size) = raf_geometry(&raf)?;
        if source_geometry.full_mosaic_size != full_mosaic_size {
            return Err(RawDecodeError::Raf(format!(
                "LibRaw and RAF full-mosaic geometry disagree: {:?} != {:?}",
                source_geometry.full_mosaic_size, full_mosaic_size
            )));
        }
        if source_geometry.colors != 3 {
            return Err(RawDecodeError::Unsupported(format!(
                "camera-linear cache requires three camera colors, got {}",
                source_geometry.colors
            )));
        }
        let identified_camera = context.identified_camera();
        validate_identified_camera(&identified_camera)?;
        let orientation = OutputOrientation::from_libraw(context.flip())?;
        let geometry = GeometryPlan::new(source_geometry, active_origin, active_size)?;
        let headroom = if options.preserve_highlight_headroom {
            let (black_levels, white_level) = context.color_levels()?;
            headroom_normalization(black_levels, white_level)?
        } else {
            HeadroomNormalization {
                enabled: false,
                libraw_user_saturation: None,
                black_levels: None,
                white_level: None,
                normalization_divisor: 65_535,
                uint16_to_linear_scale: 1.0 / 65_535.0,
            }
        };
        let camera_white_balance = validate_white_balance(context.camera_multipliers())?;
        let camera_to_linear_prophoto =
            camera_to_linear_prophoto_matrix(context.rgb_camera_matrix())
                .map_err(|error| RawDecodeError::Unsupported(error.to_string()))?;
        context.apply_geometry(&geometry)?;
        context.set_half_size(options.half_size);
        if options.preserve_highlight_headroom {
            context.set_user_saturation(HEADROOM_USER_SATURATION as i32);
        }
        context.configure_camera_color(applied_white_balance);
        let processed = context.process()?;
        let actual_size = processed.dimensions()?;
        let expected_size = expected_output_size(&geometry, orientation, options.half_size)?;
        if actual_size != expected_size {
            return Err(RawDecodeError::Unsupported(format!(
                "LibRaw output dimensions {actual_size:?} disagree with expected {expected_size:?}"
            )));
        }
        let pixels = processed.copy_pixels()?;
        drop(processed);
        let metadata = DecodeMetadata {
            source_path,
            rawpy_version: self.rawpy_version.clone(),
            libraw_version: self.libraw_version,
            libraw_version_text: self.libraw_version_text.clone(),
            libraw_library: self.library_path.clone(),
            libraw_library_sha256: self.library_sha256.clone(),
            identified_camera,
            camera_white_balance,
            applied_white_balance,
            geometry,
            orientation,
            half_size: options.half_size,
            headroom,
        };
        Ok(CameraLinearRaw {
            width: actual_size[0],
            height: actual_size[1],
            pixels,
            metadata,
            camera_to_linear_prophoto,
        })
    }
}

fn validate_supported_raf_camera(camera_model: &str) -> Result<(), RawDecodeError> {
    if SUPPORTED_CAMERAS.contains(&camera_model) {
        Ok(())
    } else {
        Err(RawDecodeError::Unsupported(format!(
            "full-sensor decoder supports X-T5 and X100VI, got {camera_model:?}"
        )))
    }
}

fn validate_identified_camera(camera: &super::IdentifiedCamera) -> Result<(), RawDecodeError> {
    if [camera.model.as_str(), camera.normalized_model.as_str()]
        .iter()
        .any(|model| SUPPORTED_CAMERAS.contains(model))
    {
        Ok(())
    } else {
        Err(RawDecodeError::Unsupported(format!(
            "LibRaw did not identify a supported Fuji source: model={:?}, normalized={:?}",
            camera.model, camera.normalized_model
        )))
    }
}

fn raf_geometry(raf: &crate::raf::RafMetadata) -> Result<RafGeometry, RawDecodeError> {
    let full_mosaic_size = raf
        .raw_image_full_size
        .map(|size| [size.width, size.height])
        .ok_or_else(|| RawDecodeError::Raf("missing RawImageFullSize tag 0x0100".to_owned()))?;
    let active_origin = raf
        .raw_image_crop_top_left
        .map(|origin| [origin.left, origin.top])
        .ok_or_else(|| RawDecodeError::Raf("missing RawImageCropTopLeft tag 0x0110".to_owned()))?;
    let active_size = raf
        .raw_image_size_tag_0x0112
        .map(|size| [size.width, size.height])
        .ok_or_else(|| {
            RawDecodeError::Raf("missing Camera Raw active-size tag 0x0112".to_owned())
        })?;
    Ok((full_mosaic_size, active_origin, active_size))
}

fn expected_output_size(
    geometry: &GeometryPlan,
    orientation: OutputOrientation,
    half_size: bool,
) -> Result<[u32; 2], RawDecodeError> {
    let scale = if half_size { 2 } else { 1 };
    if geometry.target_size.iter().any(|value| value % scale != 0) {
        return Err(RawDecodeError::Raf(format!(
            "active dimensions are not divisible by decode scale {scale}"
        )));
    }
    let native_size = [
        geometry.target_size[0] / scale,
        geometry.target_size[1] / scale,
    ];
    Ok(if orientation.swaps_dimensions() {
        [native_size[1], native_size[0]]
    } else {
        native_size
    })
}

fn validate_white_balance(values: [f32; 4]) -> Result<[f32; 4], RawDecodeError> {
    if values.iter().any(|value| !value.is_finite()) {
        return Err(RawDecodeError::WhiteBalance(
            "multipliers must be finite".to_owned(),
        ));
    }
    if values[..3].iter().any(|value| *value <= 0.0) || values[3] < 0.0 {
        return Err(RawDecodeError::WhiteBalance(
            "RGB multipliers must be positive and the fourth nonnegative".to_owned(),
        ));
    }
    Ok(values)
}

fn headroom_normalization(
    black_levels: [u32; 4],
    white_level: u32,
) -> Result<HeadroomNormalization, RawDecodeError> {
    if black_levels.iter().any(|value| *value != black_levels[0])
        || black_levels[0] >= white_level
        || white_level >= HEADROOM_USER_SATURATION
    {
        return Err(RawDecodeError::Unsupported(format!(
            "invalid shared Fuji black/white levels: {black_levels:?}, white={white_level}"
        )));
    }
    let divisor = white_level - black_levels[0];
    Ok(HeadroomNormalization {
        enabled: true,
        libraw_user_saturation: Some(HEADROOM_USER_SATURATION),
        black_levels: Some(black_levels),
        white_level: Some(white_level),
        normalization_divisor: divisor,
        uint16_to_linear_scale: f64::from(HEADROOM_USER_SATURATION)
            / (65_535.0 * f64::from(divisor)),
    })
}

fn sha256_file(path: &Path) -> Result<String, RawDecodeError> {
    let mut source = BufReader::new(File::open(path)?);
    let mut digest = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let count = source.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        digest.update(&buffer[..count]);
    }
    Ok(hex_digest(digest.finalize()))
}

fn hex_digest(bytes: impl AsRef<[u8]>) -> String {
    let bytes = bytes.as_ref();
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        write!(output, "{byte:02x}").expect("writing to String cannot fail");
    }
    output
}

fn reject_symlink_or_non_file(path: &Path, role: &str) -> Result<(), RawDecodeError> {
    let metadata = fs::symlink_metadata(path)?;
    if metadata.file_type().is_symlink() {
        return Err(RawDecodeError::Installation(format!(
            "{role} {} must not be a symbolic link",
            path.display()
        )));
    }
    if !metadata.is_file() {
        return Err(RawDecodeError::Installation(format!(
            "{role} {} is not a regular file",
            path.display()
        )));
    }
    Ok(())
}

fn reject_symlink_or_non_directory(path: &Path, role: &str) -> Result<(), RawDecodeError> {
    let metadata = fs::symlink_metadata(path)?;
    if metadata.file_type().is_symlink() {
        return Err(RawDecodeError::Installation(format!(
            "{role} {} must not be a symbolic link",
            path.display()
        )));
    }
    if !metadata.is_dir() {
        return Err(RawDecodeError::Installation(format!(
            "{role} {} is not a directory",
            path.display()
        )));
    }
    Ok(())
}

fn read_rawpy_version(site_packages: &Path) -> Result<String, RawDecodeError> {
    let mut candidates = Vec::new();
    for result in fs::read_dir(site_packages)? {
        let entry = result?;
        if entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.starts_with("rawpy-") && name.ends_with(".dist-info"))
        {
            candidates.push(entry);
        }
    }
    if candidates.len() != 1 {
        return Err(RawDecodeError::Installation(format!(
            "expected one rawpy dist-info directory, found {}",
            candidates.len()
        )));
    }
    let dist_info = candidates[0].path();
    reject_symlink_or_non_directory(&dist_info, "rawpy dist-info")?;
    let metadata_path = dist_info.join("METADATA");
    reject_symlink_or_non_file(&metadata_path, "rawpy METADATA")?;
    let metadata = fs::read_to_string(metadata_path)?;
    let versions = metadata
        .lines()
        .filter_map(|line| line.strip_prefix("Version: "))
        .collect::<Vec<_>>();
    match versions.as_slice() {
        [version] => Ok((*version).to_owned()),
        _ => Err(RawDecodeError::Installation(format!(
            "rawpy METADATA must contain one Version field, found {}",
            versions.len()
        ))),
    }
}

fn pinned_bundle_file(
    directory: &Path,
    specification: &PinnedLibrary,
) -> Result<PathBuf, RawDecodeError> {
    let mut candidates = Vec::new();
    for result in fs::read_dir(directory)? {
        let entry = result?;
        if entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.starts_with(specification.prefix) && name.contains(".so."))
        {
            candidates.push(entry);
        }
    }
    if candidates.len() != 1 {
        return Err(RawDecodeError::Installation(format!(
            "expected exactly one {} bundle member, found {}",
            specification.prefix,
            candidates.len()
        )));
    }
    let candidate = &candidates[0];
    let candidate_name = candidate.file_name();
    if candidate_name.to_str() != Some(specification.filename) {
        return Err(RawDecodeError::Installation(format!(
            "bundle member {:?} is not the pinned {} for {}",
            candidate_name,
            specification.filename,
            std::env::consts::ARCH
        )));
    }
    let path = candidate.path();
    reject_symlink_or_non_file(&path, "rawpy native bundle member")?;
    let actual_hash = sha256_file(&path)?;
    if actual_hash != specification.sha256 {
        return Err(RawDecodeError::Installation(format!(
            "bundle member {} has SHA-256 {actual_hash}, expected {} for {}",
            path.display(),
            specification.sha256,
            std::env::consts::ARCH
        )));
    }
    let canonical = fs::canonicalize(path)?;
    if canonical.parent() != Some(directory) {
        return Err(RawDecodeError::Installation(format!(
            "bundle member {} resolves outside {}",
            canonical.display(),
            directory.display()
        )));
    }
    Ok(canonical)
}

fn parse_libraw_version(value: &str) -> Result<[u32; 3], RawDecodeError> {
    let numeric = value.split('-').next().unwrap_or(value);
    let components = numeric
        .split('.')
        .map(str::parse::<u32>)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| {
            RawDecodeError::Installation(format!("invalid LibRaw version string {value:?}"))
        })?;
    components.try_into().map_err(|components: Vec<u32>| {
        RawDecodeError::Installation(format!(
            "LibRaw version must have three components, got {components:?}"
        ))
    })
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::os::unix::fs::symlink;
    use std::time::Instant;

    use tempfile::tempdir;

    use super::*;

    const EMPTY_SHA256: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
    const TEST_LIBRARY: PinnedLibrary = PinnedLibrary {
        prefix: "libtest-",
        filename: "libtest-pinned.so.1.0.0",
        sha256: EMPTY_SHA256,
    };

    #[test]
    fn pinned_architecture_bundles_are_complete_and_unique() {
        for (main, dependencies) in [
            (&X86_64_LIBRAW, X86_64_DEPENDENCIES.as_slice()),
            (&AARCH64_LIBRAW, AARCH64_DEPENDENCIES.as_slice()),
        ] {
            assert_eq!(dependencies.len(), 4);
            let members = std::iter::once(main)
                .chain(dependencies.iter())
                .collect::<Vec<_>>();
            let filenames = members
                .iter()
                .map(|member| member.filename)
                .collect::<HashSet<_>>();
            let prefixes = members
                .iter()
                .map(|member| member.prefix)
                .collect::<HashSet<_>>();
            assert_eq!(filenames.len(), members.len());
            assert_eq!(prefixes.len(), members.len());
            assert!(members.iter().all(|member| member.sha256.len() == 64));
        }
    }

    #[test]
    fn bundle_selection_rejects_symlinks_and_duplicates() {
        let temporary = tempdir().expect("temporary directory");
        let target = temporary.path().join("target.so");
        fs::write(&target, []).expect("write target");
        let candidate = temporary.path().join(TEST_LIBRARY.filename);
        symlink(&target, &candidate).expect("create symlink");
        assert!(matches!(
            pinned_bundle_file(temporary.path(), &TEST_LIBRARY),
            Err(RawDecodeError::Installation(message)) if message.contains("symbolic link")
        ));

        fs::remove_file(candidate).expect("remove symlink");
        fs::write(temporary.path().join(TEST_LIBRARY.filename), []).expect("write pinned member");
        fs::write(temporary.path().join("libtest-duplicate.so.1"), [])
            .expect("write duplicate member");
        assert!(matches!(
            pinned_bundle_file(temporary.path(), &TEST_LIBRARY),
            Err(RawDecodeError::Installation(message)) if message.contains("found 2")
        ));
    }

    #[test]
    fn bundle_selection_verifies_exact_filename_and_hash() {
        let temporary = tempdir().expect("temporary directory");
        fs::write(temporary.path().join(TEST_LIBRARY.filename), []).expect("write pinned member");
        let selected = pinned_bundle_file(temporary.path(), &TEST_LIBRARY)
            .expect("select exact pinned member");
        assert_eq!(selected, temporary.path().join(TEST_LIBRARY.filename));

        fs::write(&selected, b"changed").expect("modify member");
        assert!(matches!(
            pinned_bundle_file(temporary.path(), &TEST_LIBRARY),
            Err(RawDecodeError::Installation(message)) if message.contains("SHA-256")
        ));
    }

    #[test]
    fn decoder_handle_is_parallel_safe() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<InstalledLibRaw>();
    }

    #[test]
    fn validates_white_balance_vectors() {
        assert_eq!(
            validate_white_balance([2.0, 1.0, 1.5, 0.0]).expect("valid multipliers"),
            [2.0, 1.0, 1.5, 0.0]
        );
        for invalid in [
            [1.0, 0.0, 3.0, 0.0],
            [1.0, 2.0, 3.0, -1.0],
            [1.0, 2.0, f32::NAN, 0.0],
        ] {
            assert!(matches!(
                validate_white_balance(invalid),
                Err(RawDecodeError::WhiteBalance(_))
            ));
        }
    }

    #[test]
    fn headroom_scale_matches_python() {
        for black in [1021, 1022, 1023] {
            let result = headroom_normalization([black; 4], 16_383).expect("valid Fuji levels");
            let expected = 65_535.0 / (65_535.0 * f64::from(16_383 - black));
            assert_eq!(result.normalization_divisor, 16_383 - black);
            assert!((result.uint16_to_linear_scale - expected).abs() <= f64::EPSILON);
        }
    }

    #[test]
    fn parses_release_version() {
        assert_eq!(
            parse_libraw_version("0.21.2-Release").expect("valid version"),
            SUPPORTED_LIBRAW_VERSION
        );
    }

    #[test]
    fn optionally_matches_python_dxt51792_and_reports_resources() {
        let (Some(raw_path), Some(library_path)) = (
            std::env::var_os("FUJI_TEST_RAW"),
            std::env::var_os("FUJI_TEST_LIBRAW"),
        ) else {
            return;
        };
        let raw_path = PathBuf::from(raw_path);
        if raw_path.file_name().and_then(|name| name.to_str()) != Some("DXT51792.RAF") {
            return;
        }
        let decoder =
            InstalledLibRaw::load(Path::new(&library_path)).expect("load installed LibRaw");
        let started = Instant::now();
        let decoded = decoder
            .decode(&raw_path, DecodeOptions::default())
            .expect("decode DXT51792");
        let elapsed = started.elapsed();
        let checksum = pixel_sha256(&decoded.pixels);
        assert_eq!([decoded.width, decoded.height], [3864, 2576]);
        assert_eq!(
            decoded.metadata.camera_white_balance,
            [531.0, 302.0, 775.0, 0.0]
        );
        assert_eq!(decoded.metadata.headroom.black_levels, Some([1023; 4]));
        assert_eq!(decoded.metadata.headroom.white_level, Some(16_383));
        assert_eq!(
            checksum,
            "4fe76f257bd6cc1c81edce73a33765730ab95086621741a0210a9de78b65d3ab"
        );
        drop(decoded);

        let default_started = Instant::now();
        let default_scale = decoder
            .decode(
                &raw_path,
                DecodeOptions {
                    preserve_highlight_headroom: false,
                    ..DecodeOptions::default()
                },
            )
            .expect("decode DXT51792 without headroom extension");
        let default_elapsed = default_started.elapsed();
        assert_eq!([default_scale.width, default_scale.height], [3864, 2576]);
        assert_eq!(
            pixel_sha256(&default_scale.pixels),
            "0c15f7748068e8bbdc9da9b80739ca3459eba03d05d0defef75c8ce4c17c5757"
        );
        eprintln!(
            "DXT51792 native half-size: headroom={elapsed:?}, default={default_elapsed:?}, VmHWM={:?}",
            peak_rss_kib()
        );
    }

    #[test]
    fn optionally_measures_camera_linear_dxt51792_residual() {
        let (Some(raw_path), Some(library_path)) = (
            std::env::var_os("FUJI_TEST_RAW"),
            std::env::var_os("FUJI_TEST_LIBRAW"),
        ) else {
            return;
        };
        let raw_path = PathBuf::from(raw_path);
        if !raw_path
            .file_stem()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with("DXT51792"))
        {
            return;
        }
        let decoder =
            InstalledLibRaw::load(Path::new(&library_path)).expect("load installed LibRaw");

        let inspect_started = Instant::now();
        let inspection = decoder.inspect(&raw_path).expect("inspect DXT51792");
        let inspect_elapsed = inspect_started.elapsed();
        assert_eq!(inspection.camera_white_balance, [531.0, 302.0, 775.0, 0.0]);
        assert_eq!(inspection.identified_camera.normalized_model, "X-T5");

        let direct_started = Instant::now();
        let direct = decoder
            .decode(&raw_path, DecodeOptions::default())
            .expect("direct ProPhoto decode");
        let direct_elapsed = direct_started.elapsed();
        let direct_hash = pixel_sha256(&direct.pixels);

        // Isolate the public LibRaw camera matrix from the pre-WB cache
        // hypothesis: the same as-shot gains with output_color=0 must be
        // reconstructable by the exported camera-to-ProPhoto matrix alone.
        let matrix_oracle_started = Instant::now();
        let matrix_oracle = decoder
            .decode_camera_color(
                &raw_path,
                CameraLinearOptions::default(),
                direct.metadata.camera_white_balance,
            )
            .expect("as-shot camera-color decode");
        let matrix_oracle_elapsed = matrix_oracle_started.elapsed();
        let matrix_transform = matrix_oracle
            .transform([1.0; 4])
            .expect("construct matrix-only transform");
        let mut matrix_reconstructed = vec![0_u16; matrix_oracle.pixels.len()];
        matrix_transform
            .write_prophoto_u16(&matrix_oracle.pixels, &mut matrix_reconstructed)
            .expect("apply camera-to-ProPhoto matrix");
        let matrix_difference = code_difference(&direct.pixels, &matrix_reconstructed);
        eprintln!(
            "DXT51792 matrix diagnostic: rgb_cam={:?}, camera_to_prophoto={:?}, direct_first={:?}, camera_first={:?}, reconstructed_first={:?}, camera_sha256={}",
            inspection.rgb_camera_matrix,
            matrix_oracle.camera_to_linear_prophoto,
            &direct.pixels[..24],
            &matrix_oracle.pixels[..24],
            &matrix_reconstructed[..24],
            pixel_sha256(&matrix_oracle.pixels),
        );

        let camera_started = Instant::now();
        let camera = decoder
            .decode_camera_linear(&raw_path, CameraLinearOptions::default())
            .expect("camera-linear decode");
        let camera_elapsed = camera_started.elapsed();
        assert_eq!([camera.width, camera.height], [direct.width, direct.height]);
        assert_eq!(
            camera.metadata.camera_white_balance,
            direct.metadata.camera_white_balance
        );

        let transform = camera
            .transform(camera.metadata.camera_white_balance)
            .expect("construct as-shot transform");
        let mut reconstructed = vec![0_u16; camera.pixels.len()];
        let transform_started = Instant::now();
        transform
            .write_prophoto_u16(&camera.pixels, &mut reconstructed)
            .expect("reconstruct ProPhoto");
        let transform_elapsed = transform_started.elapsed();
        let reconstructed_hash = pixel_sha256(&reconstructed);
        let camera_hash = pixel_sha256(&camera.pixels);
        let difference = code_difference(&direct.pixels, &reconstructed);

        eprintln!(
            "DXT51792 camera-linear experiment: inspect={inspect_elapsed:?}, direct={direct_elapsed:?}, matrix_oracle_decode={matrix_oracle_elapsed:?}, neutral_decode={camera_elapsed:?}, tile_transform={transform_elapsed:?}, VmHWM={:?}, direct_sha256={direct_hash}, camera_sha256={camera_hash}, reconstructed_sha256={reconstructed_hash}, matrix_MAE={:.6}, matrix_p99={}, matrix_max={}, matrix_exact={:.6}%, neutral_MAE={:.6}, neutral_p99={}, neutral_max={}, neutral_exact={:.6}%, neutral_<=1={:.6}%, neutral_<=2={:.6}%",
            peak_rss_kib(),
            matrix_difference.mean_absolute,
            matrix_difference.p99,
            matrix_difference.maximum,
            100.0 * matrix_difference.exact_fraction,
            difference.mean_absolute,
            difference.p99,
            difference.maximum,
            100.0 * difference.exact_fraction,
            100.0 * difference.within_one_fraction,
            100.0 * difference.within_two_fraction,
        );
        assert!(
            matrix_difference.maximum <= 2,
            "public LibRaw matrix reconstruction exceeded the code tolerance: {matrix_difference:?}"
        );
        assert!(
            difference.maximum <= 2 && difference.within_one_fraction < 0.999_99,
            "neutral cache must retain its measured non-equivalence classification: {difference:?}"
        );
    }

    #[test]
    fn optionally_validates_x100vi_camera_linear_half_and_full() {
        let (Some(raw_path), Some(library_path)) = (
            std::env::var_os("FUJI_TEST_X100VI_RAW"),
            std::env::var_os("FUJI_TEST_LIBRAW"),
        ) else {
            return;
        };
        let raw_path = PathBuf::from(raw_path);
        let decoder =
            InstalledLibRaw::load(Path::new(&library_path)).expect("load installed LibRaw");
        let inspection = decoder.inspect(&raw_path).expect("inspect X100VI");
        assert_eq!(inspection.identified_camera.normalized_model, "X100VI");

        let direct_started = Instant::now();
        let direct = decoder
            .decode(&raw_path, DecodeOptions::default())
            .expect("direct X100VI half decode");
        let direct_elapsed = direct_started.elapsed();
        let direct_hash = pixel_sha256(&direct.pixels);

        let camera_oracle_started = Instant::now();
        let camera_oracle = decoder
            .decode_camera_color(
                &raw_path,
                CameraLinearOptions::default(),
                direct.metadata.camera_white_balance,
            )
            .expect("as-shot X100VI camera-color decode");
        let camera_oracle_elapsed = camera_oracle_started.elapsed();
        assert_eq!(
            [camera_oracle.width, camera_oracle.height],
            [direct.width, direct.height]
        );
        assert_eq!(camera_oracle.pixels, direct.pixels);

        // A user-selected WB must retain the same output_color=0 coordinates
        // while LibRaw applies the requested gains before X-Trans demosaic.
        // Exact equivalence with the explicit camera-color oracle catches an
        // accidental return to the X-T5 output_color=4 path.
        let custom_white_balance = [720.0, 302.0, 420.0, 0.0];
        let custom_direct = decoder
            .decode(
                &raw_path,
                DecodeOptions {
                    white_balance: WhiteBalance::User(custom_white_balance),
                    ..DecodeOptions::default()
                },
            )
            .expect("decode X100VI custom white balance");
        let custom_oracle = decoder
            .decode_camera_color(
                &raw_path,
                CameraLinearOptions::default(),
                custom_white_balance,
            )
            .expect("decode X100VI custom-WB camera-color oracle");
        assert_eq!(
            custom_direct.metadata.applied_white_balance,
            custom_white_balance
        );
        assert_eq!(custom_direct.pixels, custom_oracle.pixels);
        assert!(custom_direct.pixels.iter().any(|value| *value > 0));
        eprintln!(
            "X100VI camera-coordinate half validation: dimensions={}x{}, WB={:?}, direct={direct_elapsed:?}, oracle={camera_oracle_elapsed:?}, VmHWM={:?}, direct_sha256={direct_hash}, custom_sha256={}",
            direct.width,
            direct.height,
            inspection.camera_white_balance,
            peak_rss_kib(),
            pixel_sha256(&custom_direct.pixels),
        );
        drop(custom_oracle);
        drop(custom_direct);
        drop(camera_oracle);
        drop(direct);

        if std::env::var_os("FUJI_TEST_X100VI_FULL").as_deref() != Some("1".as_ref()) {
            return;
        }
        let full_direct_started = Instant::now();
        let full_direct = decoder
            .decode(
                &raw_path,
                DecodeOptions {
                    half_size: false,
                    ..DecodeOptions::default()
                },
            )
            .expect("direct X100VI full decode");
        let full_direct_elapsed = full_direct_started.elapsed();
        let full_size = [full_direct.width, full_direct.height];
        let full_direct_hash = pixel_sha256(&full_direct.pixels);
        let full_oracle_started = Instant::now();
        let full_oracle = decoder
            .decode_camera_color(
                &raw_path,
                CameraLinearOptions {
                    half_size: false,
                    ..CameraLinearOptions::default()
                },
                inspection.camera_white_balance,
            )
            .expect("as-shot X100VI full camera-color oracle");
        let full_oracle_elapsed = full_oracle_started.elapsed();
        assert_eq!([full_oracle.width, full_oracle.height], full_size);
        assert_eq!(full_oracle.pixels, full_direct.pixels);
        eprintln!(
            "X100VI camera-coordinate full validation: dimensions={}x{}, direct={full_direct_elapsed:?}, oracle={full_oracle_elapsed:?}, VmHWM={:?}, direct_sha256={full_direct_hash}",
            full_size[0],
            full_size[1],
            peak_rss_kib(),
        );
    }

    #[test]
    fn optionally_matches_x100vi_blue_scene_golden() {
        let (Some(raw_path), Some(library_path)) = (
            std::env::var_os("FUJI_TEST_X100VI_COLOR_RAW"),
            std::env::var_os("FUJI_TEST_LIBRAW"),
        ) else {
            return;
        };
        let raw_path = PathBuf::from(raw_path);
        assert_eq!(
            raw_path.file_stem().and_then(|value| value.to_str()),
            Some("_DSF7103"),
            "X100VI color regression requires the exact _DSF7103 fixture"
        );
        let decoder =
            InstalledLibRaw::load(Path::new(&library_path)).expect("load installed LibRaw");
        let decoded = decoder
            .decode(&raw_path, DecodeOptions::default())
            .expect("decode X100VI blue-scene fixture");

        assert_eq!([decoded.width, decoded.height], [3_864, 2_576]);
        assert_eq!(
            decoded.metadata.camera_white_balance,
            [559.0, 302.0, 511.0, 0.0]
        );
        assert_eq!(
            pixel_sha256(&decoded.pixels),
            "7e954a42528fff81197da2f72892139e1d62dd1bb820d13b592df1b07fc9ff55"
        );

        let custom = decoder
            .decode(
                &raw_path,
                DecodeOptions {
                    white_balance: WhiteBalance::User([720.0, 302.0, 420.0, 0.0]),
                    ..DecodeOptions::default()
                },
            )
            .expect("decode X100VI blue-scene custom-WB fixture");
        assert_eq!(
            pixel_sha256(&custom.pixels),
            "0d717310591842a317f7d11b6c565b43badd94356eaab1d8303f6030ea92e52a"
        );
    }

    #[derive(Debug)]
    struct CodeDifference {
        mean_absolute: f64,
        p99: u16,
        maximum: u16,
        exact_fraction: f64,
        within_one_fraction: f64,
        within_two_fraction: f64,
    }

    fn code_difference(reference: &[u16], candidate: &[u16]) -> CodeDifference {
        assert_eq!(reference.len(), candidate.len());
        // Keep the 512-KiB exact code-difference histogram off Rust's small
        // per-test thread stack.
        let mut histogram = vec![0_u64; 65_536];
        let mut absolute_sum = 0_u128;
        let mut exact = 0_u64;
        let mut within_one = 0_u64;
        let mut within_two = 0_u64;
        for (&reference, &candidate) in reference.iter().zip(candidate) {
            let difference = reference.abs_diff(candidate);
            histogram[usize::from(difference)] += 1;
            absolute_sum += u128::from(difference);
            exact += u64::from(difference == 0);
            within_one += u64::from(difference <= 1);
            within_two += u64::from(difference <= 2);
        }
        let count = reference.len() as u64;
        let p99_rank = ((count as u128 * 99 + 99) / 100) as u64;
        let mut cumulative = 0_u64;
        let mut p99 = None;
        let mut maximum = 0_u16;
        for (difference, frequency) in histogram.into_iter().enumerate() {
            if frequency != 0 {
                maximum = difference as u16;
            }
            cumulative += frequency;
            if cumulative >= p99_rank && p99.is_none() {
                p99 = Some(difference as u16);
            }
        }
        CodeDifference {
            mean_absolute: absolute_sum as f64 / count as f64,
            p99: p99.unwrap_or(0),
            maximum,
            exact_fraction: exact as f64 / count as f64,
            within_one_fraction: within_one as f64 / count as f64,
            within_two_fraction: within_two as f64 / count as f64,
        }
    }

    fn pixel_sha256(samples: &[u16]) -> String {
        let mut digest = Sha256::new();
        for sample in samples {
            digest.update(sample.to_le_bytes());
        }
        hex_digest(digest.finalize())
    }

    fn peak_rss_kib() -> Option<u64> {
        fs::read_to_string("/proc/self/status")
            .ok()?
            .lines()
            .find_map(|line| line.strip_prefix("VmHWM:"))?
            .split_whitespace()
            .next()?
            .parse()
            .ok()
    }
}
