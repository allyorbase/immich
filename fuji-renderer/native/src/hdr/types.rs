use std::fmt;
use std::io;

use serde::ser::SerializeMap;
use serde::{Serialize, Serializer};

#[derive(Debug)]
pub enum HdrError {
    Io(io::Error),
    InvalidInput(String),
    InvalidCache(String),
    RegistrationUnavailable(String),
    RegistrationFailed(String),
    Cancelled,
}

impl fmt::Display for HdrError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(formatter, "M-RAW I/O failed: {error}"),
            Self::InvalidInput(message) | Self::InvalidCache(message) => {
                formatter.write_str(message)
            }
            Self::RegistrationUnavailable(message) => {
                write!(
                    formatter,
                    "M-RAW registration backend is unavailable: {message}"
                )
            }
            Self::RegistrationFailed(message) => {
                write!(formatter, "M-RAW registration failed: {message}")
            }
            Self::Cancelled => formatter.write_str("M-RAW fusion was cancelled or superseded"),
        }
    }
}

impl std::error::Error for HdrError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            _ => None,
        }
    }
}

impl From<io::Error> for HdrError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

pub type HdrResult<T> = Result<T, HdrError>;

pub trait HdrCancellation: Sync {
    fn is_cancelled(&self) -> bool;
}

impl<Callback> HdrCancellation for Callback
where
    Callback: Fn() -> bool + Sync,
{
    fn is_cancelled(&self) -> bool {
        self()
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct NeverCancel;

impl HdrCancellation for NeverCancel {
    fn is_cancelled(&self) -> bool {
        false
    }
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub struct RegistrationRuntime {
    pub library: String,
    pub version: String,
    pub requested_threads: u32,
    pub reported_threads: u32,
    pub thread_limit_enforced: bool,
    pub parallel_framework: String,
    pub opencl_enabled: bool,
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RegistrationMethod {
    PhaseCorrelationTranslation,
    PhaseCorrelationThenGradientEccAffine,
    PhaseCorrelationTranslationEccFailed,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct RegistrationMetrics {
    pub method: RegistrationMethod,
    pub runtime: RegistrationRuntime,
    pub phase_shift_small_pixels: [f64; 2],
    pub phase_response: f64,
    pub downsample_scale: f64,
    pub analysis_size: [u32; 2],
    pub full_resolution_size: [u32; 2],
    pub selected_warp_small: [[f32; 3]; 2],
    pub selected_warp_full_resolution: [[f64; 3]; 2],
    pub translation_fraction_of_long_edge: f64,
    pub affine_linear_deviation_from_identity: f64,
    pub valid_source_support_fraction: f64,
    pub inverse_map: bool,
    pub ecc_correlation: Option<f64>,
    pub gradient_rmse_before: f64,
    pub gradient_rmse_after: f64,
    pub improvement_fraction: Option<f64>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum RadiometricFeatures {
    Invalid {
        reason: String,
        sample_pixels: usize,
        minimum_sample_pixels: Option<usize>,
        analysis_size: [u32; 2],
        populated_tiles: Option<usize>,
        minimum_populated_tiles: Option<usize>,
    },
    Valid {
        sample_pixels: usize,
        analysis_size: [u32; 2],
        median_ev_error_after_tag_normalization: f64,
        central_80_percent_span_ev: f64,
        median_absolute_deviation_ev: f64,
        fraction_within_0_35_ev: f64,
        populated_tiles: usize,
        minimum_tile_fraction_within_0_35_ev: f64,
        maximum_tile_central_80_percent_span_ev: f64,
        fitted_scale_to_primary: f64,
    },
}

impl Serialize for RadiometricFeatures {
    fn serialize<SerializerType>(
        &self,
        serializer: SerializerType,
    ) -> Result<SerializerType::Ok, SerializerType::Error>
    where
        SerializerType: Serializer,
    {
        let mut map = serializer.serialize_map(None)?;
        map.serialize_entry("valid", &self.is_valid())?;
        match self {
            Self::Invalid {
                reason,
                sample_pixels,
                minimum_sample_pixels,
                analysis_size,
                populated_tiles,
                minimum_populated_tiles,
            } => {
                map.serialize_entry("reason", reason)?;
                map.serialize_entry("sample_pixels", sample_pixels)?;
                if let Some(value) = minimum_sample_pixels {
                    map.serialize_entry("minimum_sample_pixels", value)?;
                }
                map.serialize_entry("analysis_size", analysis_size)?;
                if let Some(value) = populated_tiles {
                    map.serialize_entry("populated_tiles", value)?;
                }
                if let Some(value) = minimum_populated_tiles {
                    map.serialize_entry("minimum_populated_tiles", value)?;
                }
            }
            Self::Valid {
                sample_pixels,
                analysis_size,
                median_ev_error_after_tag_normalization,
                central_80_percent_span_ev,
                median_absolute_deviation_ev,
                fraction_within_0_35_ev,
                populated_tiles,
                minimum_tile_fraction_within_0_35_ev,
                maximum_tile_central_80_percent_span_ev,
                fitted_scale_to_primary,
            } => {
                map.serialize_entry("sample_pixels", sample_pixels)?;
                map.serialize_entry("analysis_size", analysis_size)?;
                map.serialize_entry(
                    "median_ev_error_after_tag_normalization",
                    median_ev_error_after_tag_normalization,
                )?;
                map.serialize_entry("central_80_percent_span_ev", central_80_percent_span_ev)?;
                map.serialize_entry("median_absolute_deviation_ev", median_absolute_deviation_ev)?;
                map.serialize_entry("fraction_within_0_35_ev", fraction_within_0_35_ev)?;
                map.serialize_entry("populated_tiles", populated_tiles)?;
                map.serialize_entry(
                    "minimum_tile_fraction_within_0_35_ev",
                    minimum_tile_fraction_within_0_35_ev,
                )?;
                map.serialize_entry(
                    "maximum_tile_central_80_percent_span_ev",
                    maximum_tile_central_80_percent_span_ev,
                )?;
                map.serialize_entry("fitted_scale_to_primary", fitted_scale_to_primary)?;
            }
        }
        map.end()
    }
}

impl RadiometricFeatures {
    pub const fn is_valid(&self) -> bool {
        matches!(self, Self::Valid { .. })
    }

    pub fn fitted_scale(&self) -> Option<f64> {
        match self {
            Self::Valid {
                fitted_scale_to_primary,
                ..
            } => Some(*fitted_scale_to_primary),
            Self::Invalid { .. } => None,
        }
    }
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct AuxiliaryAnalysis {
    pub frame_index: u32,
    pub exposure_ev: f64,
    pub tag_scale_to_primary: f64,
    pub fitted_scale_to_primary: f64,
    pub registration: RegistrationMetrics,
    pub radiometric: RadiometricFeatures,
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
pub struct GateChecks {
    pub radiometric_samples: bool,
    pub phase_response: bool,
    pub ecc_correlation: bool,
    pub gradient_rmse: bool,
    pub radiometric_span: bool,
    pub radiometric_consistent_fraction: bool,
    pub radiometric_median: bool,
    pub tile_radiometric_consistent_fraction: bool,
    pub tile_radiometric_span: bool,
    pub registration_translation: bool,
    pub affine_linear_part: bool,
}

impl GateChecks {
    pub const fn all(self) -> bool {
        self.radiometric_samples
            && self.phase_response
            && self.ecc_correlation
            && self.gradient_rmse
            && self.radiometric_span
            && self.radiometric_consistent_fraction
            && self.radiometric_median
            && self.tile_radiometric_consistent_fraction
            && self.tile_radiometric_span
            && self.registration_translation
            && self.affine_linear_part
    }
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq)]
pub struct GateObserved {
    pub minimum_phase_response: f64,
    pub minimum_ecc_correlation: Option<f64>,
    pub maximum_gradient_rmse_after: f64,
    pub maximum_central_80_percent_span_ev: Option<f64>,
    pub minimum_fraction_within_0_35_ev: Option<f64>,
    pub maximum_absolute_median_ev_error: Option<f64>,
    pub minimum_tile_fraction_within_0_35_ev: Option<f64>,
    pub maximum_tile_central_80_percent_span_ev: Option<f64>,
    pub maximum_registration_translation_fraction: f64,
    pub maximum_affine_linear_deviation: f64,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct MrawFusionAnalysis {
    pub requested: bool,
    pub fusion_enabled: bool,
    pub checks: GateChecks,
    pub observed: GateObserved,
    pub auxiliaries: [AuxiliaryAnalysis; 2],
    pub fitted_scales_to_primary: [f64; 3],
    pub fallback: Option<String>,
    pub memory: HdrMemoryReport,
}

#[derive(Debug, Clone, Copy, Default, Serialize, PartialEq, Eq)]
pub struct HdrMemoryReport {
    pub frame_cache_bytes: u64,
    pub peak_rgb_tile_bytes: usize,
    pub peak_signal_selection_bytes: usize,
    pub peak_small_analysis_bytes: usize,
    pub peak_warp_stripe_bytes: usize,
    pub full_anonymous_float_frames: u8,
}
