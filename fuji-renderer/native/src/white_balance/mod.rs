//! DNG-compatible Fujifilm Temperature/Tint resolution.
//!
//! The numerical path is a direct bounded-memory port of the trusted Python
//! renderer: Adobe's Robertson Temperature/Tint coordinates, dual-illuminant
//! DCP matrix interpolation, the calibrated X-T5/X100VI camera-neutral model,
//! LibRaw user multipliers, and the empirical relative ForwardMatrix stage.

mod matrix;
mod temperature;

pub use temperature::{
    lightroom_temperature_from_position, lightroom_temperature_to_position,
    lightroom_tint_from_position, lightroom_tint_to_position, temperature_tint_to_xy,
    xy_to_temperature_tint,
};

use std::fmt;

use crate::color::DcpProfile;

use matrix::{interpolate, inverse, left_diagonal, multiply, transform, IDENTITY};

/// Row-major 3x3 transform applied to interleaved linear-ProPhoto RGB tiles.
pub type WhiteBalanceMatrix = [[f64; 3]; 3];

const D50_XY: Xy = Xy {
    x: 0.3457,
    y: 0.3585,
};

const PROPHOTO_TO_XYZ_D50: WhiteBalanceMatrix = [
    [0.797_674_9, 0.135_191_7, 0.031_353_4],
    [0.288_040_2, 0.711_874_1, 0.000_085_7],
    [0.0, 0.0, 0.825_210_0],
];

// Effective AnalogBalance * CameraCalibration for the shared X-T5/X100VI
// Adobe Standard camera coordinates. See white_balance.py for provenance.
const EFFECTIVE_AB_CC_DIAGONAL: [f64; 3] = [0.926_073_896_794_127_1, 1.0, 1.012_422_313_814_804];

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Xy {
    pub x: f64,
    pub y: f64,
}

