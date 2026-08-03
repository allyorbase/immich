//! Rewindable staged sources over one bounded native LibRaw decode.

use fast_image_resize::images::{TypedImage, TypedImageRef};
use fast_image_resize::pixels::{F32x3, InnerPixel};
use fast_image_resize::{FilterType, ResizeAlg, ResizeOptions, Resizer};

use crate::highlight::{HighlightError, HighlightOptions, HighlightPlan};
use crate::lens::{LensCorrectionPlan, LensError};
use crate::pipeline::{CacheRowSource, PipelineIoError};
use crate::raw::{DecodedRaw, RawDecodeError};
use crate::white_balance::{
    apply_forward_matrix_correction_in_place, identity_correction, WhiteBalanceError,
    WhiteBalanceMatrix,
};

pub const DEFAULT_LIBRAW_CAMERA_RAW_EXPOSURE_CALIBRATION_EV: f64 = -0.193;

#[derive(Debug)]
pub enum SourceError {
    Raw(RawDecodeError),
    WhiteBalance(WhiteBalanceError),
    Highlight(HighlightError),
    Lens(LensError),
    Pipeline(PipelineIoError),
    Resize(String),
    InvalidDecode(String),
}

impl std::fmt::Display for SourceError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Raw(error) => error.fmt(formatter),
            Self::WhiteBalance(error) => error.fmt(formatter),
            Self::Highlight(error) => error.fmt(formatter),
            Self::Lens(error) => error.fmt(formatter),
            Self::Pipeline(error) => error.fmt(formatter),
            Self::Resize(message) => formatter.write_str(message),
            Self::InvalidDecode(message) => formatter.write_str(message),
        }
    }
}

impl std::error::Error for SourceError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Raw(error) => Some(error),
            Self::WhiteBalance(error) => Some(error),
            Self::Highlight(error) => Some(error),
            Self::Lens(error) => Some(error),
            Self::Pipeline(error) => Some(error),
            Self::Resize(_) | Self::InvalidDecode(_) => None,
        }
    }
}

impl From<RawDecodeError> for SourceError {
    fn from(error: RawDecodeError) -> Self {
        Self::Raw(error)
    }
}

impl From<WhiteBalanceError> for SourceError {
    fn from(error: WhiteBalanceError) -> Self {
        Self::WhiteBalance(error)
    }
}

impl From<HighlightError> for SourceError {
    fn from(error: HighlightError) -> Self {
        Self::Highlight(error)
    }
}

impl From<LensError> for SourceError {
    fn from(error: LensError) -> Self {
        Self::Lens(error)
    }
}

impl From<PipelineIoError> for SourceError {
    fn from(error: PipelineIoError) -> Self {
        Self::Pipeline(error)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LinearScaleReport {
    pub source_dimensions: [u32; 2],
    pub destination_dimensions: [u32; 2],
    pub resampled: bool,
    pub decoded_rgb16_bytes: usize,
    pub transient_source_f32_bytes: usize,
    pub retained_destination_f32_bytes: usize,
    pub resizer_internal_bytes: usize,
    pub peak_owned_bytes_upper_bound: usize,
}

/// Normalized linear-ProPhoto rows after Fuji lens correction and optional
/// render scaling, but before WB matrix correction, calibrated exposure,
/// highlight reconstruction, M-RAW fusion, noise reduction, or develop.
///
/// This is the exact source boundary consumed independently by each M-RAW
/// frame. A scale equal to the LibRaw decode size remains a zero-copy row path.
pub struct PreparedRawSource<'lens> {
    decoded: DecodedRaw,
    uint16_scale: f32,
    lens_plan: Option<LensCorrectionPlan<'lens>>,
    dimensions: [u32; 2],
    scaled_pixels: Option<Vec<F32x3>>,
    scale_report: LinearScaleReport,
}

impl std::fmt::Debug for PreparedRawSource<'_> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PreparedRawSource")
            .field("width", &self.decoded.width)
            .field("height", &self.decoded.height)
            .field("uint16_scale", &self.uint16_scale)
            .field("lens_plan", &self.lens_plan)
            .field("dimensions", &self.dimensions)
            .field("scale_report", &self.scale_report)
            .finish_non_exhaustive()
    }
}

