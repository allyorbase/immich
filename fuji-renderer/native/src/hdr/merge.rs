use crate::pipeline::{CacheRowSource, PipelineIoError};

use super::radiometry::PROPHOTO_LUMINANCE;
use super::types::{HdrCancellation, HdrError, HdrResult};

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum FusionMode {
    /// The conservative scene gate failed. Return the primary source exactly
    /// and do not read either auxiliary cache.
    PrimaryFallback,
    /// Merge primary, registered dark, and registered bright rows using the
    /// fitted exposure scales measured by the static-scene analysis.
    RegisteredMerge { fitted_scales_to_primary: [f64; 3] },
}

/// A rewindable, bounded-memory row source for the Python-equivalent M-RAW
/// radiance merge.
///
/// The caller-provided destination is the primary tile. Only two additional
/// auxiliary tiles are retained, so peak anonymous RGB storage is exactly
/// three tiles rather than three full-resolution float images.
#[derive(Debug)]
pub struct MrawFusionRowSource<Primary, Dark, Bright, Cancellation> {
    primary: Primary,
    dark: Dark,
    bright: Bright,
    cancellation: Cancellation,
    dimensions: [u32; 2],
    mode: FusionMode,
    dark_rows: Vec<f32>,
    bright_rows: Vec<f32>,
    peak_rgb_tile_bytes: usize,
}

impl<Primary, Dark, Bright, Cancellation> MrawFusionRowSource<Primary, Dark, Bright, Cancellation>
where
    Primary: CacheRowSource,
    Dark: CacheRowSource,
    Bright: CacheRowSource,
    Cancellation: HdrCancellation + Send,
{
    pub fn new(
        primary: Primary,
        dark: Dark,
        bright: Bright,
        mode: FusionMode,
        cancellation: Cancellation,
    ) -> HdrResult<Self> {
        let dimensions = primary.dimensions();
        if dimensions.contains(&0)
            || dark.dimensions() != dimensions
            || bright.dimensions() != dimensions
        {
            return Err(HdrError::InvalidInput(
                "M-RAW merge sources must have identical nonzero dimensions".to_owned(),
            ));
        }
        if let FusionMode::RegisteredMerge {
            fitted_scales_to_primary,
        } = mode
        {
            if fitted_scales_to_primary[0] != 1.0
                || fitted_scales_to_primary
                    .iter()
                    .any(|scale| !scale.is_finite() || *scale <= 0.0)
            {
                return Err(HdrError::InvalidInput(
                    "M-RAW fitted scales must be [1, positive dark, positive bright]".to_owned(),
                ));
            }
        }
        Ok(Self {
            primary,
            dark,
            bright,
            cancellation,
            dimensions,
            mode,
            dark_rows: Vec::new(),
            bright_rows: Vec::new(),
            peak_rgb_tile_bytes: 0,
        })
    }

    pub const fn mode(&self) -> FusionMode {
        self.mode
    }

    pub const fn peak_rgb_tile_bytes(&self) -> usize {
        self.peak_rgb_tile_bytes
    }

    pub fn into_sources(self) -> (Primary, Dark, Bright) {
        (self.primary, self.dark, self.bright)
    }
}

impl<Primary, Dark, Bright, Cancellation> CacheRowSource
    for MrawFusionRowSource<Primary, Dark, Bright, Cancellation>
where
    Primary: CacheRowSource,
    Dark: CacheRowSource,
    Bright: CacheRowSource,
    Cancellation: HdrCancellation + Send,
{
    fn dimensions(&self) -> [u32; 2] {
        self.dimensions
    }

    fn read_rows(
        &mut self,
        first_row: u32,
        row_count: u32,
        destination: &mut Vec<f32>,
    ) -> Result<(), PipelineIoError> {
        if self.cancellation.is_cancelled() {
            return Err(PipelineIoError::new(HdrError::Cancelled.to_string()));
        }
        self.primary.read_rows(first_row, row_count, destination)?;
        let FusionMode::RegisteredMerge {
            fitted_scales_to_primary,
        } = self.mode
        else {
            return Ok(());
        };
        self.dark
            .read_rows(first_row, row_count, &mut self.dark_rows)?;
        if self.cancellation.is_cancelled() {
            return Err(PipelineIoError::new(HdrError::Cancelled.to_string()));
        }
        self.bright
            .read_rows(first_row, row_count, &mut self.bright_rows)?;
        if destination.len() != self.dark_rows.len()
            || destination.len() != self.bright_rows.len()
            || destination.len() % 3 != 0
        {
            return Err(PipelineIoError::new(
                "M-RAW row sources returned inconsistent RGB tile lengths",
            ));
        }
        self.peak_rgb_tile_bytes = self.peak_rgb_tile_bytes.max(
            destination
                .len()
                .checked_mul(3)
                .and_then(|samples| samples.checked_mul(std::mem::size_of::<f32>()))
                .ok_or_else(|| PipelineIoError::new("M-RAW RGB tile size overflows"))?,
        );
        merge_rows(
            destination,
            &self.dark_rows,
            &self.bright_rows,
            fitted_scales_to_primary,
        );
        Ok(())
    }

    fn cached_statistics(&self) -> Option<crate::develop::Pv2012ImageStatistics> {
        match self.mode {
            FusionMode::PrimaryFallback => self.primary.cached_statistics(),
            FusionMode::RegisteredMerge { .. } => None,
        }
    }
}

pub(super) fn merge_rows(primary: &mut [f32], dark: &[f32], bright: &[f32], scales: [f64; 3]) {
    let scale_dark = scales[1] as f32;
    let scale_bright = scales[2] as f32;
    for ((primary_pixel, dark_pixel), bright_pixel) in primary
        .chunks_exact_mut(3)
        .zip(dark.chunks_exact(3))
        .zip(bright.chunks_exact(3))
    {
        let weights = [
            bracket_weight(luminance(primary_pixel)),
            bracket_weight(luminance(dark_pixel)),
            bracket_weight(luminance(bright_pixel)),
        ];
        let denominator = weights[0] + weights[1] + weights[2];
        if denominator <= 1.0e-8 {
            continue;
        }
        for channel in 0..3 {
            let normalized_dark = dark_pixel[channel] * scale_dark;
            let normalized_bright = bright_pixel[channel] * scale_bright;
            let numerator = f64::from(primary_pixel[channel]) * weights[0]
                + f64::from(normalized_dark) * weights[1]
                + f64::from(normalized_bright) * weights[2];
            primary_pixel[channel] = (numerator / denominator) as f32;
        }
    }
}

fn luminance(pixel: &[f32]) -> f64 {
    f64::from(pixel[0]) * PROPHOTO_LUMINANCE[0]
        + f64::from(pixel[1]) * PROPHOTO_LUMINANCE[1]
        + f64::from(pixel[2]) * PROPHOTO_LUMINANCE[2]
}

fn bracket_weight(luminance: f64) -> f64 {
    let safe = luminance.clamp(0.0, 1.0);
    let standardized = (safe - 0.38) / 0.24;
    (-0.5 * standardized.powi(2)).exp()
        * smoothstep(safe, 0.002, 0.03)
        * (1.0 - smoothstep(safe, 0.82, 0.995))
}

fn smoothstep(value: f64, low: f64, high: f64) -> f64 {
    let position = ((value - low) / (high - low)).clamp(0.0, 1.0);
    position * position * (3.0 - 2.0 * position)
}