impl Xy {
    pub fn new(x: f64, y: f64) -> Result<Self, WhiteBalanceError> {
        if !x.is_finite() || !y.is_finite() || x <= 0.0 || y <= 0.0 || x + y >= 1.0 {
            return Err(WhiteBalanceError::InvalidWhitePoint { x, y });
        }
        Ok(Self { x, y })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FujiCamera {
    XT5,
    X100Vi,
}

impl FujiCamera {
    pub const fn normalized_model(self) -> &'static str {
        match self {
            Self::XT5 => "X-T5",
            Self::X100Vi => "X100VI",
        }
    }

    fn from_profile(profile: &DcpProfile) -> Result<Self, WhiteBalanceError> {
        match profile.unique_camera_model() {
            Some("Fujifilm X-T5") => Ok(Self::XT5),
            Some("Fujifilm X100VI") => Ok(Self::X100Vi),
            Some(model) => Err(WhiteBalanceError::UnsupportedCamera(model.to_owned())),
            None => Err(WhiteBalanceError::MissingProfileData("UniqueCameraModel")),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TemperatureTint {
    pub temperature: f64,
    pub tint: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct WhiteBalanceResolution {
    pub camera: FujiCamera,
    pub as_shot: TemperatureTint,
    pub as_shot_xy: Xy,
    pub requested_temperature: Option<f64>,
    pub requested_tint: Option<f64>,
    pub resolved: TemperatureTint,
    pub resolved_xy: Xy,
    /// Values ready for `raw::WhiteBalance::User` and LibRaw's `user_mul`.
    pub libraw_user_multipliers: [f32; 4],
}

#[derive(Debug, Clone, PartialEq)]
pub enum WhiteBalanceError {
    InvalidTemperaturePosition(f64),
    InvalidTintPosition(f64),
    InvalidTemperature(f64),
    InvalidTint(f64),
    InvalidWhitePoint { x: f64, y: f64 },
    InvalidCameraNeutral,
    InvalidCameraMultipliers,
    InvalidTileLength(usize),
    NonFiniteTileValue { pixel: usize, channel: usize },
    MissingProfileData(&'static str),
    UnsupportedIlluminant(u32),
    UnsupportedCamera(String),
    SingularProfileMatrix(&'static str),
    InvalidForwardMatrix,
    TemperatureProjectionFailed,
}

impl fmt::Display for WhiteBalanceError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidTemperaturePosition(value) => {
                write!(formatter, "temperature position {value} is outside 0..=100")
            }
            Self::InvalidTintPosition(value) => {
                write!(formatter, "tint position {value} is outside 0..=100")
            }
            Self::InvalidTemperature(value) => {
                write!(formatter, "temperature {value} is invalid")
            }
            Self::InvalidTint(value) => write!(formatter, "tint {value} is invalid"),
            Self::InvalidWhitePoint { x, y } => {
                write!(formatter, "CIE xy white point ({x}, {y}) is invalid")
            }
            Self::InvalidCameraNeutral => formatter.write_str("camera neutral is invalid"),
            Self::InvalidCameraMultipliers => {
                formatter.write_str("LibRaw camera multipliers are invalid")
            }
            Self::InvalidTileLength(length) => write!(
                formatter,
                "interleaved linear-ProPhoto tile length {length} is not divisible by three"
            ),
            Self::NonFiniteTileValue { pixel, channel } => {
                write!(
                    formatter,
                    "tile pixel {pixel} channel {channel} is not finite"
                )
            }
            Self::MissingProfileData(name) => {
                write!(formatter, "DCP is missing required {name}")
            }
            Self::UnsupportedIlluminant(value) => {
                write!(
                    formatter,
                    "DCP calibration illuminant {value} is unsupported"
                )
            }
            Self::UnsupportedCamera(model) => {
                write!(
                    formatter,
                    "white-balance calibration does not support {model:?}"
                )
            }
            Self::SingularProfileMatrix(name) => write!(formatter, "DCP {name} is singular"),
            Self::InvalidForwardMatrix => {
                formatter.write_str("DCP produced an invalid relative ForwardMatrix")
            }
            Self::TemperatureProjectionFailed => {
                formatter.write_str("Temperature/Tint projection did not converge")
            }
        }
    }
}

impl std::error::Error for WhiteBalanceError {}

fn calibration_temperature(profile: &DcpProfile, index: usize) -> Result<f64, WhiteBalanceError> {
    let illuminant =
        profile
            .calibration_illuminant(index)
            .ok_or(WhiteBalanceError::MissingProfileData(if index == 0 {
                "CalibrationIlluminant1"
            } else {
                "CalibrationIlluminant2"
            }))?;
    match illuminant {
        17 => Ok(2850.0),
        18 | 19 | 21 => Ok(6500.0),
        20 => Ok(5500.0),
        22 => Ok(7500.0),
        23 => Ok(5000.0),
        24 => Ok(3200.0),
        value => Err(WhiteBalanceError::UnsupportedIlluminant(value)),
    }
}

#[derive(Clone, Copy)]
enum ProfileMatrix {
    Color,
    Forward,
}

impl ProfileMatrix {
    const fn name(self, index: usize) -> &'static str {
        match (self, index) {
            (Self::Color, 0) => "ColorMatrix1",
            (Self::Color, _) => "ColorMatrix2",
            (Self::Forward, 0) => "ForwardMatrix1",
            (Self::Forward, _) => "ForwardMatrix2",
        }
    }

    fn get(self, profile: &DcpProfile, index: usize) -> Option<WhiteBalanceMatrix> {
        match self {
            Self::Color => profile.color_matrix(index),
            Self::Forward => profile.forward_matrix(index),
        }
    }
}

fn interpolated_profile_matrix(
    profile: &DcpProfile,
    xy: Xy,
    kind: ProfileMatrix,
) -> Result<WhiteBalanceMatrix, WhiteBalanceError> {
    let (temperature, _) = xy_to_temperature_tint(xy)?;
    let mut first_temperature = calibration_temperature(profile, 0)?;
    let mut second_temperature = calibration_temperature(profile, 1)?;
    let mut first = kind
        .get(profile, 0)
        .ok_or(WhiteBalanceError::MissingProfileData(kind.name(0)))?;
    let mut second = kind
        .get(profile, 1)
        .ok_or(WhiteBalanceError::MissingProfileData(kind.name(1)))?;
    if first_temperature > second_temperature {
        std::mem::swap(&mut first_temperature, &mut second_temperature);
        std::mem::swap(&mut first, &mut second);
    }
    let weight = if temperature <= first_temperature {
        1.0
    } else if temperature >= second_temperature {
        0.0
    } else {
        let reciprocal = 1.0 / temperature;
        (reciprocal - 1.0 / second_temperature)
            / (1.0 / first_temperature - 1.0 / second_temperature)
    };
    Ok(interpolate(first, second, weight))
}

fn xyz_to_camera_matrix(
    profile: &DcpProfile,
    xy: Xy,
) -> Result<WhiteBalanceMatrix, WhiteBalanceError> {
    Ok(left_diagonal(
        EFFECTIVE_AB_CC_DIAGONAL,
        interpolated_profile_matrix(profile, xy, ProfileMatrix::Color)?,
    ))
}

fn xy_to_xyz(xy: Xy) -> [f64; 3] {
    [xy.x / xy.y, 1.0, (1.0 - xy.x - xy.y) / xy.y]
}

fn xyz_to_xy(xyz: [f64; 3]) -> Result<Xy, WhiteBalanceError> {
    if xyz.iter().any(|value| !value.is_finite()) {
        return Err(WhiteBalanceError::InvalidWhitePoint {
            x: f64::NAN,
            y: f64::NAN,
        });
    }
    let total = xyz[0] + xyz[1] + xyz[2];
    if total <= 0.0 {
        return Ok(D50_XY);
    }
    Xy::new(xyz[0] / total, xyz[1] / total)
}

/// Resolve a requested white point to a normalized camera-neutral vector.
pub fn camera_neutral_for_white(
    profile: &DcpProfile,
    temperature: f64,
    tint: f64,
) -> Result<[f64; 3], WhiteBalanceError> {
    FujiCamera::from_profile(profile)?;
    let xy = temperature_tint_to_xy(temperature, tint)?;
    let camera_white = transform(xyz_to_camera_matrix(profile, xy)?, xy_to_xyz(xy));
    let maximum = camera_white[0].max(camera_white[1]).max(camera_white[2]);
    if !maximum.is_finite() || maximum <= 0.0 {
        return Err(WhiteBalanceError::InvalidCameraNeutral);
    }
    Ok(camera_white.map(|value| (value / maximum).clamp(0.001, 1.0)))
}

/// Invert a camera-neutral vector with the DNG SDK's fixed-point iteration.
pub fn camera_neutral_to_xy(
    profile: &DcpProfile,
    neutral: [f64; 3],
) -> Result<Xy, WhiteBalanceError> {
    FujiCamera::from_profile(profile)?;
    if neutral
        .iter()
        .any(|value| !value.is_finite() || *value <= 0.0)
    {
        return Err(WhiteBalanceError::InvalidCameraNeutral);
    }

    let mut last = D50_XY;
    for pass_index in 0..30 {
        let matrix = xyz_to_camera_matrix(profile, last)?;
        let inverse =
            inverse(matrix).ok_or(WhiteBalanceError::SingularProfileMatrix("ColorMatrix"))?;
        let mut next = xyz_to_xy(transform(inverse, neutral))?;
        if (next.x - last.x).abs() + (next.y - last.y).abs() < 1.0e-7 {
            return Ok(next);
        }
        if pass_index == 29 {
            next = Xy::new((last.x + next.x) * 0.5, (last.y + next.y) * 0.5)?;
        }
        last = next;
    }
    Ok(last)
}

/// Convert absolute Temperature/Tint controls into LibRaw user multipliers.
///
/// An omitted component retains the corresponding As Shot coordinate. The
/// current green and fourth multiplier are preserved exactly, preventing an
/// unrelated exposure shift and preserving LibRaw's four-channel contract.
pub fn resolve_camera_white_balance(
    profile: &DcpProfile,
    camera_multipliers: [f32; 4],
    temperature: Option<f64>,
    tint: Option<f64>,
) -> Result<WhiteBalanceResolution, WhiteBalanceError> {
    let camera = FujiCamera::from_profile(profile)?;
    let current = camera_multipliers.map(f64::from);
    if current.iter().any(|value| !value.is_finite())
        || current[..3].iter().any(|value| *value <= 0.0)
        || current[3] < 0.0
    {
        return Err(WhiteBalanceError::InvalidCameraMultipliers);
    }

    let mut neutral = [1.0 / current[0], 1.0 / current[1], 1.0 / current[2]];
    let neutral_maximum = neutral[0].max(neutral[1]).max(neutral[2]);
    for value in &mut neutral {
        *value /= neutral_maximum;
    }
    let as_shot_xy = camera_neutral_to_xy(profile, neutral)?;
    let (as_shot_temperature, as_shot_tint) = xy_to_temperature_tint(as_shot_xy)?;
    let resolved_temperature = temperature.unwrap_or(as_shot_temperature);
    let resolved_tint = tint.unwrap_or(as_shot_tint);
    let target_neutral = camera_neutral_for_white(profile, resolved_temperature, resolved_tint)?;
    let target_ratios = target_neutral.map(|value| 1.0 / value);
    let target = [
        (target_ratios[0] / target_ratios[1] * current[1]) as f32,
        camera_multipliers[1],
        (target_ratios[2] / target_ratios[1] * current[1]) as f32,
        camera_multipliers[3],
    ];
    if target[..3]
        .iter()
        .any(|value| !value.is_finite() || *value <= 0.0)
    {
        return Err(WhiteBalanceError::InvalidCameraMultipliers);
    }
    let resolved_xy = temperature_tint_to_xy(resolved_temperature, resolved_tint)?;
    Ok(WhiteBalanceResolution {
        camera,
        as_shot: TemperatureTint {
            temperature: as_shot_temperature,
            tint: as_shot_tint,
        },
        as_shot_xy,
        requested_temperature: temperature,
        requested_tint: tint,
        resolved: TemperatureTint {
            temperature: resolved_temperature,
            tint: resolved_tint,
        },
        resolved_xy,
        libraw_user_multipliers: target,
    })
}

/// Build the neutral-preserving, relative Adobe Standard ForwardMatrix
/// correction used by both supported Fujifilm cameras.
pub fn relative_forward_matrix_correction(
    profile: &DcpProfile,
    as_shot_xy: Xy,
    target_xy: Xy,
) -> Result<WhiteBalanceMatrix, WhiteBalanceError> {
    FujiCamera::from_profile(profile)?;
    let forward_as_shot = interpolated_profile_matrix(profile, as_shot_xy, ProfileMatrix::Forward)?;
    let forward_target = interpolated_profile_matrix(profile, target_xy, ProfileMatrix::Forward)?;
    let inverse_target =
        inverse(forward_target).ok_or(WhiteBalanceError::SingularProfileMatrix("ForwardMatrix"))?;
    let xyz_to_prophoto = inverse(PROPHOTO_TO_XYZ_D50)
        .ok_or(WhiteBalanceError::SingularProfileMatrix("ProPhoto matrix"))?;
    let mut relative = multiply(
        multiply(multiply(xyz_to_prophoto, forward_as_shot), inverse_target),
        PROPHOTO_TO_XYZ_D50,
    );
    for row in &mut relative {
        let sum = row[0] + row[1] + row[2];
        if !sum.is_finite() || sum.abs() < 1.0e-12 {
            return Err(WhiteBalanceError::InvalidForwardMatrix);
        }
        for value in row {
            *value /= sum;
            if !value.is_finite() {
                return Err(WhiteBalanceError::InvalidForwardMatrix);
            }
        }
    }
    Ok(relative)
}

/// Apply a relative WB compatibility matrix directly to one linear-ProPhoto
/// tile. The operation is in place, allocates no per-image scratch, accepts
/// unclipped scene-linear values, and validates the complete tile before the
/// first write.
pub fn apply_forward_matrix_correction_in_place(
    linear_prophoto: &mut [f32],
    correction: WhiteBalanceMatrix,
) -> Result<(), WhiteBalanceError> {
    if linear_prophoto.len() % 3 != 0 {
        return Err(WhiteBalanceError::InvalidTileLength(linear_prophoto.len()));
    }
    if correction.iter().flatten().any(|value| !value.is_finite()) {
        return Err(WhiteBalanceError::InvalidForwardMatrix);
    }
    for (pixel, channels) in linear_prophoto.chunks_exact(3).enumerate() {
        for (channel, value) in channels.iter().enumerate() {
            if !value.is_finite() {
                return Err(WhiteBalanceError::NonFiniteTileValue { pixel, channel });
            }
        }
    }
    for pixel in linear_prophoto.chunks_exact_mut(3) {
        let source = [
            f64::from(pixel[0]),
            f64::from(pixel[1]),
            f64::from(pixel[2]),
        ];
        let output = transform(correction, source);
        pixel.copy_from_slice(&[output[0] as f32, output[1] as f32, output[2] as f32]);
    }
    Ok(())
}

/// The identity is exposed for callers that keep one branch-free tile loop.
pub const fn identity_correction() -> WhiteBalanceMatrix {
    IDENTITY
}

#[cfg(test)]
mod tests;