impl<'lens> PreparedRawSource<'lens> {
    pub fn new(
        decoded: DecodedRaw,
        lens_plan: Option<LensCorrectionPlan<'lens>>,
        dimensions: [u32; 2],
    ) -> Result<Self, SourceError> {
        validate_decoded(&decoded)?;
        let source_dimensions = [decoded.width, decoded.height];
        validate_scale_dimensions(source_dimensions, dimensions)?;
        let scale = decoded.metadata.headroom.uint16_to_linear_scale;
        if !scale.is_finite() || scale <= 0.0 {
            return Err(SourceError::InvalidDecode(
                "decoded RGB16 normalization scale must be positive and finite".to_owned(),
            ));
        }
        if let Some(plan) = &lens_plan {
            if plan.dimensions() != [decoded.width, decoded.height] {
                return Err(SourceError::InvalidDecode(format!(
                    "lens plan dimensions {:?} differ from decoded dimensions {}x{}",
                    plan.dimensions(),
                    decoded.width,
                    decoded.height
                )));
            }
        }
        let decoded_rgb16_bytes = decoded
            .pixels
            .capacity()
            .checked_mul(std::mem::size_of::<u16>())
            .ok_or_else(|| SourceError::Resize("decoded byte count overflows".to_owned()))?;
        let (
            scaled_pixels,
            transient_source_f32_bytes,
            retained_destination_f32_bytes,
            resizer_internal_bytes,
        ) = if dimensions == source_dimensions {
            (None, 0, 0, 0)
        } else {
            let (pixels, source_bytes, destination_bytes, internal_bytes) =
                resize_prepared_linear(&decoded, lens_plan.as_ref(), scale as f32, dimensions)?;
            (
                Some(pixels),
                source_bytes,
                destination_bytes,
                internal_bytes,
            )
        };
        let peak_owned_bytes_upper_bound = decoded_rgb16_bytes
            .checked_add(transient_source_f32_bytes)
            .and_then(|value| value.checked_add(retained_destination_f32_bytes))
            .and_then(|value| value.checked_add(resizer_internal_bytes))
            .ok_or_else(|| SourceError::Resize("scale memory bound overflows".to_owned()))?;
        Ok(Self {
            decoded,
            uint16_scale: scale as f32,
            lens_plan,
            dimensions,
            scaled_pixels,
            scale_report: LinearScaleReport {
                source_dimensions,
                destination_dimensions: dimensions,
                resampled: dimensions != source_dimensions,
                decoded_rgb16_bytes,
                transient_source_f32_bytes,
                retained_destination_f32_bytes,
                resizer_internal_bytes,
                peak_owned_bytes_upper_bound,
            },
        })
    }

    pub fn decoded(&self) -> &DecodedRaw {
        &self.decoded
    }

    pub const fn scale_report(&self) -> LinearScaleReport {
        self.scale_report
    }
}

