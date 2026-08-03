use std::path::{Path, PathBuf};

use super::cache::{FloatFrameInfo, FloatFrameReader, FloatFrameWriter, FrameChannels};
use super::gate::{static_gate_decision, StaticGateThresholds};
use super::radiometry::{radiometric_features, registration_signal_cache, REGISTRATION_LONG_EDGE};
use super::types::{
    AuxiliaryAnalysis, HdrCancellation, HdrError, HdrMemoryReport, HdrResult, MrawFusionAnalysis,
    RadiometricFeatures, RegistrationMethod, RegistrationMetrics, RegistrationRuntime,
};

const WARP_STRIPE_ROWS: u32 = 64;

#[derive(Debug, Clone)]
pub struct RegistrationScratchPaths {
    pub primary_signal: PathBuf,
    pub dark_signal: PathBuf,
    pub bright_signal: PathBuf,
    pub unit_support: PathBuf,
    pub registered_dark: PathBuf,
    pub registered_bright: PathBuf,
}

impl RegistrationScratchPaths {
    pub fn in_directory(directory: &Path) -> Self {
        Self {
            primary_signal: directory.join("mraw-primary-signal.f32"),
            dark_signal: directory.join("mraw-dark-signal.f32"),
            bright_signal: directory.join("mraw-bright-signal.f32"),
            unit_support: directory.join("mraw-unit-support.f32"),
            registered_dark: directory.join("mraw-registered-dark.f32"),
            registered_bright: directory.join("mraw-registered-bright.f32"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WarpBorder {
    Reflect,
    ConstantZero,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SmallRegistration {
    pub method: RegistrationMethod,
    pub phase_shift: [f64; 2],
    pub phase_response: f64,
    pub selected_warp: [[f32; 3]; 2],
    pub inverse_map: bool,
    pub ecc_correlation: Option<f64>,
    pub gradient_rmse_before: f64,
    pub gradient_rmse_after: f64,
}

/// Operations delegated to a pinned OpenCV build. The native Rust side owns
/// validation, cache lifetime, memory bounds, gate policy, and merge math;
/// OpenCV owns its established INTER_AREA, phase/ECC, and warp algorithms.
pub trait RegistrationBackend {
    fn runtime(&self) -> RegistrationRuntime;

    fn resize_area(
        &self,
        source: &FloatFrameReader,
        destination_size: [u32; 2],
    ) -> HdrResult<Vec<f32>>;

    fn register_small(
        &self,
        template: &[f32],
        moving: &[f32],
        dimensions: [u32; 2],
    ) -> HdrResult<SmallRegistration>;

    #[allow(clippy::too_many_arguments)]
    fn warp_rows(
        &self,
        source: &FloatFrameReader,
        affine: [[f32; 3]; 2],
        inverse_map: bool,
        border: WarpBorder,
        first_row: u32,
        row_count: u32,
        destination: &mut Vec<f32>,
    ) -> HdrResult<()>;
}

#[derive(Debug)]
pub struct RegisteredTriplet {
    pub registered_dark: FloatFrameReader,
    pub registered_bright: FloatFrameReader,
    pub analysis: MrawFusionAnalysis,
}

#[derive(Debug)]
pub struct MrawFusionRejection {
    pub frame_index: u32,
    pub failed_checks: Vec<&'static str>,
    pub phase_response: f64,
    pub ecc_correlation: Option<f64>,
    pub gradient_rmse_after: f64,
    pub translation_fraction_of_long_edge: f64,
    pub affine_linear_deviation_from_identity: f64,
    pub radiometric: Option<RadiometricFeatures>,
    pub memory: HdrMemoryReport,
}

#[derive(Debug)]
pub enum TripletRegistration {
    Registered(Box<RegisteredTriplet>),
    Rejected(Box<MrawFusionRejection>),
}

/// Analyze and register two auxiliary exposures without retaining a
/// full-resolution anonymous float frame. Auxiliaries are requested lazily in
/// exposure order, so an irreversible static-gate failure on the dark frame
/// returns before the bright frame is decoded or materialized.
pub fn analyze_and_register_triplet<Backend, Cancellation, LoadAuxiliary>(
    primary: &mut FloatFrameReader,
    exposure_evs: [f64; 3],
    paths: &RegistrationScratchPaths,
    backend: &Backend,
    cancellation: &Cancellation,
    mut load_auxiliary: LoadAuxiliary,
) -> HdrResult<TripletRegistration>
where
    Backend: RegistrationBackend,
    Cancellation: HdrCancellation,
    LoadAuxiliary: FnMut(u32) -> HdrResult<FloatFrameReader>,
{
    validate_primary(primary, exposure_evs)?;
    if cancellation.is_cancelled() {
        return Err(HdrError::Cancelled);
    }
    let dimensions = [primary.info().width, primary.info().height];
    let downsample_scale =
        (f64::from(REGISTRATION_LONG_EDGE) / f64::from(dimensions[0].max(dimensions[1]))).min(1.0);
    let analysis_size = dimensions.map(|value| {
        round_ties_even(f64::from(value) * downsample_scale)
            .max(64)
            .try_into()
            .expect("rounded u32 image dimension fits u32")
    });
    let (primary_signal, primary_selection_peak) =
        registration_signal_cache(primary, 1.0, &paths.primary_signal, cancellation)?;
    let primary_small_signal = backend.resize_area(&primary_signal, analysis_size)?;
    let mut primary_small_rgb = None;
    let mut unit_support = None;
    let signal_paths = [&paths.dark_signal, &paths.bright_signal];
    let registered_paths = [&paths.registered_dark, &paths.registered_bright];
    let mut analyses = Vec::with_capacity(2);
    let mut registered = Vec::with_capacity(2);
    let mut memory = HdrMemoryReport {
        frame_cache_bytes: primary.storage_bytes()? + primary_signal.storage_bytes()?,
        peak_rgb_tile_bytes: 0,
        peak_signal_selection_bytes: primary_selection_peak,
        peak_small_analysis_bytes: small_analysis_bytes(analysis_size, 1, 1)?,
        peak_warp_stripe_bytes: 0,
        full_anonymous_float_frames: 0,
    };
    let thresholds = StaticGateThresholds::default();
    for index in 0..2 {
        if cancellation.is_cancelled() {
            return Err(HdrError::Cancelled);
        }
        let frame_index = (index + 1) as u32;
        let exposure_ev = exposure_evs[index + 1];
        let mut source = load_auxiliary(frame_index)?;
        validate_auxiliary(primary.info(), &source, frame_index, exposure_ev)?;
        memory.frame_cache_bytes += source.storage_bytes()?;
        let tag_scale = 2.0_f64.powf(-exposure_ev);
        let (signal, selection_peak) =
            registration_signal_cache(&mut source, tag_scale, signal_paths[index], cancellation)?;
        memory.peak_signal_selection_bytes = memory.peak_signal_selection_bytes.max(selection_peak);
        let moving_small_signal = backend.resize_area(&signal, analysis_size)?;
        let small =
            backend.register_small(&primary_small_signal, &moving_small_signal, analysis_size)?;
        let full_affine = full_resolution_affine(small.selected_warp, downsample_scale);
        let long_edge = f64::from(dimensions[0].max(dimensions[1]));
        let linear_deviation = (full_affine[0][0] - 1.0)
            .abs()
            .max(full_affine[0][1].abs())
            .max(full_affine[1][0].abs())
            .max((full_affine[1][1] - 1.0).abs());
        let translation = full_affine[0][2].hypot(full_affine[1][2]) / long_edge;
        let failed_checks =
            registration_gate_failures(&small, translation, linear_deviation, thresholds);
        if !failed_checks.is_empty() {
            return Ok(TripletRegistration::Rejected(Box::new(
                MrawFusionRejection {
                    frame_index,
                    failed_checks,
                    phase_response: small.phase_response,
                    ecc_correlation: small.ecc_correlation,
                    gradient_rmse_after: small.gradient_rmse_after,
                    translation_fraction_of_long_edge: translation,
                    affine_linear_deviation_from_identity: linear_deviation,
                    radiometric: None,
                    memory,
                },
            )));
        }
        if unit_support.is_none() {
            let support = create_unit_support(primary.info(), &paths.unit_support, cancellation)?;
            memory.frame_cache_bytes += support.storage_bytes()?;
            unit_support = Some(support);
        }
        if primary_small_rgb.is_none() {
            primary_small_rgb = Some(backend.resize_area(primary, analysis_size)?);
        }
        let (registered_source, support_fraction, warp_peak) = register_full_resolution(
            &source,
            unit_support.as_ref().expect("unit support initialized"),
            registered_paths[index],
            full_affine.map(|row| row.map(|value| value as f32)),
            small.inverse_map,
            backend,
            cancellation,
        )?;
        memory.peak_warp_stripe_bytes = memory.peak_warp_stripe_bytes.max(warp_peak);
        memory.frame_cache_bytes += signal.storage_bytes()? + registered_source.storage_bytes()?;
        let analysis_auxiliary = backend.resize_area(&registered_source, analysis_size)?;
        memory.peak_small_analysis_bytes = memory
            .peak_small_analysis_bytes
            .max(small_analysis_bytes(analysis_size, 2, 2)?);
        let radiometric = radiometric_features(
            primary_small_rgb.as_ref().expect("primary RGB initialized"),
            &analysis_auxiliary,
            analysis_size,
            tag_scale,
        )?;
        let fitted_scale = radiometric.fitted_scale().unwrap_or(tag_scale);
        let analysis = AuxiliaryAnalysis {
            frame_index,
            exposure_ev,
            tag_scale_to_primary: tag_scale,
            fitted_scale_to_primary: fitted_scale,
            registration: RegistrationMetrics {
                method: small.method,
                runtime: backend.runtime(),
                phase_shift_small_pixels: small.phase_shift,
                phase_response: small.phase_response,
                downsample_scale,
                analysis_size,
                full_resolution_size: dimensions,
                selected_warp_small: small.selected_warp,
                selected_warp_full_resolution: full_affine,
                translation_fraction_of_long_edge: translation,
                affine_linear_deviation_from_identity: linear_deviation,
                valid_source_support_fraction: support_fraction,
                inverse_map: small.inverse_map,
                ecc_correlation: small.ecc_correlation,
                gradient_rmse_before: small.gradient_rmse_before,
                gradient_rmse_after: small.gradient_rmse_after,
                improvement_fraction: (small.gradient_rmse_before > 0.0)
                    .then_some(1.0 - small.gradient_rmse_after / small.gradient_rmse_before),
            },
            radiometric,
        };
        let failed_checks = radiometric_gate_failures(&analysis.radiometric, thresholds);
        if !failed_checks.is_empty() {
            return Ok(TripletRegistration::Rejected(Box::new(
                MrawFusionRejection {
                    frame_index,
                    failed_checks,
                    phase_response: small.phase_response,
                    ecc_correlation: small.ecc_correlation,
                    gradient_rmse_after: small.gradient_rmse_after,
                    translation_fraction_of_long_edge: translation,
                    affine_linear_deviation_from_identity: linear_deviation,
                    radiometric: Some(analysis.radiometric),
                    memory,
                },
            )));
        }
        analyses.push(analysis);
        registered.push(registered_source);
    }
    let analyses: [AuxiliaryAnalysis; 2] = analyses
        .try_into()
        .map_err(|_| HdrError::RegistrationFailed("expected two auxiliaries".to_owned()))?;
    let (checks, observed) = static_gate_decision(&analyses, StaticGateThresholds::default());
    let enabled = checks.all();
    let fitted_scales_to_primary = [
        1.0,
        analyses[0].fitted_scale_to_primary,
        analyses[1].fitted_scale_to_primary,
    ];
    let registered: [FloatFrameReader; 2] = registered
        .try_into()
        .map_err(|_| HdrError::RegistrationFailed("expected two registered caches".to_owned()))?;
    let [registered_dark, registered_bright] = registered;
    Ok(TripletRegistration::Registered(Box::new(
        RegisteredTriplet {
            registered_dark,
            registered_bright,
            analysis: MrawFusionAnalysis {
                requested: true,
                fusion_enabled: enabled,
                checks,
                observed,
                auxiliaries: analyses,
                fitted_scales_to_primary,
                fallback: (!enabled).then(|| "primary_frame_zero_unchanged".to_owned()),
                memory,
            },
        },
    )))
}

/// Construct an explicit primary-only analysis when the caller intentionally
/// disables fusion after already collecting both auxiliary analyses. A
/// missing registration bridge should normally be returned as
/// `HdrError::RegistrationUnavailable`; it must not be reported as a passed
/// HDR analysis.
pub fn prepare_primary_fallback(
    reason: impl Into<String>,
    auxiliaries: [AuxiliaryAnalysis; 2],
    memory: HdrMemoryReport,
) -> MrawFusionAnalysis {
    let (mut checks, observed) =
        static_gate_decision(&auxiliaries, StaticGateThresholds::default());
    checks.ecc_correlation = false;
    MrawFusionAnalysis {
        requested: true,
        fusion_enabled: false,
        checks,
        observed,
        fitted_scales_to_primary: [
            1.0,
            auxiliaries[0].fitted_scale_to_primary,
            auxiliaries[1].fitted_scale_to_primary,
        ],
        auxiliaries,
        fallback: Some(reason.into()),
        memory,
    }
}

fn validate_primary(primary: &FloatFrameReader, exposure_evs: [f64; 3]) -> HdrResult<()> {
    let info = primary.info();
    if info.channels != FrameChannels::Rgb
        || info.frame_index != 0
        || info.exposure_ev.abs() > 1.0e-12
        || exposure_evs.iter().any(|value| !value.is_finite())
        || exposure_evs[0].abs() > 1.0e-12
        || !(exposure_evs[1] < 0.0 && exposure_evs[2] > 0.0)
    {
        return Err(HdrError::InvalidInput(
            "M-RAW requires equal RGB caches ordered primary 0 EV, dark, bright".to_owned(),
        ));
    }
    Ok(())
}

fn validate_auxiliary(
    primary: FloatFrameInfo,
    auxiliary: &FloatFrameReader,
    frame_index: u32,
    exposure_ev: f64,
) -> HdrResult<()> {
    let info = auxiliary.info();
    if info.channels != FrameChannels::Rgb
        || info.width != primary.width
        || info.height != primary.height
        || info.frame_index != frame_index
        || info.exposure_ev.to_bits() != exposure_ev.to_bits()
    {
        return Err(HdrError::InvalidInput(format!(
            "M-RAW auxiliary {frame_index} does not match its declared RGB dimensions/exposure"
        )));
    }
    Ok(())
}

fn registration_gate_failures(
    registration: &SmallRegistration,
    translation_fraction: f64,
    affine_linear_deviation: f64,
    thresholds: StaticGateThresholds,
) -> Vec<&'static str> {
    let mut failed = Vec::new();
    if registration.phase_response < thresholds.minimum_phase_response {
        failed.push("phase_response");
    }
    if !registration
        .ecc_correlation
        .is_some_and(|value| value >= thresholds.minimum_ecc_correlation)
    {
        failed.push("ecc_correlation");
    }
    if registration.gradient_rmse_after > thresholds.maximum_gradient_rmse_after {
        failed.push("gradient_rmse");
    }
    if translation_fraction > thresholds.maximum_registration_translation_fraction {
        failed.push("registration_translation");
    }
    if affine_linear_deviation > thresholds.maximum_affine_linear_deviation {
        failed.push("affine_linear_part");
    }
    failed
}

fn radiometric_gate_failures(
    radiometric: &RadiometricFeatures,
    thresholds: StaticGateThresholds,
) -> Vec<&'static str> {
    let RadiometricFeatures::Valid {
        median_ev_error_after_tag_normalization,
        central_80_percent_span_ev,
        fraction_within_0_35_ev,
        minimum_tile_fraction_within_0_35_ev,
        maximum_tile_central_80_percent_span_ev,
        ..
    } = radiometric
    else {
        return vec!["radiometric_samples"];
    };
    let mut failed = Vec::new();
    if *central_80_percent_span_ev > thresholds.maximum_central_80_percent_span_ev {
        failed.push("radiometric_span");
    }
    if *fraction_within_0_35_ev < thresholds.minimum_fraction_within_0_35_ev {
        failed.push("radiometric_consistent_fraction");
    }
    if median_ev_error_after_tag_normalization.abs() > thresholds.maximum_absolute_median_ev_error {
        failed.push("radiometric_median");
    }
    if *minimum_tile_fraction_within_0_35_ev < thresholds.minimum_tile_fraction_within_0_35_ev {
        failed.push("tile_radiometric_consistent_fraction");
    }
    if *maximum_tile_central_80_percent_span_ev > thresholds.maximum_tile_central_80_percent_span_ev
    {
        failed.push("tile_radiometric_span");
    }
    failed
}

fn create_unit_support<Cancellation: HdrCancellation>(
    source_info: FloatFrameInfo,
    destination: &Path,
    cancellation: &Cancellation,
) -> HdrResult<FloatFrameReader> {
    let info = FloatFrameInfo {
        channels: FrameChannels::Signal,
        ..source_info
    };
    let mut writer = FloatFrameWriter::create(destination, info)?;
    let mut row = vec![1.0_f32; info.width as usize];
    for _ in 0..info.height {
        if cancellation.is_cancelled() {
            return Err(HdrError::Cancelled);
        }
        writer.write_rows(&row)?;
    }
    row.clear();
    writer.finish()
}

#[allow(clippy::too_many_arguments)]
fn register_full_resolution<Backend, Cancellation>(
    source: &FloatFrameReader,
    unit_support: &FloatFrameReader,
    destination: &Path,
    affine: [[f32; 3]; 2],
    inverse_map: bool,
    backend: &Backend,
    cancellation: &Cancellation,
) -> HdrResult<(FloatFrameReader, f64, usize)>
where
    Backend: RegistrationBackend,
    Cancellation: HdrCancellation,
{
    let mut writer = FloatFrameWriter::create(destination, source.info())?;
    let mut rgb = Vec::new();
    let mut support = Vec::new();
    let mut valid_pixels = 0_u64;
    let mut first_row = 0_u32;
    let mut peak = 0_usize;
    while first_row < source.info().height {
        if cancellation.is_cancelled() {
            return Err(HdrError::Cancelled);
        }
        let rows = WARP_STRIPE_ROWS.min(source.info().height - first_row);
        backend.warp_rows(
            source,
            affine,
            inverse_map,
            WarpBorder::Reflect,
            first_row,
            rows,
            &mut rgb,
        )?;
        backend.warp_rows(
            unit_support,
            affine,
            inverse_map,
            WarpBorder::ConstantZero,
            first_row,
            rows,
            &mut support,
        )?;
        let pixels = (source.info().width as usize)
            .checked_mul(rows as usize)
            .ok_or_else(|| HdrError::InvalidInput("warp stripe size overflows".to_owned()))?;
        if rgb.len() != pixels * 3 || support.len() != pixels {
            return Err(HdrError::RegistrationFailed(
                "registration backend returned an invalid warp stripe".to_owned(),
            ));
        }
        for (pixel, mask) in rgb.chunks_exact_mut(3).zip(&support) {
            if *mask >= 1.0 - 1.0e-6 {
                valid_pixels += 1;
            } else {
                pixel.fill(0.0);
            }
        }
        peak = peak.max(
            (rgb.len() + support.len())
                .checked_mul(std::mem::size_of::<f32>())
                .ok_or_else(|| HdrError::InvalidInput("warp scratch size overflows".to_owned()))?,
        );
        writer.write_rows(&rgb)?;
        first_row += rows;
    }
    let total_pixels = u64::from(source.info().width) * u64::from(source.info().height);
    Ok((
        writer.finish()?,
        valid_pixels as f64 / total_pixels as f64,
        peak,
    ))
}

fn full_resolution_affine(small: [[f32; 3]; 2], scale: f64) -> [[f64; 3]; 2] {
    [
        [
            f64::from(small[0][0]),
            f64::from(small[0][1]),
            f64::from(small[0][2]) / scale,
        ],
        [
            f64::from(small[1][0]),
            f64::from(small[1][1]),
            f64::from(small[1][2]) / scale,
        ],
    ]
}

fn round_ties_even(value: f64) -> u64 {
    let floor = value.floor();
    let fraction = value - floor;
    if fraction < 0.5 || (fraction == 0.5 && (floor as u64) % 2 == 0) {
        floor as u64
    } else {
        floor as u64 + 1
    }
}

fn small_analysis_bytes(
    dimensions: [u32; 2],
    rgb_images: usize,
    signal_images: usize,
) -> HdrResult<usize> {
    let pixels = (dimensions[0] as usize)
        .checked_mul(dimensions[1] as usize)
        .ok_or_else(|| HdrError::InvalidInput("analysis size overflows".to_owned()))?;
    pixels
        .checked_mul(rgb_images * 3 + signal_images)
        .and_then(|samples| samples.checked_mul(std::mem::size_of::<f32>()))
        .ok_or_else(|| HdrError::InvalidInput("analysis scratch size overflows".to_owned()))
}
