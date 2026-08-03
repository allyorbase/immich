//! Version-gated, bounded-output Fujifilm RAW decoding through LibRaw's C API.
//!
//! The public boundary owns its interleaved `u16` result. LibRaw's temporary
//! memory is released before `decode` returns, and no full-frame floating
//! point image is created at this stage.

mod camera_linear;
mod decoder;
mod ffi;
mod geometry;

pub use camera_linear::{
    CameraLinearError, CameraLinearOptions, CameraLinearRaw, CameraLinearTransform,
    CameraToProPhotoMatrix,
};
pub use decoder::{InstalledLibRaw, SUPPORTED_LIBRAW_VERSION, SUPPORTED_RAWPY_VERSION};
pub use geometry::{shift_xtrans_for_origin, GeometryPlan, GeometrySource, XtransTable};

/// Whether the creative-profile pipeline consumes LibRaw camera-color output.
///
/// This is deliberately camera-specific: X-T5 is a validated ProPhoto
/// contract, while X100VI Lightroom parity requires LibRaw output_color=0.
pub(crate) fn uses_camera_profile_coordinates(camera_model: &str) -> bool {
    camera_model == "X100VI"
}

use std::io;
use std::path::PathBuf;

use thiserror::Error;

#[derive(Debug, Error)]
pub enum RawDecodeError {
    #[error("RAF metadata error: {0}")]
    Raf(String),
    #[error("unsupported RAW decode: {0}")]
    Unsupported(String),
    #[error("invalid white-balance multipliers: {0}")]
    WhiteBalance(String),
    #[error("LibRaw installation error: {0}")]
    Installation(String),
    #[error("LibRaw {stage} failed ({code}): {message}")]
    LibRaw {
        stage: &'static str,
        code: i32,
        message: String,
    },
    #[error("LibRaw returned no {0}")]
    Null(&'static str),
    #[error("decoded image dimensions overflow addressable memory")]
    ImageTooLarge,
    #[error(transparent)]
    Io(#[from] io::Error),
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum WhiteBalance {
    Camera,
    User([f32; 4]),
}

impl Default for WhiteBalance {
    fn default() -> Self {
        Self::Camera
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DecodeOptions {
    pub half_size: bool,
    pub white_balance: WhiteBalance,
    pub preserve_highlight_headroom: bool,
}

impl Default for DecodeOptions {
    fn default() -> Self {
        Self {
            half_size: true,
            white_balance: WhiteBalance::Camera,
            preserve_highlight_headroom: true,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputOrientation {
    Native,
    Rotate180,
    Rotate90CounterClockwise,
    Rotate90Clockwise,
}

impl OutputOrientation {
    fn from_libraw(value: i32) -> Result<Self, RawDecodeError> {
        match value {
            0 => Ok(Self::Native),
            3 => Ok(Self::Rotate180),
            5 => Ok(Self::Rotate90CounterClockwise),
            6 => Ok(Self::Rotate90Clockwise),
            _ => Err(RawDecodeError::Unsupported(format!(
                "LibRaw output rotation code {value}"
            ))),
        }
    }

    const fn swaps_dimensions(self) -> bool {
        matches!(
            self,
            Self::Rotate90CounterClockwise | Self::Rotate90Clockwise
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IdentifiedCamera {
    pub make: String,
    pub model: String,
    pub normalized_model: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct HeadroomNormalization {
    pub enabled: bool,
    pub libraw_user_saturation: Option<u32>,
    pub black_levels: Option<[u32; 4]>,
    pub white_level: Option<u32>,
    pub normalization_divisor: u32,
    pub uint16_to_linear_scale: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct DecodeMetadata {
    pub source_path: PathBuf,
    pub rawpy_version: String,
    pub libraw_version: [u32; 3],
    pub libraw_version_text: String,
    pub libraw_library: PathBuf,
    pub libraw_library_sha256: String,
    pub identified_camera: IdentifiedCamera,
    pub camera_white_balance: [f32; 4],
    pub applied_white_balance: [f32; 4],
    pub geometry: GeometryPlan,
    pub orientation: OutputOrientation,
    pub half_size: bool,
    pub headroom: HeadroomNormalization,
}

/// Metadata available after LibRaw identification, without unpacking or
/// demosaicing the mosaic. This lets a caller resolve Temperature/Tint before
/// its one full decode rather than decoding twice to discover camera WB.
#[derive(Debug, Clone, PartialEq)]
pub struct RawInspection {
    pub source_path: PathBuf,
    pub rawpy_version: String,
    pub libraw_version: [u32; 3],
    pub libraw_version_text: String,
    pub libraw_library: PathBuf,
    pub libraw_library_sha256: String,
    pub identified_camera: IdentifiedCamera,
    pub camera_white_balance: [f32; 4],
    pub daylight_white_balance: [f32; 4],
    pub rgb_camera_matrix: [[f32; 4]; 3],
    pub geometry: GeometryPlan,
    pub orientation: OutputOrientation,
    pub black_levels: [u32; 4],
    pub white_level: u32,
}

#[derive(Debug, Clone, PartialEq)]
pub struct DecodedRaw {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u16>,
    pub metadata: DecodeMetadata,
}

impl DecodedRaw {
    pub fn pixel_count(&self) -> usize {
        self.width as usize * self.height as usize
    }

    pub fn expected_sample_count(&self) -> Option<usize> {
        self.pixel_count().checked_mul(3)
    }
}