impl CacheRowSource for PreparedRawSource<'_> {
    fn dimensions(&self) -> [u32; 2] {
        self.dimensions
    }

    fn read_rows(
        &mut self,
        first_row: u32,
        row_count: u32,
        destination: &mut Vec<f32>,
    ) -> Result<(), PipelineIoError> {
        validate_row_range(self.dimensions, first_row, row_count)
            .map_err(|error| PipelineIoError::new(error.to_string()))?;
        let row_samples = (self.dimensions[0] as usize)
            .checked_mul(3)
            .ok_or_else(|| PipelineIoError::new("prepared linear row size overflows"))?;
        let first_sample = (first_row as usize)
            .checked_mul(row_samples)
            .ok_or_else(|| PipelineIoError::new("prepared row offset overflows"))?;
        let sample_count = (row_count as usize)
            .checked_mul(row_samples)
            .ok_or_else(|| PipelineIoError::new("prepared tile size overflows"))?;
        let sample_end = first_sample
            .checked_add(sample_count)
            .ok_or_else(|| PipelineIoError::new("prepared tile end overflows"))?;
        destination.resize(sample_count, 0.0);
        if let Some(pixels) = &self.scaled_pixels {
            let source = F32x3::components(pixels)
                .get(first_sample..sample_end)
                .ok_or_else(|| PipelineIoError::new("scaled tile lies outside RGBF32"))?;
            destination.copy_from_slice(source);
        } else {
            fill_prepared_rows(
                &self.decoded,
                self.lens_plan.as_ref(),
                self.uint16_scale,
                first_row,
                row_count,
                destination,
            )
            .map_err(|error| PipelineIoError::new(error.to_string()))?;
        }
        Ok(())
    }
}

/// Apply the post-scale, post-fusion linear stages to any rewindable source.
pub struct DevelopedLinearSource<Source> {
    source: Source,
    pre_dcp_exposure_factor: f32,
    white_balance_correction: WhiteBalanceMatrix,
    white_balance_is_identity: bool,
    highlight_plan: HighlightPlan,
}

impl<Source: std::fmt::Debug> std::fmt::Debug for DevelopedLinearSource<Source> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("DevelopedLinearSource")
            .field("source", &self.source)
            .field("pre_dcp_exposure_factor", &self.pre_dcp_exposure_factor)
            .field("highlight_plan", &self.highlight_plan)
            .finish_non_exhaustive()
    }
}

impl<Source: CacheRowSource> DevelopedLinearSource<Source> {
    pub fn from_source(
        source: Source,
        raw_exposure_correction_ev: f64,
        white_balance_correction: Option<WhiteBalanceMatrix>,
        highlight_options: HighlightOptions,
        analysis_tile_rows: u32,
    ) -> Result<Self, SourceError> {
        if analysis_tile_rows == 0 {
            return Err(SourceError::InvalidDecode(
                "highlight analysis tile rows must be nonzero".to_owned(),
            ));
        }
        if !raw_exposure_correction_ev.is_finite() {
            return Err(SourceError::InvalidDecode(
                "RAF exposure correction must be finite".to_owned(),
            ));
        }
        let total_exposure_ev =
            raw_exposure_correction_ev + DEFAULT_LIBRAW_CAMERA_RAW_EXPOSURE_CALIBRATION_EV;
        let pre_dcp_exposure_factor = 2.0_f64.powf(total_exposure_ev) as f32;
        if !pre_dcp_exposure_factor.is_finite() || pre_dcp_exposure_factor <= 0.0 {
            return Err(SourceError::InvalidDecode(
                "pre-DCP exposure factor must be positive and finite".to_owned(),
            ));
        }
        let white_balance_correction = white_balance_correction.unwrap_or_else(identity_correction);
        let white_balance_is_identity = white_balance_correction == identity_correction();
        let mut developed = Self {
            source,
            pre_dcp_exposure_factor,
            white_balance_correction,
            white_balance_is_identity,
            highlight_plan: HighlightPlan::from_counts(0, 1, highlight_options)?,
        };
        let (overrange, total) = developed.measure_overrange(analysis_tile_rows)?;
        developed.highlight_plan = HighlightPlan::from_counts(overrange, total, highlight_options)?;
        Ok(developed)
    }

    pub const fn highlight_plan(&self) -> HighlightPlan {
        self.highlight_plan
    }

    pub fn source(&self) -> &Source {
        &self.source
    }

    pub fn into_source(self) -> Source {
        self.source
    }

