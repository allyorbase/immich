//! Fujifilm embedded lens metadata and bounded-row correction.
//!
//! Fuji RAF files carry distortion, lateral chromatic-aberration, and
//! vignette tables in the TIFF rooted at the raw payload. This module parses
//! those bounded tables independently and reproduces the existing Python
//! renderer's default linear-light stage without dense remap grids.

mod geometry;
mod metadata;
mod polynomial;
mod remap;
mod vignette;

#[cfg(test)]
mod tests;

use std::fmt;
use std::io;

pub use geometry::{
    compose_odd_radial_polynomials, FujiChromaticAberrationTable, FujiDistortionTable,
    FujiLensGeometryModel, FujiLensWarp, LensChannel, OddRadialPolynomial,
};
pub use metadata::{read_fuji_lens_models, FujiLensModels};
pub use remap::{
    apply_default_lens_corrections, LensCancellation, LensCorrectionOptions, LensCorrectionPlan,
    LensCorrectionReport, NeverCancel,
};
pub use vignette::FujiVignetteModel;

pub const ORIENTATION_NATIVE: DecodedOrientation = DecodedOrientation::Native;
pub const ORIENTATION_ROTATE_90_CW: DecodedOrientation = DecodedOrientation::Rotate90Cw;
pub const ORIENTATION_ROTATE_180: DecodedOrientation = DecodedOrientation::Rotate180;
pub const ORIENTATION_ROTATE_90_CCW: DecodedOrientation = DecodedOrientation::Rotate90Ccw;

const MAX_IMAGE_DIMENSION: u32 = 65_535;
const MAX_IMAGE_SAMPLES: u64 = 1_500_000_000;

#[derive(Debug)]
pub enum LensError {
    Io(io::Error),
    Raf(crate::raf::RafError),
    Format(String),
    InvalidModel(String),
    InvalidInput(String),
    Cancelled,
}

impl fmt::Display for LensError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(formatter, "lens I/O failed: {error}"),
            Self::Raf(error) => write!(formatter, "lens RAF metadata failed: {error}"),
            Self::Format(message) | Self::InvalidModel(message) | Self::InvalidInput(message) => {
                formatter.write_str(message)
            }
            Self::Cancelled => formatter.write_str("lens correction cancelled or superseded"),
        }
    }
}

impl std::error::Error for LensError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::Raf(error) => Some(error),
            Self::Format(_) | Self::InvalidModel(_) | Self::InvalidInput(_) | Self::Cancelled => {
                None
            }
        }
    }
}

impl From<io::Error> for LensError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<crate::raf::RafError> for LensError {
    fn from(error: crate::raf::RafError) -> Self {
        Self::Raf(error)
    }
}

pub type LensResult<T> = Result<T, LensError>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SignedRational {
    numerator: i32,
    denominator: i32,
}

impl SignedRational {
    pub fn new(numerator: i32, denominator: i32) -> LensResult<Self> {
        if denominator == 0 {
            return Err(LensError::Format(
                "Fuji embedded lens profile has a zero rational denominator".to_owned(),
            ));
        }
        Ok(Self {
            numerator,
            denominator,
        })
    }

    pub const fn numerator(self) -> i32 {
        self.numerator
    }

    pub const fn denominator(self) -> i32 {
        self.denominator
    }

    pub fn value(self) -> f64 {
        f64::from(self.numerator) / f64::from(self.denominator)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecodedOrientation {
    Native,
    Rotate90Cw,
    Rotate180,
    Rotate90Ccw,
}

impl DecodedOrientation {
    pub fn from_tiff(value: u16) -> LensResult<Self> {
        match value {
            1 => Ok(Self::Native),
            3 => Ok(Self::Rotate180),
            6 => Ok(Self::Rotate90Cw),
            8 => Ok(Self::Rotate90Ccw),
            2 | 4 | 5 | 7 => Err(LensError::InvalidModel(format!(
                "mirrored TIFF Orientation {value} is not supported for lens evaluation"
            ))),
            _ => Err(LensError::InvalidModel(
                "TIFF Orientation must be an integer from 1 through 8".to_owned(),
            )),
        }
    }

    const fn native_dimensions(self, oriented_width: u32, oriented_height: u32) -> [u32; 2] {
        match self {
            Self::Native | Self::Rotate180 => [oriented_width, oriented_height],
            Self::Rotate90Cw | Self::Rotate90Ccw => [oriented_height, oriented_width],
        }
    }

    fn oriented_to_native(
        self,
        x: f64,
        y: f64,
        native_width: u32,
        native_height: u32,
    ) -> (f64, f64) {
        match self {
            Self::Native => (x, y),
            Self::Rotate90Cw => (y, f64::from(native_height - 1) - x),
            Self::Rotate180 => (
                f64::from(native_width - 1) - x,
                f64::from(native_height - 1) - y,
            ),
            Self::Rotate90Ccw => (f64::from(native_width - 1) - y, x),
        }
    }

    fn native_index_to_oriented(
        self,
        x: u32,
        y: u32,
        native_width: u32,
        native_height: u32,
    ) -> (u32, u32) {
        match self {
            Self::Native => (x, y),
            Self::Rotate90Cw => (native_height - 1 - y, x),
            Self::Rotate180 => (native_width - 1 - x, native_height - 1 - y),
            Self::Rotate90Ccw => (y, native_width - 1 - x),
        }
    }
}

fn validate_rgb_dimensions_and_length(
    width: u32,
    height: u32,
    sample_length: usize,
) -> LensResult<usize> {
    if width == 0 || height == 0 {
        return Err(LensError::InvalidInput(
            "lens image dimensions must be nonzero".to_owned(),
        ));
    }
    if width > MAX_IMAGE_DIMENSION || height > MAX_IMAGE_DIMENSION {
        return Err(LensError::InvalidInput(format!(
            "lens image dimensions must not exceed {MAX_IMAGE_DIMENSION}"
        )));
    }
    let expected_u64 = u64::from(width)
        .checked_mul(u64::from(height))
        .and_then(|pixels| pixels.checked_mul(3))
        .ok_or_else(|| LensError::InvalidInput("lens image size overflows".to_owned()))?;
    if expected_u64 > MAX_IMAGE_SAMPLES {
        return Err(LensError::InvalidInput(
            "lens image exceeds the sample safety limit".to_owned(),
        ));
    }
    let expected = usize::try_from(expected_u64)
        .map_err(|_| LensError::InvalidInput("lens image does not fit in memory".to_owned()))?;
    if sample_length != expected {
        return Err(LensError::InvalidInput(format!(
            "linear RGB buffer has {sample_length} samples; expected {expected}"
        )));
    }
    Ok(expected)
}
