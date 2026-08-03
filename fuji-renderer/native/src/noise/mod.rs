//! Lightroom-default color-noise approximation used by the Python renderer.
//!
//! The production operation is deliberately preserved rather than replaced
//! with a superficially similar filter: linear ProPhoto is quantized to
//! encoded sRGB/BGR8, OpenCV color NLM is invoked with `(0, strength, 7, 21)`,
//! and the result is converted back to linear ProPhoto.  Processing uses
//! full-width strips with the complete 13-row NLM dependency halo, so owned
//! Rust scratch is bounded independently of image height.

mod cache;
mod ffi;
pub mod iso;

use std::fmt;
use std::io;
use std::path::{Path, PathBuf};

use thiserror::Error;

use crate::pipeline::CacheRowSource;

use cache::ColorNoiseCacheWriter;
pub use cache::{ColorNoiseCache, ColorNoiseCacheInfo};
use ffi::OpenCvBridge;

const CHANNELS: usize = 3;
const TEMPLATE_WINDOW_SIZE: usize = 7;
const SEARCH_WINDOW_SIZE: usize = 21;
const NLM_DEPENDENCY_HALO_ROWS: usize = TEMPLATE_WINDOW_SIZE / 2 + SEARCH_WINDOW_SIZE / 2;
// Full-width X-Trans frames are wide enough that very small strips spend a
// material fraction of the render repeatedly constructing OpenCV's NLM state
// and recomputing the 13-row dependency halo. 1024 output rows keeps the
// operation bounded (roughly 100 MiB of authored strip buffers at 5152 px),
// while reducing a 7728-row portrait render from 61 bridge calls to eight.
// The complete halo makes strip size output-invariant.
const DEFAULT_OUTPUT_STRIP_ROWS: usize = 1024;
const MAX_OUTPUT_STRIP_ROWS: usize = 1024;

// These are the float64 NumPy matrices calculated by pipeline.py from its
// normalized D50 ProPhoto and sRGB primary matrices. Keeping the resolved
// constants here avoids recomputing/inverting a matrix per strip.
const LINEAR_PROPHOTO_TO_LINEAR_SRGB: [[f64; 3]; 3] = [
    [
        2.034_289_455_890_549_5,
        -0.727_308_148_688_450_7,
        -0.306_981_307_202_098_65,
    ],
    [
        -0.228_924_753_291_997_02,
        1.231_716_583_507_363_3,
        -0.002_791_830_215_366_5,
    ],
    [
        -0.008_469_443_904_531_19,
        -0.153_326_000_548_656_42,
        1.161_795_444_453_187_7,
    ],
];

const LINEAR_SRGB_TO_LINEAR_PROPHOTO: [[f64; 3]; 3] = [
    [
        0.529_299_315_042_263_5,
        0.330_050_760_653_758_5,
        0.140_649_924_303_978_02,
    ],
    [
        0.098_412_856_614_050_53,
        0.873_484_495_942_133_6,
        0.028_102_647_443_815_92,
    ],
    [
        0.016_846_442_855_411_46,
        0.117_682_705_126_651_31,
        0.865_470_852_017_937_2,
    ],
];

pub type NoiseResult<T> = Result<T, NoiseError>;

#[derive(Debug, Error)]
pub enum NoiseError {
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error("color-noise image dimensions must both be non-zero")]
    EmptyImage,
    #[error("color-noise image dimensions or allocation size overflow")]
    ImageTooLarge,
    #[error("invalid RGB buffer length: expected {expected}, got {actual}")]
    InvalidRgbBufferLength { expected: usize, actual: usize },
    #[error(
        "invalid OpenCV bridge buffers: expected {expected}, source {source_length}, destination {destination_length}"
    )]
    InvalidBufferLength {
        expected: usize,
        source_length: usize,
        destination_length: usize,
    },
    #[error("invalid color-noise configuration: {0}")]
    InvalidConfiguration(String),
    #[error("invalid color-noise cache: {0}")]
    InvalidCache(String),
    #[error("color-noise row source failed: {0}")]
    Source(String),
    #[error("OpenCV bridge installation is invalid: {0}")]
    BridgeInstallation(String),
    #[error("OpenCV color NLM failed with status {status}: {message}")]
    OpenCv { status: i32, message: String },
    #[error("color-noise reduction was cancelled or superseded")]
    Cancelled,
}

pub trait NoiseCancellation: Sync {
    fn is_cancelled(&self) -> bool;
}