    fn measure_overrange(&mut self, tile_rows: u32) -> Result<(u64, u64), SourceError> {
        let [width, height] = self.source.dimensions();
        let mut scratch = Vec::new();
        let mut overrange = 0_u64;
        let mut first_row = 0_u32;
        while first_row < height {
            let rows = tile_rows.min(height - first_row);
            self.convert_rows(first_row, rows, &mut scratch, false)?;
            overrange += scratch
                .chunks_exact(3)
                .filter(|pixel| pixel.iter().any(|value| *value > 1.0))
                .count() as u64;
            first_row += rows;
        }
        Ok((overrange, u64::from(width) * u64::from(height)))
    }

    fn convert_rows(
        &mut self,
        first_row: u32,
        row_count: u32,
        destination: &mut Vec<f32>,
        apply_highlight: bool,
    ) -> Result<(), SourceError> {
        self.source.read_rows(first_row, row_count, destination)?;
        if !self.white_balance_is_identity {
            apply_forward_matrix_correction_in_place(destination, self.white_balance_correction)?;
        }
        if self.pre_dcp_exposure_factor != 1.0 {
            for value in destination.iter_mut() {
                *value *= self.pre_dcp_exposure_factor;
            }
        }
        if apply_highlight {
            self.highlight_plan.apply_in_place(destination)?;
        }
        Ok(())
    }
}

impl<Source: CacheRowSource> CacheRowSource for DevelopedLinearSource<Source> {
    fn dimensions(&self) -> [u32; 2] {
        self.source.dimensions()
    }

    fn read_rows(
        &mut self,
        first_row: u32,
        row_count: u32,
        destination: &mut Vec<f32>,
    ) -> Result<(), PipelineIoError> {
        self.convert_rows(first_row, row_count, destination, true)
            .map_err(|error| PipelineIoError::new(error.to_string()))
    }
}

pub type DecodedRawSource<'lens> = DevelopedLinearSource<PreparedRawSource<'lens>>;

impl<'lens> DevelopedLinearSource<PreparedRawSource<'lens>> {
    pub fn new(
        decoded: DecodedRaw,
        raw_exposure_correction_ev: f64,
        white_balance_correction: Option<WhiteBalanceMatrix>,
        highlight_options: HighlightOptions,
        analysis_tile_rows: u32,
    ) -> Result<Self, SourceError> {
        Self::new_with_lens(
            decoded,
            raw_exposure_correction_ev,
            white_balance_correction,
            highlight_options,
            analysis_tile_rows,
            None,
        )
    }

    pub fn new_with_lens(
        decoded: DecodedRaw,
        raw_exposure_correction_ev: f64,
        white_balance_correction: Option<WhiteBalanceMatrix>,
        highlight_options: HighlightOptions,
        analysis_tile_rows: u32,
        lens_plan: Option<LensCorrectionPlan<'lens>>,
    ) -> Result<Self, SourceError> {
        let dimensions = [decoded.width, decoded.height];
        Self::new_with_lens_and_dimensions(
            decoded,
            raw_exposure_correction_ev,
            white_balance_correction,
            highlight_options,
            analysis_tile_rows,
            lens_plan,
            dimensions,
        )
    }

    pub fn new_with_lens_and_dimensions(
        decoded: DecodedRaw,
        raw_exposure_correction_ev: f64,
        white_balance_correction: Option<WhiteBalanceMatrix>,
        highlight_options: HighlightOptions,
        analysis_tile_rows: u32,
        lens_plan: Option<LensCorrectionPlan<'lens>>,
        dimensions: [u32; 2],
    ) -> Result<Self, SourceError> {
        let prepared = PreparedRawSource::new(decoded, lens_plan, dimensions)?;
        Self::from_source(
            prepared,
            raw_exposure_correction_ev,
            white_balance_correction,
            highlight_options,
            analysis_tile_rows,
        )
    }

    pub fn decoded(&self) -> &DecodedRaw {
        self.source.decoded()
    }

    pub const fn scale_report(&self) -> LinearScaleReport {
        self.source.scale_report()
    }
}

fn validate_decoded(decoded: &DecodedRaw) -> Result<(), SourceError> {
    if decoded.width == 0 || decoded.height == 0 {
        return Err(SourceError::InvalidDecode(
            "decoded image dimensions must be nonzero".to_owned(),
        ));
    }
    if decoded.expected_sample_count() != Some(decoded.pixels.len()) {
        return Err(SourceError::InvalidDecode(format!(
            "decoded RGB16 buffer has {} samples; expected {:?}",
            decoded.pixels.len(),
            decoded.expected_sample_count()
        )));
    }
    Ok(())
}

fn validate_scale_dimensions(source: [u32; 2], destination: [u32; 2]) -> Result<(), SourceError> {
    if destination.contains(&0) {
        return Err(SourceError::Resize(
            "render-scale dimensions must be nonzero".to_owned(),
        ));
    }
    if destination[0] > source[0] || destination[1] > source[1] {
        return Err(SourceError::Resize(
            "render scale cannot upscale the LibRaw decode".to_owned(),
        ));
    }
    let source_ratio = f64::from(source[0]) / f64::from(source[1]);
    let destination_ratio = f64::from(destination[0]) / f64::from(destination[1]);
    if (source_ratio - destination_ratio).abs() > 1.0e-6 {
        return Err(SourceError::Resize(
            "render-scale dimensions must preserve the decoded aspect ratio".to_owned(),
        ));
    }
    Ok(())
}

fn validate_row_range(
    dimensions: [u32; 2],
    first_row: u32,
    row_count: u32,
) -> Result<(), SourceError> {
    if row_count == 0 || first_row >= dimensions[1] || row_count > dimensions[1] - first_row {
        return Err(SourceError::InvalidDecode(format!(
            "prepared row range [{first_row}, {}) is outside height {}",
            first_row.saturating_add(row_count),
            dimensions[1]
        )));
    }
    Ok(())
}

fn fill_prepared_rows(
    decoded: &DecodedRaw,
    lens_plan: Option<&LensCorrectionPlan<'_>>,
    uint16_scale: f32,
    first_row: u32,
    row_count: u32,
    destination: &mut [f32],
) -> Result<(), SourceError> {
    validate_row_range([decoded.width, decoded.height], first_row, row_count)?;
    let row_samples = (decoded.width as usize)
        .checked_mul(3)
        .ok_or_else(|| SourceError::InvalidDecode("decoded row size overflows".to_owned()))?;
    let sample_count = (row_count as usize)
        .checked_mul(row_samples)
        .ok_or_else(|| SourceError::InvalidDecode("decoded tile size overflows".to_owned()))?;
    if destination.len() != sample_count {
        return Err(SourceError::InvalidDecode(format!(
            "prepared destination has {} samples; expected {sample_count}",
            destination.len()
        )));
    }
    if let Some(plan) = lens_plan {
        for local_row in 0..row_count {
            let destination_start = local_row as usize * row_samples;
            plan.correct_rgb16_row(
                &decoded.pixels,
                uint16_scale,
                first_row + local_row,
                &mut destination[destination_start..destination_start + row_samples],
            )?;
        }
    } else {
        let first_sample = (first_row as usize)
            .checked_mul(row_samples)
            .ok_or_else(|| SourceError::InvalidDecode("decoded row offset overflows".to_owned()))?;
        let sample_end = first_sample
            .checked_add(sample_count)
            .ok_or_else(|| SourceError::InvalidDecode("decoded tile end overflows".to_owned()))?;
        let source = decoded
            .pixels
            .get(first_sample..sample_end)
            .ok_or_else(|| {
                SourceError::InvalidDecode("decoded tile lies outside RGB16".to_owned())
            })?;
        for (value, sample) in destination.iter_mut().zip(source) {
            *value = f32::from(*sample) * uint16_scale;
        }
    }
    Ok(())
}