impl<Callback> NoiseCancellation for Callback
where
    Callback: Fn() -> bool + Sync,
{
    fn is_cancelled(&self) -> bool {
        self()
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct NeverCancel;

impl NoiseCancellation for NeverCancel {
    fn is_cancelled(&self) -> bool {
        false
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ColorNoiseOptions {
    output_strip_rows: usize,
}

impl ColorNoiseOptions {
    pub fn new(output_strip_rows: usize) -> NoiseResult<Self> {
        if !(NLM_DEPENDENCY_HALO_ROWS..=MAX_OUTPUT_STRIP_ROWS).contains(&output_strip_rows) {
            return Err(NoiseError::InvalidConfiguration(format!(
                "output strip rows must be between {NLM_DEPENDENCY_HALO_ROWS} and {MAX_OUTPUT_STRIP_ROWS}"
            )));
        }
        Ok(Self { output_strip_rows })
    }

    pub const fn output_strip_rows(self) -> usize {
        self.output_strip_rows
    }
}

impl Default for ColorNoiseOptions {
    fn default() -> Self {
        Self {
            output_strip_rows: DEFAULT_OUTPUT_STRIP_ROWS,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ColorNoiseReductionReport {
    pub enabled: bool,
    pub camera_iso_speed: Option<u32>,
    pub chroma_strength: f32,
    pub luminance_strength: f32,
    pub template_window_size: u32,
    pub search_window_size: u32,
    pub dependency_halo_rows: u32,
    pub output_strip_rows: u32,
    pub processed_strips: u32,
    pub opencv_thread_count: u32,
    pub peak_authored_scratch_bytes_upper_bound: usize,
    pub backend_internal_scratch_included: bool,
    pub opencv_version: String,
    pub bridge_path: PathBuf,
    pub bridge_sha256: String,
}

#[derive(Debug)]
pub struct DurableColorNoiseOutput {
    pub cache: ColorNoiseCache,
    pub report: ColorNoiseReductionReport,
    pub storage_bytes: u64,
}

/// Hash-pinned dynamic access to the small authored C++ OpenCV bridge.
pub struct OpenCvColorNoiseReducer {
    bridge: OpenCvBridge,
}

impl fmt::Debug for OpenCvColorNoiseReducer {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("OpenCvColorNoiseReducer")
            .field("bridge_path", &self.bridge.path())
            .field("bridge_sha256", &self.bridge.sha256())
            .field("opencv_version", &self.bridge.opencv_version())
            .field("opencv_thread_count", &self.bridge.thread_count())
            .finish()
    }
}

impl OpenCvColorNoiseReducer {
    /// Load only an operator-built bridge with an explicitly configured hash
    /// and OpenCV version. This never searches for or executes arbitrary code.
    pub fn load(
        bridge_path: &Path,
        expected_sha256: &str,
        expected_opencv_version: &str,
    ) -> NoiseResult<Self> {
        Ok(Self {
            bridge: OpenCvBridge::load(bridge_path, expected_sha256, expected_opencv_version)?,
        })
    }

    /// Apply the same ISO-dependent default stage as the Python renderer.
    ///
    /// Cancellation is checked before work, around every converted row, and
    /// between OpenCV calls. OpenCV cannot be interrupted during one strip;
    /// reducing `output_strip_rows` bounds that latency. A cancelled call may
    /// have already modified completed leading rows, so callers should discard
    /// the transient frame just as they discard a superseded render.
    pub fn apply_default_in_place<Cancellation: NoiseCancellation>(
        &self,
        linear_prophoto: &mut [f32],
        width: u32,
        height: u32,
        camera_iso_speed: Option<u32>,
        options: ColorNoiseOptions,
        cancellation: &Cancellation,
    ) -> NoiseResult<ColorNoiseReductionReport> {
        let dimensions = ImageDimensions::new(width, height, linear_prophoto.len())?;
        let strength = default_chroma_denoise_strength(camera_iso_speed);
        let processing = if strength == 0.0 {
            if cancellation.is_cancelled() {
                return Err(NoiseError::Cancelled);
            }
            ProcessingReport::default()
        } else {
            apply_with_backend(
                &self.bridge,
                linear_prophoto,
                dimensions,
                strength,
                options,
                cancellation,
            )?
        };
        Ok(self.report(camera_iso_speed, strength, options, processing))
    }

    /// Stream a rewindable source through color NLM into a durable f32 cache.
    ///
    /// This is the production API for full-resolution files: at no point does
    /// it materialize the complete `width * height * 3` f32 frame. The
    /// destination must not already exist; any error or cancellation removes
    /// the incomplete file. The returned cache implements `CacheRowSource` and
    /// can feed the downstream multi-pass profile/tone pipeline directly.
    pub fn persist_default_from_source<Source, Cancellation>(
        &self,
        source: &mut Source,
        destination: &Path,
        camera_iso_speed: Option<u32>,
        options: ColorNoiseOptions,
        cancellation: &Cancellation,
    ) -> NoiseResult<DurableColorNoiseOutput>
    where
        Source: CacheRowSource,
        Cancellation: NoiseCancellation,
    {
        let [width, height] = source.dimensions();
        let dimensions = ImageDimensions::from_dimensions(width, height)?;
        let strength = default_chroma_denoise_strength(camera_iso_speed);
        let mut writer = ColorNoiseCacheWriter::create(
            destination,
            ColorNoiseCacheInfo {
                width,
                height,
                camera_iso_speed,
                chroma_strength: strength,
            },
        )?;
        let processing = persist_with_backend(
            &self.bridge,
            source,
            &mut writer,
            dimensions,
            strength,
            options,
            cancellation,
        )?;
        let cache = writer.finish()?;
        let storage_bytes = cache.storage_bytes()?;
        Ok(DurableColorNoiseOutput {
            cache,
            report: self.report(camera_iso_speed, strength, options, processing),
            storage_bytes,
        })
    }

    fn report(
        &self,
        camera_iso_speed: Option<u32>,
        strength: f32,
        options: ColorNoiseOptions,
        processing: ProcessingReport,
    ) -> ColorNoiseReductionReport {
        ColorNoiseReductionReport {
            enabled: strength > 0.0,
            camera_iso_speed,
            chroma_strength: strength,
            luminance_strength: 0.0,
            template_window_size: TEMPLATE_WINDOW_SIZE as u32,
            search_window_size: SEARCH_WINDOW_SIZE as u32,
            dependency_halo_rows: NLM_DEPENDENCY_HALO_ROWS as u32,
            output_strip_rows: options.output_strip_rows() as u32,
            processed_strips: processing.processed_strips,
            opencv_thread_count: self.bridge.thread_count(),
            peak_authored_scratch_bytes_upper_bound: processing.peak_scratch_bytes,
            // OpenCV's own temporary Lab/NLM allocations are captured by
            // process RSS benchmarks, not by the Rust Vec accounting here.
            backend_internal_scratch_included: false,
            opencv_version: self.bridge.opencv_version().to_owned(),
            bridge_path: self.bridge.path().to_owned(),
            bridge_sha256: self.bridge.sha256().to_owned(),
        }
    }
}

/// Python's exact ISO-to-color-NLM strength categories.
pub const fn default_chroma_denoise_strength(camera_iso_speed: Option<u32>) -> f32 {
    match camera_iso_speed {
        None | Some(0..=200) => 0.0,
        Some(201..=800) => 3.0,
        Some(801..=3200) => 5.0,
        Some(3201..) => 6.0,
    }
}

#[derive(Debug, Clone, Copy)]
struct ImageDimensions {
    width: usize,
    height: usize,
    row_samples: usize,
}

impl ImageDimensions {
    fn new(width: u32, height: u32, actual_samples: usize) -> NoiseResult<Self> {
        let dimensions = Self::from_dimensions(width, height)?;
        let expected = dimensions
            .row_samples
            .checked_mul(dimensions.height)
            .ok_or(NoiseError::ImageTooLarge)?;
        if expected != actual_samples {
            return Err(NoiseError::InvalidRgbBufferLength {
                expected,
                actual: actual_samples,
            });
        }
        Ok(dimensions)
    }

    fn from_dimensions(width: u32, height: u32) -> NoiseResult<Self> {
        if width == 0 || height == 0 {
            return Err(NoiseError::EmptyImage);
        }
        let width = usize::try_from(width).map_err(|_| NoiseError::ImageTooLarge)?;
        let height = usize::try_from(height).map_err(|_| NoiseError::ImageTooLarge)?;
        let row_samples = width
            .checked_mul(CHANNELS)
            .ok_or(NoiseError::ImageTooLarge)?;
        Ok(Self {
            width,
            height,
            row_samples,
        })
    }
}

fn persist_with_backend<Backend, Source, Cancellation>(
    backend: &Backend,
    source: &mut Source,
    writer: &mut ColorNoiseCacheWriter,
    dimensions: ImageDimensions,
    strength: f32,
    options: ColorNoiseOptions,
    cancellation: &Cancellation,
) -> NoiseResult<ProcessingReport>
where
    Backend: ColorNoiseBackend,
    Source: CacheRowSource,
    Cancellation: NoiseCancellation,
{
    if cancellation.is_cancelled() {
        return Err(NoiseError::Cancelled);
    }
    let maximum_source_rows = if strength == 0.0 {
        options.output_strip_rows().min(dimensions.height)
    } else {
        options
            .output_strip_rows()
            .checked_add(NLM_DEPENDENCY_HALO_ROWS * 2)
            .ok_or(NoiseError::ImageTooLarge)?
            .min(dimensions.height)
    };
    let maximum_source_samples = dimensions
        .row_samples
        .checked_mul(maximum_source_rows)
        .ok_or(NoiseError::ImageTooLarge)?;
    let source_float_bytes = maximum_source_samples
        .checked_mul(std::mem::size_of::<f32>())
        .ok_or(NoiseError::ImageTooLarge)?;
    let maximum_bgr_bytes = maximum_source_samples;
    let output_row_bytes = dimensions
        .row_samples
        .checked_mul(std::mem::size_of::<f32>())
        .ok_or(NoiseError::ImageTooLarge)?;
    let peak_scratch_bytes = if strength == 0.0 {
        source_float_bytes
    } else {
        source_float_bytes
            .checked_add(
                maximum_bgr_bytes
                    .checked_mul(2)
                    .ok_or(NoiseError::ImageTooLarge)?,
            )
            .and_then(|bytes| bytes.checked_add(output_row_bytes))
            .ok_or(NoiseError::ImageTooLarge)?
    };
    let mut source_float = Vec::<f32>::with_capacity(maximum_source_samples);
    let mut encoded_bgr = Vec::<u8>::with_capacity(maximum_bgr_bytes);
    let mut filtered_bgr = Vec::<u8>::with_capacity(maximum_bgr_bytes);
    let mut output_row = Vec::<f32>::with_capacity(dimensions.row_samples);
    let mut start_row = 0_usize;
    let mut processed_strips = 0_u32;

    while start_row < dimensions.height {
        if cancellation.is_cancelled() {
            return Err(NoiseError::Cancelled);
        }
        let end_row = start_row
            .saturating_add(options.output_strip_rows())
            .min(dimensions.height);
        if strength == 0.0 {
            read_source_rows(
                source,
                start_row,
                end_row - start_row,
                dimensions.row_samples,
                &mut source_float,
            )?;
            if cancellation.is_cancelled() {
                return Err(NoiseError::Cancelled);
            }
            writer.write_rows(&source_float)?;
        } else {
            let source_start = start_row.saturating_sub(NLM_DEPENDENCY_HALO_ROWS);
            let source_end = end_row
                .saturating_add(NLM_DEPENDENCY_HALO_ROWS)
                .min(dimensions.height);
            let source_rows = source_end - source_start;
            read_source_rows(
                source,
                source_start,
                source_rows,
                dimensions.row_samples,
                &mut source_float,
            )?;
            let source_samples = dimensions
                .row_samples
                .checked_mul(source_rows)
                .ok_or(NoiseError::ImageTooLarge)?;
            encoded_bgr.clear();
            encoded_bgr.resize(source_samples, 0);
            filtered_bgr.clear();
            filtered_bgr.resize(source_samples, 0);
            encode_rows_to_bgr8(
                &source_float,
                &mut encoded_bgr,
                dimensions.row_samples,
                cancellation,
            )?;
            if cancellation.is_cancelled() {
                return Err(NoiseError::Cancelled);
            }
            backend.denoise_bgr8(
                &encoded_bgr,
                &mut filtered_bgr,
                dimensions.width,
                source_rows,
                strength,
            )?;
            if cancellation.is_cancelled() {
                return Err(NoiseError::Cancelled);
            }
            let first_output_row = start_row - source_start;
            for row in 0..end_row - start_row {
                if cancellation.is_cancelled() {
                    return Err(NoiseError::Cancelled);
                }
                let filtered_start = (first_output_row + row)
                    .checked_mul(dimensions.row_samples)
                    .ok_or(NoiseError::ImageTooLarge)?;
                let filtered_end = filtered_start
                    .checked_add(dimensions.row_samples)
                    .ok_or(NoiseError::ImageTooLarge)?;
                output_row.clear();
                output_row.resize(dimensions.row_samples, 0.0);
                decode_bgr8_to_rows(
                    &filtered_bgr[filtered_start..filtered_end],
                    &mut output_row,
                    dimensions.row_samples,
                    cancellation,
                )?;
                writer.write_rows(&output_row)?;
            }
        }
        processed_strips = processed_strips
            .checked_add(1)
            .ok_or(NoiseError::ImageTooLarge)?;
        start_row = end_row;
    }
    Ok(ProcessingReport {
        processed_strips,
        peak_scratch_bytes,
    })
}

fn read_source_rows<Source: CacheRowSource>(
    source: &mut Source,
    first_row: usize,
    row_count: usize,
    row_samples: usize,
    destination: &mut Vec<f32>,
) -> NoiseResult<()> {
    let first_row = u32::try_from(first_row).map_err(|_| NoiseError::ImageTooLarge)?;
    let row_count_u32 = u32::try_from(row_count).map_err(|_| NoiseError::ImageTooLarge)?;
    source
        .read_rows(first_row, row_count_u32, destination)
        .map_err(|error| NoiseError::Source(error.to_string()))?;
    let expected = row_samples
        .checked_mul(row_count)
        .ok_or(NoiseError::ImageTooLarge)?;
    if destination.len() != expected {
        return Err(NoiseError::InvalidRgbBufferLength {
            expected,
            actual: destination.len(),
        });
    }
    Ok(())
}

trait ColorNoiseBackend {
    fn denoise_bgr8(
        &self,
        source: &[u8],
        destination: &mut [u8],
        width: usize,
        height: usize,
        chroma_strength: f32,
    ) -> NoiseResult<()>;
}

impl ColorNoiseBackend for OpenCvBridge {
    fn denoise_bgr8(
        &self,
        source: &[u8],
        destination: &mut [u8],
        width: usize,
        height: usize,
        chroma_strength: f32,
    ) -> NoiseResult<()> {
        self.denoise_bgr8(source, destination, width, height, chroma_strength)
    }
}

#[derive(Debug, Default, Clone, Copy)]
struct ProcessingReport {
    processed_strips: u32,
    peak_scratch_bytes: usize,
}

fn apply_with_backend<Backend, Cancellation>(
    backend: &Backend,
    linear_prophoto: &mut [f32],
    dimensions: ImageDimensions,
    strength: f32,
    options: ColorNoiseOptions,
    cancellation: &Cancellation,
) -> NoiseResult<ProcessingReport>
where
    Backend: ColorNoiseBackend,
    Cancellation: NoiseCancellation,
{
    if cancellation.is_cancelled() {
        return Err(NoiseError::Cancelled);
    }
    let halo_samples = dimensions
        .row_samples
        .checked_mul(NLM_DEPENDENCY_HALO_ROWS)
        .ok_or(NoiseError::ImageTooLarge)?;
    let mut original_prefix = Vec::<f32>::with_capacity(halo_samples);
    let maximum_source_rows = options
        .output_strip_rows()
        .checked_add(NLM_DEPENDENCY_HALO_ROWS * 2)
        .ok_or(NoiseError::ImageTooLarge)?
        .min(dimensions.height);
    let maximum_bgr_bytes = dimensions
        .row_samples
        .checked_mul(maximum_source_rows)
        .ok_or(NoiseError::ImageTooLarge)?;
    let mut encoded_bgr = Vec::<u8>::with_capacity(maximum_bgr_bytes);
    let mut filtered_bgr = Vec::<u8>::with_capacity(maximum_bgr_bytes);
    let carry_bytes = halo_samples
        .checked_mul(std::mem::size_of::<f32>())
        .ok_or(NoiseError::ImageTooLarge)?;
    let peak_scratch_bytes = maximum_bgr_bytes
        .checked_mul(2)
        .and_then(|bytes| bytes.checked_add(carry_bytes))
        .ok_or(NoiseError::ImageTooLarge)?;
    let mut start_row = 0_usize;
    let mut processed_strips = 0_u32;

    while start_row < dimensions.height {
        if cancellation.is_cancelled() {
            return Err(NoiseError::Cancelled);
        }
        let end_row = start_row
            .saturating_add(options.output_strip_rows())
            .min(dimensions.height);
        let source_start = start_row.saturating_sub(NLM_DEPENDENCY_HALO_ROWS);
        let source_end = end_row
            .saturating_add(NLM_DEPENDENCY_HALO_ROWS)
            .min(dimensions.height);
        let prefix_rows = start_row - source_start;
        let source_rows = source_end - source_start;
        let source_bytes = dimensions
            .row_samples
            .checked_mul(source_rows)
            .ok_or(NoiseError::ImageTooLarge)?;
        encoded_bgr.clear();
        encoded_bgr.resize(source_bytes, 0);
        filtered_bgr.clear();
        filtered_bgr.resize(source_bytes, 0);

        if prefix_rows > 0 {
            let expected_prefix_samples = dimensions
                .row_samples
                .checked_mul(prefix_rows)
                .ok_or(NoiseError::ImageTooLarge)?;
            if original_prefix.len() != expected_prefix_samples {
                return Err(NoiseError::InvalidConfiguration(
                    "internal NLM strip prefix is incomplete".to_owned(),
                ));
            }
            encode_rows_to_bgr8(
                &original_prefix,
                &mut encoded_bgr[..expected_prefix_samples],
                dimensions.row_samples,
                cancellation,
            )?;
        }

        let untouched_start = start_row
            .checked_mul(dimensions.row_samples)
            .ok_or(NoiseError::ImageTooLarge)?;
        let untouched_end = source_end
            .checked_mul(dimensions.row_samples)
            .ok_or(NoiseError::ImageTooLarge)?;
        let encoded_offset = prefix_rows
            .checked_mul(dimensions.row_samples)
            .ok_or(NoiseError::ImageTooLarge)?;
        encode_rows_to_bgr8(
            &linear_prophoto[untouched_start..untouched_end],
            &mut encoded_bgr[encoded_offset..],
            dimensions.row_samples,
            cancellation,
        )?;

        // Preserve exactly the source rows the next strip will need before
        // overwriting this strip's output rows.
        original_prefix.clear();
        if end_row < dimensions.height {
            let carry_start = end_row - NLM_DEPENDENCY_HALO_ROWS;
            let carry_start = carry_start
                .checked_mul(dimensions.row_samples)
                .ok_or(NoiseError::ImageTooLarge)?;
            let carry_end = end_row
                .checked_mul(dimensions.row_samples)
                .ok_or(NoiseError::ImageTooLarge)?;
            original_prefix.extend_from_slice(&linear_prophoto[carry_start..carry_end]);
        }

        if cancellation.is_cancelled() {
            return Err(NoiseError::Cancelled);
        }
        backend.denoise_bgr8(
            &encoded_bgr,
            &mut filtered_bgr,
            dimensions.width,
            source_rows,
            strength,
        )?;
        if cancellation.is_cancelled() {
            return Err(NoiseError::Cancelled);
        }

        let filtered_start = prefix_rows
            .checked_mul(dimensions.row_samples)
            .ok_or(NoiseError::ImageTooLarge)?;
        let output_samples = (end_row - start_row)
            .checked_mul(dimensions.row_samples)
            .ok_or(NoiseError::ImageTooLarge)?;
        let output_start = start_row
            .checked_mul(dimensions.row_samples)
            .ok_or(NoiseError::ImageTooLarge)?;
        decode_bgr8_to_rows(
            &filtered_bgr[filtered_start..filtered_start + output_samples],
            &mut linear_prophoto[output_start..output_start + output_samples],
            dimensions.row_samples,
            cancellation,
        )?;
        processed_strips = processed_strips
            .checked_add(1)
            .ok_or(NoiseError::ImageTooLarge)?;
        start_row = end_row;
    }

    Ok(ProcessingReport {
        processed_strips,
        peak_scratch_bytes,
    })
}

fn encode_rows_to_bgr8<Cancellation: NoiseCancellation>(
    linear_prophoto: &[f32],
    destination: &mut [u8],
    row_samples: usize,
    cancellation: &Cancellation,
) -> NoiseResult<()> {
    if linear_prophoto.len() != destination.len()
        || row_samples == 0
        || linear_prophoto.len() % row_samples != 0
    {
        return Err(NoiseError::InvalidConfiguration(
            "invalid linear-ProPhoto strip buffers".to_owned(),
        ));
    }
    for (source_row, destination_row) in linear_prophoto
        .chunks_exact(row_samples)
        .zip(destination.chunks_exact_mut(row_samples))
    {
        if cancellation.is_cancelled() {
            return Err(NoiseError::Cancelled);
        }
        for (source, bgr) in source_row
            .chunks_exact(CHANNELS)
            .zip(destination_row.chunks_exact_mut(CHANNELS))
        {
            let linear_srgb = matrix_multiply(
                [
                    f64::from(source[0]),
                    f64::from(source[1]),
                    f64::from(source[2]),
                ],
                LINEAR_PROPHOTO_TO_LINEAR_SRGB,
            );
            let red = encode_srgb(linear_srgb[0].clamp(0.0, 1.0));
            let green = encode_srgb(linear_srgb[1].clamp(0.0, 1.0));
            let blue = encode_srgb(linear_srgb[2].clamp(0.0, 1.0));
            // Python rounds RGB, then cvtColor performs this exact swap.
            bgr[0] = round_ties_even_u8(blue * 255.0);
            bgr[1] = round_ties_even_u8(green * 255.0);
            bgr[2] = round_ties_even_u8(red * 255.0);
        }
    }
    Ok(())
}

fn decode_bgr8_to_rows<Cancellation: NoiseCancellation>(
    source: &[u8],
    linear_prophoto: &mut [f32],
    row_samples: usize,
    cancellation: &Cancellation,
) -> NoiseResult<()> {
    if source.len() != linear_prophoto.len() || row_samples == 0 || source.len() % row_samples != 0
    {
        return Err(NoiseError::InvalidConfiguration(
            "invalid filtered-BGR strip buffers".to_owned(),
        ));
    }
    for (source_row, destination_row) in source
        .chunks_exact(row_samples)
        .zip(linear_prophoto.chunks_exact_mut(row_samples))
    {
        if cancellation.is_cancelled() {
            return Err(NoiseError::Cancelled);
        }
        for (bgr, destination) in source_row
            .chunks_exact(CHANNELS)
            .zip(destination_row.chunks_exact_mut(CHANNELS))
        {
            let encoded = [
                f64::from(bgr[2]) / 255.0,
                f64::from(bgr[1]) / 255.0,
                f64::from(bgr[0]) / 255.0,
            ];
            let linear_srgb = encoded.map(decode_srgb);
            let prophoto = matrix_multiply(linear_srgb, LINEAR_SRGB_TO_LINEAR_PROPHOTO);
            destination[0] = prophoto[0].clamp(0.0, 1.0) as f32;
            destination[1] = prophoto[1].clamp(0.0, 1.0) as f32;
            destination[2] = prophoto[2].clamp(0.0, 1.0) as f32;
        }
    }
    Ok(())
}

fn matrix_multiply(rgb: [f64; 3], matrix: [[f64; 3]; 3]) -> [f64; 3] {
    matrix.map(|row| rgb[0] * row[0] + rgb[1] * row[1] + rgb[2] * row[2])
}

fn encode_srgb(linear: f64) -> f64 {
    if linear <= 0.003_130_8 {
        linear * 12.92
    } else {
        1.055 * linear.powf(1.0 / 2.4) - 0.055
    }
}

fn decode_srgb(encoded: f64) -> f64 {
    if encoded <= 0.040_45 {
        encoded / 12.92
    } else {
        ((encoded + 0.055) / 1.055).powf(2.4)
    }
}

fn round_ties_even_u8(value: f64) -> u8 {
    let lower = value.floor();
    let fraction = value - lower;
    let rounded = if fraction < 0.5 {
        lower
    } else if fraction > 0.5 || (lower as u64) % 2 == 1 {
        lower + 1.0
    } else {
        lower
    };
    rounded.clamp(0.0, 255.0) as u8
}

#[cfg(test)]
mod tests {
    use std::env;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Instant;

    use super::*;

    #[test]
    fn strength_categories_exactly_match_python() {
        let cases = [
            (None, 0.0),
            (Some(1), 0.0),
            (Some(200), 0.0),
            (Some(201), 3.0),
            (Some(800), 3.0),
            (Some(801), 5.0),
            (Some(3200), 5.0),
            (Some(3201), 6.0),
            (Some(u32::MAX), 6.0),
        ];
        for (iso, expected) in cases {
            assert_eq!(default_chroma_denoise_strength(iso), expected);
        }
    }

    #[test]
    fn ties_round_to_even_like_numpy_rint() {
        assert_eq!(round_ties_even_u8(0.5), 0);
        assert_eq!(round_ties_even_u8(1.5), 2);
        assert_eq!(round_ties_even_u8(2.5), 2);
        assert_eq!(round_ties_even_u8(253.5), 254);
        assert_eq!(round_ties_even_u8(254.5), 254);
    }

    #[test]
    fn bounded_scratch_does_not_scale_with_image_height() {
        let backend = CopyBackend;
        let width = 37;
        let height = 4096;
        let mut image = vec![0.25_f32; width * height * CHANNELS];
        let dimensions = ImageDimensions::new(width as u32, height as u32, image.len()).unwrap();
        let report = apply_with_backend(
            &backend,
            &mut image,
            dimensions,
            6.0,
            ColorNoiseOptions::new(32).unwrap(),
            &NeverCancel,
        )
        .unwrap();
        let full_frame_pair = width * height * CHANNELS * 2;
        assert!(report.peak_scratch_bytes < full_frame_pair);
        assert_eq!(report.processed_strips, 128);
    }

    #[test]
    fn cancellation_is_observed_between_rows() {
        let backend = CopyBackend;
        let width = 32;
        let height = 64;
        let mut image = vec![0.25_f32; width * height * CHANNELS];
        let dimensions = ImageDimensions::new(width as u32, height as u32, image.len()).unwrap();
        let checks = AtomicUsize::new(0);
        let cancellation = || checks.fetch_add(1, Ordering::SeqCst) >= 3;
        let result = apply_with_backend(
            &backend,
            &mut image,
            dimensions,
            3.0,
            ColorNoiseOptions::new(32).unwrap(),
            &cancellation,
        );
        assert!(matches!(result, Err(NoiseError::Cancelled)));
        assert!(checks.load(Ordering::SeqCst) >= 4);
    }

    #[test]
    fn durable_cache_is_rewindable_and_matches_strip_output() {
        let width = 37_usize;
        let height = 75_usize;
        let input = (0..width * height * CHANNELS)
            .map(|index| (index % 997) as f32 / 996.0)
            .collect::<Vec<_>>();
        let mut expected = input.clone();
        let dimensions = ImageDimensions::new(width as u32, height as u32, expected.len()).unwrap();
        apply_with_backend(
            &CopyBackend,
            &mut expected,
            dimensions,
            6.0,
            ColorNoiseOptions::new(32).unwrap(),
            &NeverCancel,
        )
        .unwrap();

        let temporary = tempfile::tempdir().unwrap();
        let path = temporary.path().join("noise.f32");
        let mut writer = ColorNoiseCacheWriter::create(
            &path,
            ColorNoiseCacheInfo {
                width: width as u32,
                height: height as u32,
                camera_iso_speed: Some(6400),
                chroma_strength: 6.0,
            },
        )
        .unwrap();
        let mut source = MemorySource::new(width, height, input);
        let report = persist_with_backend(
            &CopyBackend,
            &mut source,
            &mut writer,
            dimensions,
            6.0,
            ColorNoiseOptions::new(32).unwrap(),
            &NeverCancel,
        )
        .unwrap();
        let mut cache = writer.finish().unwrap();
        let mut actual = Vec::new();
        cache.read_rows(0, height as u32, &mut actual).unwrap();
        assert_eq!(actual, expected);
        assert_eq!(report.processed_strips, 3);
        assert_eq!(cache.path(), path.canonicalize().unwrap());
        assert_eq!(cache.info().camera_iso_speed, Some(6400));
        assert_eq!(
            cache.storage_bytes().unwrap(),
            64 + (width * height * CHANNELS * 4) as u64
        );
    }

    #[test]
    #[ignore = "requires an operator-built, hash-pinned OpenCV bridge"]
    fn strip_halo_is_bit_exact_to_one_full_frame_opencv_call() {
        let path = PathBuf::from(env::var("FUJI_NOISE_BRIDGE").expect("bridge path"));
        let hash = env::var("FUJI_NOISE_BRIDGE_SHA256").expect("bridge hash");
        let version = env::var("FUJI_NOISE_OPENCV_VERSION").expect("OpenCV version");
        let reducer = OpenCvColorNoiseReducer::load(&path, &hash, &version).unwrap();
        let width = 96_usize;
        let height = 111_usize;
        let mut state = 0x243f_6a88_u32;
        let input = (0..width * height * CHANNELS)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                (state & 0xffff) as f32 / 65_535.0
            })
            .collect::<Vec<_>>();
        let mut full = input.clone();
        apply_one_full_frame(&reducer.bridge, &mut full, width, height, 6.0).unwrap();
        let mut stripped = input.clone();
        reducer
            .apply_default_in_place(
                &mut stripped,
                width as u32,
                height as u32,
                Some(6400),
                ColorNoiseOptions::new(32).unwrap(),
                &NeverCancel,
            )
            .unwrap();
        assert_eq!(
            stripped
                .iter()
                .map(|value| value.to_bits())
                .collect::<Vec<_>>(),
            full.iter().map(|value| value.to_bits()).collect::<Vec<_>>()
        );

        let temporary = tempfile::tempdir().unwrap();
        let cache_path = temporary.path().join("noise.f32");
        let mut source = MemorySource::new(width, height, input);
        let output = reducer
            .persist_default_from_source(
                &mut source,
                &cache_path,
                Some(6400),
                ColorNoiseOptions::new(32).unwrap(),
                &NeverCancel,
            )
            .unwrap();
        let mut cache = output.cache;
        let mut durable = Vec::new();
        cache.read_rows(0, height as u32, &mut durable).unwrap();
        assert_eq!(
            durable
                .iter()
                .map(|value| value.to_bits())
                .collect::<Vec<_>>(),
            full.iter().map(|value| value.to_bits()).collect::<Vec<_>>()
        );
    }

    #[test]
    #[ignore = "requires an operator-built, hash-pinned OpenCV bridge and runs a real-sized NLM strip"]
    fn real_sized_opencv_strip_uses_selected_parallelism_and_reports_runtime() {
        let path = PathBuf::from(env::var("FUJI_NOISE_BRIDGE").expect("bridge path"));
        let hash = env::var("FUJI_NOISE_BRIDGE_SHA256").expect("bridge hash");
        let version = env::var("FUJI_NOISE_OPENCV_VERSION").expect("OpenCV version");
        let bridge = OpenCvBridge::load(&path, &hash, &version).unwrap();
        let width = 5_152_usize;
        // A production 1024-row output strip carries up to 13 halo rows on
        // each side. Benchmark the resulting maximum-sized bridge call.
        let height = 1_024 + NLM_DEPENDENCY_HALO_ROWS * 2;
        let mut state = 0x243f_6a88_u32;
        let source = (0..width * height * CHANNELS)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                state as u8
            })
            .collect::<Vec<_>>();
        let mut destination = vec![0_u8; source.len()];
        let started = Instant::now();
        bridge
            .denoise_bgr8(&source, &mut destination, width, height, 6.0)
            .unwrap();
        let elapsed = started.elapsed();
        println!(
            "FUJI_NOISE_STRIP_BENCH width={width} height={height} opencv_threads={} elapsed_seconds={:.6}",
            bridge.thread_count(),
            elapsed.as_secs_f64(),
        );
        assert_eq!(
            bridge.thread_count(),
            bounded_parallelism_for_report(),
            "report must expose the exact thread count passed to every bridge call"
        );
        assert!(destination.iter().any(|&value| value != 0));
    }

    #[test]
    #[ignore = "requires Python-produced actual high-ISO f32 cache fixtures"]
    fn actual_high_iso_cache_matches_python_and_reports_runtime() {
        let bridge_path = PathBuf::from(env::var("FUJI_NOISE_BRIDGE").expect("bridge path"));
        let bridge_hash = env::var("FUJI_NOISE_BRIDGE_SHA256").expect("bridge hash");
        let opencv_version = env::var("FUJI_NOISE_OPENCV_VERSION").expect("OpenCV version");
        let input_path = PathBuf::from(env::var("FUJI_NOISE_INPUT_CACHE").expect("input cache"));
        let expected_path =
            PathBuf::from(env::var("FUJI_NOISE_EXPECTED_CACHE").expect("Python expected cache"));
        let output_path = PathBuf::from(env::var("FUJI_NOISE_OUTPUT_CACHE").expect("output cache"));
        let reducer =
            OpenCvColorNoiseReducer::load(&bridge_path, &bridge_hash, &opencv_version).unwrap();
        let mut input = ColorNoiseCache::open(&input_path).unwrap();
        let mut expected = ColorNoiseCache::open(&expected_path).unwrap();
        assert_eq!(input.dimensions(), expected.dimensions());
        let iso = input.info().camera_iso_speed;
        assert!(default_chroma_denoise_strength(iso) > 0.0);
        let started = Instant::now();
        let output = reducer
            .persist_default_from_source(
                &mut input,
                &output_path,
                iso,
                ColorNoiseOptions::default(),
                &NeverCancel,
            )
            .unwrap();
        let elapsed = started.elapsed();
        let mut actual = output.cache;
        let [width, height] = actual.dimensions();
        let mut expected_rows = Vec::new();
        let mut actual_rows = Vec::new();
        let mut different_samples = 0_u64;
        let mut maximum_absolute_error = 0.0_f32;
        let mut maximum_ulp_error = 0_u32;
        let comparison_rows = 32_u32;
        let mut first_row = 0_u32;
        while first_row < height {
            let row_count = comparison_rows.min(height - first_row);
            expected
                .read_rows(first_row, row_count, &mut expected_rows)
                .unwrap();
            actual
                .read_rows(first_row, row_count, &mut actual_rows)
                .unwrap();
            for (&reference, &candidate) in expected_rows.iter().zip(&actual_rows) {
                if reference.to_bits() != candidate.to_bits() {
                    different_samples += 1;
                    maximum_absolute_error =
                        maximum_absolute_error.max((reference - candidate).abs());
                    maximum_ulp_error =
                        maximum_ulp_error.max(reference.to_bits().abs_diff(candidate.to_bits()));
                }
            }
            first_row += row_count;
        }
        println!(
            "FUJI_NOISE_RESULT width={width} height={height} iso={iso:?} elapsed_seconds={:.6} different_samples={different_samples} max_abs={maximum_absolute_error:.9e} max_ulp={maximum_ulp_error} scratch_bytes={} storage_bytes={}",
            elapsed.as_secs_f64(),
            output.report.peak_authored_scratch_bytes_upper_bound,
            output.storage_bytes,
        );
        assert_eq!(different_samples, 0, "native color NR differs from Python");
    }

    struct CopyBackend;

    impl ColorNoiseBackend for CopyBackend {
        fn denoise_bgr8(
            &self,
            source: &[u8],
            destination: &mut [u8],
            _width: usize,
            _height: usize,
            _chroma_strength: f32,
        ) -> NoiseResult<()> {
            destination.copy_from_slice(source);
            Ok(())
        }
    }

    struct MemorySource {
        width: usize,
        height: usize,
        values: Vec<f32>,
    }

    impl MemorySource {
        fn new(width: usize, height: usize, values: Vec<f32>) -> Self {
            assert_eq!(values.len(), width * height * CHANNELS);
            Self {
                width,
                height,
                values,
            }
        }
    }

    impl CacheRowSource for MemorySource {
        fn dimensions(&self) -> [u32; 2] {
            [self.width as u32, self.height as u32]
        }

        fn read_rows(
            &mut self,
            first_row: u32,
            row_count: u32,
            destination: &mut Vec<f32>,
        ) -> Result<(), crate::pipeline::PipelineIoError> {
            let row_samples = self.width * CHANNELS;
            let start = first_row as usize * row_samples;
            let end = start + row_count as usize * row_samples;
            if end > self.values.len() || row_count == 0 {
                return Err(crate::pipeline::PipelineIoError::new(
                    "invalid memory-source rows",
                ));
            }
            destination.clear();
            destination.extend_from_slice(&self.values[start..end]);
            Ok(())
        }
    }

    fn apply_one_full_frame(
        bridge: &OpenCvBridge,
        image: &mut [f32],
        width: usize,
        height: usize,
        strength: f32,
    ) -> NoiseResult<()> {
        let mut source = vec![0_u8; image.len()];
        let mut destination = vec![0_u8; image.len()];
        encode_rows_to_bgr8(image, &mut source, width * CHANNELS, &NeverCancel)?;
        bridge.denoise_bgr8(&source, &mut destination, width, height, strength)?;
        decode_bgr8_to_rows(&destination, image, width * CHANNELS, &NeverCancel)
    }

    fn bounded_parallelism_for_report() -> u32 {
        std::thread::available_parallelism()
            .map_or(1, usize::from)
            .clamp(1, 64) as u32
    }
}