fn resize_prepared_linear(
    decoded: &DecodedRaw,
    lens_plan: Option<&LensCorrectionPlan<'_>>,
    uint16_scale: f32,
    dimensions: [u32; 2],
) -> Result<(Vec<F32x3>, usize, usize, usize), SourceError> {
    let source_pixel_count = (decoded.width as usize)
        .checked_mul(decoded.height as usize)
        .ok_or_else(|| SourceError::Resize("source float image size overflows".to_owned()))?;
    let mut source_pixels = vec![F32x3::default(); source_pixel_count];
    fill_prepared_rows(
        decoded,
        lens_plan,
        uint16_scale,
        0,
        decoded.height,
        F32x3::components_mut(&mut source_pixels),
    )?;
    let source_image = TypedImageRef::new(decoded.width, decoded.height, &source_pixels)
        .map_err(|_| SourceError::Resize("invalid source float image".to_owned()))?;
    let destination_pixel_count = (dimensions[0] as usize)
        .checked_mul(dimensions[1] as usize)
        .ok_or_else(|| SourceError::Resize("destination float image size overflows".to_owned()))?;
    let mut destination_pixels = vec![F32x3::default(); destination_pixel_count];
    let mut resizer = Resizer::new();
    {
        let mut destination_image =
            TypedImage::from_pixels_slice(dimensions[0], dimensions[1], &mut destination_pixels)
                .map_err(|_| SourceError::Resize("invalid destination float image".to_owned()))?;
        let options = ResizeOptions::new()
            .resize_alg(ResizeAlg::Convolution(FilterType::Lanczos3))
            .use_alpha(false);
        resizer
            .resize_typed(&source_image, &mut destination_image, &options)
            .map_err(|error| SourceError::Resize(error.to_string()))?;
    }
    let source_bytes = source_pixels
        .capacity()
        .checked_mul(std::mem::size_of::<F32x3>())
        .ok_or_else(|| SourceError::Resize("source float byte count overflows".to_owned()))?;
    let destination_bytes = destination_pixels
        .capacity()
        .checked_mul(std::mem::size_of::<F32x3>())
        .ok_or_else(|| SourceError::Resize("destination float byte count overflows".to_owned()))?;
    Ok((
        destination_pixels,
        source_bytes,
        destination_bytes,
        resizer.size_of_internal_buffers(),
    ))
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use crate::pipeline::CacheRowSource;
    use crate::raw::{
        DecodeMetadata, GeometryPlan, HeadroomNormalization, IdentifiedCamera, OutputOrientation,
    };

    use super::*;

    fn decoded(pixels: Vec<u16>) -> DecodedRaw {
        decoded_dimensions(2, 2, pixels)
    }

    fn decoded_dimensions(width: u32, height: u32, pixels: Vec<u16>) -> DecodedRaw {
        DecodedRaw {
            width,
            height,
            pixels,
            metadata: DecodeMetadata {
                source_path: PathBuf::from("fixture.RAF"),
                rawpy_version: "0.21.0".to_owned(),
                libraw_version: [0, 21, 2],
                libraw_version_text: "0.21.2".to_owned(),
                libraw_library: PathBuf::from("libraw.so"),
                libraw_library_sha256: "fixture".to_owned(),
                identified_camera: IdentifiedCamera {
                    make: "FUJIFILM".to_owned(),
                    model: "X-T5".to_owned(),
                    normalized_model: "X-T5".to_owned(),
                },
                camera_white_balance: [1.0; 4],
                applied_white_balance: [1.0; 4],
                geometry: GeometryPlan {
                    source_origin: [0, 0],
                    source_size: [width, height],
                    target_origin: [0, 0],
                    target_size: [width, height],
                    full_mosaic_size: [width, height],
                    xtrans_phase_shift: [0, 0],
                    shifted_xtrans: [[0; 6]; 6],
                    shifted_xtrans_absolute: [[0; 6]; 6],
                },
                orientation: OutputOrientation::Native,
                half_size: false,
                headroom: HeadroomNormalization {
                    enabled: false,
                    libraw_user_saturation: None,
                    black_levels: None,
                    white_level: None,
                    normalization_divisor: 65_535,
                    uint16_to_linear_scale: 1.0 / 65_535.0,
                },
            },
        }
    }

    #[test]
    fn rows_rewind_and_match_numpy_float32_scale_and_exposure() {
        let pixels = vec![
            0, 1, 65_535, 12_345, 32_768, 60_000, 400, 500, 600, 700, 800, 900,
        ];
        let mut source = DecodedRawSource::new(
            decoded(pixels),
            0.193,
            None,
            HighlightOptions {
                requested: false,
                ..HighlightOptions::default()
            },
            1,
        )
        .expect("source");
        let report = source.scale_report();
        assert!(!report.resampled);
        assert_eq!(report.source_dimensions, [2, 2]);
        assert_eq!(report.destination_dimensions, [2, 2]);
        assert_eq!(report.transient_source_f32_bytes, 0);
        assert_eq!(report.retained_destination_f32_bytes, 0);
        let mut first = Vec::new();
        source.read_rows(1, 1, &mut first).expect("second row");
        let mut complete = Vec::new();
        source.read_rows(0, 2, &mut complete).expect("full image");
        assert_eq!(first, complete[6..]);
        let expected_bits = [
            0x0000_0000,
            0x3780_0080,
            0x3f80_0000,
            0x3e40_e4c1,
            0x3f00_0080,
            0x3f6a_60ea,
            0x3bc8_00c8,
            0x3bfa_00fa,
            0x3c16_0096,
            0x3c2f_00af,
            0x3c48_00c8,
            0x3c61_00e1,
        ];
        assert_eq!(
            complete
                .iter()
                .map(|value| value.to_bits())
                .collect::<Vec<_>>(),
            expected_bits
        );
    }

    #[test]
    fn invalid_decode_length_is_rejected() {
        let result = DecodedRawSource::new(
            decoded(vec![0; 11]),
            0.0,
            None,
            HighlightOptions::default(),
            1,
        );
        assert!(matches!(result, Err(SourceError::InvalidDecode(_))));
    }

    #[test]
    fn scale_is_prepared_before_exposure_highlight_and_develop_consumers() {
        let mut raw = decoded_dimensions(4, 4, vec![65_535; 4 * 4 * 3]);
        raw.metadata.headroom.uint16_to_linear_scale = 1.0 / 32_767.0;
        let mut prepared =
            PreparedRawSource::new(raw, None, [2, 2]).expect("scaled prepared source");
        assert_eq!(prepared.dimensions(), [2, 2]);
        let report = prepared.scale_report();
        assert!(report.resampled);
        assert_eq!(report.source_dimensions, [4, 4]);
        assert_eq!(report.destination_dimensions, [2, 2]);
        assert_eq!(report.transient_source_f32_bytes, 4 * 4 * 3 * 4);
        assert_eq!(report.retained_destination_f32_bytes, 2 * 2 * 3 * 4);

        let mut pre_highlight = Vec::new();
        prepared
            .read_rows(0, 2, &mut pre_highlight)
            .expect("pre-highlight rows");
        assert!(pre_highlight.iter().all(|value| *value > 1.0));

        let mut developed = DevelopedLinearSource::from_source(
            prepared,
            0.193,
            None,
            HighlightOptions::default(),
            1,
        )
        .expect("post-scale developed source");
        assert!(developed.highlight_plan().enabled);
        let mut final_rows = Vec::new();
        developed
            .read_rows(0, 2, &mut final_rows)
            .expect("developed rows");
        assert!(final_rows.iter().all(|value| (0.0..=1.0).contains(value)));
    }
}
