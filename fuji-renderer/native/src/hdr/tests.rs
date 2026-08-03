use std::fs::OpenOptions;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use crate::pipeline::{CacheRowSource, PipelineIoError};

use super::cache::{
    materialize_rgb_source, FloatFrameInfo, FloatFrameReader, FloatFrameWriter, FrameChannels,
};
use super::gate::{static_gate_decision, StaticGateThresholds};
use super::merge::{merge_rows, FusionMode, MrawFusionRowSource};
use super::opencv::OpenCvBridge;
use super::radiometry::radiometric_features;
use super::registration::{
    analyze_and_register_triplet, RegistrationBackend, RegistrationScratchPaths, SmallRegistration,
    TripletRegistration, WarpBorder,
};
use super::types::{
    AuxiliaryAnalysis, HdrResult, NeverCancel, RadiometricFeatures, RegistrationMethod,
    RegistrationMetrics, RegistrationRuntime,
};

#[test]
fn float_cache_requires_complete_ordered_finite_rows() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let path = directory.path().join("frame.f32");
    let info = FloatFrameInfo {
        width: 2,
        height: 2,
        channels: FrameChannels::Rgb,
        frame_index: 1,
        exposure_ev: -2.0,
    };
    let mut writer = FloatFrameWriter::create(&path, info).expect("create cache");
    assert!(writer.write_rows(&[0.0; 5]).is_err());
    assert!(writer
        .write_rows(&[0.0, 0.1, 0.2, f32::NAN, 0.4, 0.5])
        .is_err());
    writer
        .write_rows(&[0.0, 0.1, 0.2, 0.3, 0.4, 0.5])
        .expect("first row");
    writer
        .write_rows(&[0.6, 0.7, 0.8, 0.9, 1.0, 1.1])
        .expect("second row");
    let mut reader = writer.finish().expect("finish cache");
    let mut row = Vec::new();
    reader.read_rows(1, 1, &mut row).expect("read second row");
    assert_eq!(
        row.iter().map(|value| value.to_bits()).collect::<Vec<_>>(),
        [0.6_f32, 0.7, 0.8, 0.9, 1.0, 1.1]
            .map(f32::to_bits)
            .to_vec()
    );
    assert!(reader.read_rows(2, 1, &mut row).is_err());
}

#[test]
fn float_cache_rejects_truncation_and_symlinks() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let path = directory.path().join("frame.f32");
    let info = FloatFrameInfo {
        width: 1,
        height: 1,
        channels: FrameChannels::Signal,
        frame_index: 0,
        exposure_ev: 0.0,
    };
    let mut writer = FloatFrameWriter::create(&path, info).expect("create cache");
    writer.write_rows(&[1.0]).expect("one row");
    drop(writer.finish().expect("finish cache"));
    OpenOptions::new()
        .write(true)
        .open(&path)
        .expect("open cache")
        .set_len(64)
        .expect("truncate cache");
    assert!(FloatFrameReader::open(&path).is_err());

    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        let link = directory.path().join("frame-link.f32");
        symlink(&path, &link).expect("create symlink");
        assert!(FloatFrameReader::open(&link).is_err());
    }
}

#[test]
fn opencv_bridge_rejects_invalid_or_mismatched_hash_before_loading() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let path = directory.path().join("not-a-bridge.so");
    std::fs::write(&path, b"authored fixture").expect("write fixture");
    let malformed =
        OpenCvBridge::load(&path, "not-a-sha256").expect_err("malformed hash must fail");
    assert!(malformed.to_string().contains("64 lowercase hexadecimal"));
    let mismatched = OpenCvBridge::load(
        &path,
        "0000000000000000000000000000000000000000000000000000000000000000",
    )
    .expect_err("mismatched hash must fail");
    assert!(mismatched.to_string().contains("SHA-256 mismatch"));
}

#[test]
fn generic_rgb_source_materializes_in_one_bounded_pass() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let reads = Arc::new(AtomicUsize::new(0));
    let expected = (0..12).map(|value| value as f32 / 11.0).collect::<Vec<_>>();
    let mut source = MockSource::new(expected.clone(), Arc::clone(&reads), false);
    let (mut reader, peak) = materialize_rgb_source(
        &mut source,
        &directory.path().join("materialized.f32"),
        2,
        2.0,
        &NeverCancel,
    )
    .expect("materialize source");
    let mut actual = Vec::new();
    reader.read_rows(0, 2, &mut actual).expect("read cache");
    assert_eq!(
        actual
            .iter()
            .map(|value| value.to_bits())
            .collect::<Vec<_>>(),
        expected
            .iter()
            .map(|value| value.to_bits())
            .collect::<Vec<_>>()
    );
    assert_eq!(reads.load(Ordering::Relaxed), 1);
    assert_eq!(peak, 12 * 4);
}

#[test]
fn radiometric_metrics_match_numpy_oracle() {
    let [width, height] = [240_u32, 160_u32];
    let mut primary = Vec::with_capacity(width as usize * height as usize * 3);
    let mut auxiliary = Vec::with_capacity(primary.capacity());
    for row in 0..height {
        let y = f64::from(row) / f64::from(height - 1);
        for column in 0..width {
            let x = f64::from(column) / f64::from(width - 1);
            let pixel = [
                (0.10 + 0.30 * x + 0.015 * y) as f32,
                (0.12 + 0.25 * y + 0.01 * x) as f32,
                (0.08 + 0.18 * (x + y) / 2.0) as f32,
            ];
            let field = 0.03 + 0.02 * (x - 0.5) + 0.01 * (2.0 * std::f64::consts::PI * y).sin();
            primary.extend_from_slice(&pixel);
            auxiliary
                .extend(pixel.map(|value| (f64::from(value) / (4.0 * 2.0_f64.powf(field))) as f32));
        }
    }
    let features =
        radiometric_features(&primary, &auxiliary, [width, height], 4.0).expect("metrics");
    let RadiometricFeatures::Valid {
        sample_pixels,
        median_ev_error_after_tag_normalization,
        central_80_percent_span_ev,
        median_absolute_deviation_ev,
        fraction_within_0_35_ev,
        populated_tiles,
        minimum_tile_fraction_within_0_35_ev,
        maximum_tile_central_80_percent_span_ev,
        fitted_scale_to_primary,
        ..
    } = features
    else {
        panic!("synthetic fixture must be valid");
    };
    assert_eq!(sample_pixels, 32_256);
    assert_eq!(populated_tiles, 60);
    assert_close(
        median_ev_error_after_tag_normalization,
        0.030_000_036_702_455_56,
        2e-14,
    );
    assert_close(central_80_percent_span_ev, 0.025_400_687_521_476_326, 2e-14);
    assert_close(
        median_absolute_deviation_ev,
        0.006_972_791_854_986_853,
        2e-14,
    );
    assert_eq!(fraction_within_0_35_ev, 1.0);
    assert_eq!(minimum_tile_fraction_within_0_35_ev, 1.0);
    assert_close(
        maximum_tile_central_80_percent_span_ev,
        0.005_730_775_122_791_317_5,
        2e-14,
    );
    assert_close(fitted_scale_to_primary, 4.084_048_606_727_8, 2e-13);
}

#[test]
fn radiometric_manifest_serializes_valid_as_a_boolean() {
    let features = RadiometricFeatures::Invalid {
        reason: "fixture".to_owned(),
        sample_pixels: 0,
        minimum_sample_pixels: Some(256),
        analysis_size: [900, 600],
        populated_tiles: None,
        minimum_populated_tiles: None,
    };
    let value = serde_json::to_value(features).expect("serialize radiometry");
    assert_eq!(value["valid"], false);
    assert_eq!(value["reason"], "fixture");
}

#[test]
fn merge_matches_numpy_float32_bits() {
    let mut primary = vec![
        0.0, 0.0, 0.0, 0.01, 0.02, 0.03, 0.2, 0.3, 0.4, 0.8, 0.9, 1.0, 0.04, 0.05, 0.06, 0.38, 0.4,
        0.42, 0.7, 0.6, 0.5, 1.2, 0.9, 0.7,
    ];
    let dark = [
        0.0, 0.0, 0.0, 0.003, 0.004, 0.005, 0.05, 0.06, 0.07, 0.2, 0.21, 0.22, 0.01, 0.015, 0.02,
        0.09, 0.1, 0.11, 0.18, 0.2, 0.22, 0.3, 0.25, 0.2,
    ];
    let bright = [
        0.0, 0.0, 0.0, 0.04, 0.05, 0.06, 0.8, 0.75, 0.7, 1.0, 1.0, 1.0, 0.2, 0.18, 0.16, 1.4, 1.3,
        1.2, 2.0, 1.8, 1.6, 4.0, 3.0, 2.0,
    ];
    merge_rows(
        &mut primary,
        &dark,
        &bright,
        [1.0, 4.011_277_941_854_888, 0.257_816_883_030_526_6],
    );
    let expected = [
        0,
        0,
        0,
        1_009_221_522,
        1_014_521_510,
        1_017_421_532,
        1_045_303_679,
        1_049_119_075,
        1_051_298_311,
        1_062_031_363,
        1_062_817_259,
        1_063_603_157,
        1_027_597_930,
        1_028_131_684,
        1_028_665_438,
        1_052_725_693,
        1_053_621_782,
        1_054_517_870,
        1_060_526_722,
        1_060_539_745,
        1_060_552_769,
        1_067_059_311,
        1_065_376_589,
        1_062_035_061,
    ];
    assert_eq!(
        primary
            .iter()
            .map(|value| value.to_bits())
            .collect::<Vec<_>>(),
        expected
    );
}

#[test]
fn primary_fallback_is_bit_exact_and_never_reads_auxiliaries() {
    let primary_reads = Arc::new(AtomicUsize::new(0));
    let dark_reads = Arc::new(AtomicUsize::new(0));
    let bright_reads = Arc::new(AtomicUsize::new(0));
    let values = vec![0.0_f32, -0.0, 0.1, 2.0, 0.4, 0.3];
    let mut source = MrawFusionRowSource::new(
        MockSource::new(values.clone(), Arc::clone(&primary_reads), false),
        MockSource::new(Vec::new(), Arc::clone(&dark_reads), true),
        MockSource::new(Vec::new(), Arc::clone(&bright_reads), true),
        FusionMode::PrimaryFallback,
        NeverCancel,
    )
    .expect("fallback source");
    let mut result = Vec::new();
    source.read_rows(0, 1, &mut result).expect("fallback read");
    assert_eq!(
        result
            .iter()
            .map(|value| value.to_bits())
            .collect::<Vec<_>>(),
        values
            .iter()
            .map(|value| value.to_bits())
            .collect::<Vec<_>>()
    );
    assert_eq!(primary_reads.load(Ordering::Relaxed), 1);
    assert_eq!(dark_reads.load(Ordering::Relaxed), 0);
    assert_eq!(bright_reads.load(Ordering::Relaxed), 0);
    assert_eq!(source.peak_rgb_tile_bytes(), 0);
}

#[test]
fn merge_reports_exact_three_tile_peak() {
    let reads = Arc::new(AtomicUsize::new(0));
    let source = || MockSource::new(vec![0.2; 12], Arc::clone(&reads), false);
    let mut merge = MrawFusionRowSource::new(
        source(),
        source(),
        source(),
        FusionMode::RegisteredMerge {
            fitted_scales_to_primary: [1.0, 4.0, 0.25],
        },
        NeverCancel,
    )
    .expect("merge source");
    let mut output = Vec::new();
    merge.read_rows(0, 2, &mut output).expect("merge rows");
    assert_eq!(merge.peak_rgb_tile_bytes(), 12 * 3 * 4);
}

#[test]
fn dxt50894_real_oracle_passes_all_eleven_static_checks() {
    let auxiliaries = fixture_auxiliaries(
        0.977_192_458_710_847,
        0.999_026_372_335_838_7,
        0.004_921_945_277_601_480_5,
        0.061_747_508_652_210_67,
        0.999_881_105_114_139_1,
        0.044_418_646_185_717_295,
        0.994_402_985_074_626_9,
        0.108_385_649_636_818_9,
        0.000_624_620_264_426_749_7,
        0.000_462_556_403_363_123_54,
        [4.011_277_941_854_888, 0.257_816_883_030_526_6],
    );
    let (checks, observed) = static_gate_decision(&auxiliaries, StaticGateThresholds::default());
    assert!(checks.all());
    assert_eq!(observed.minimum_phase_response, 0.977_192_458_710_847);
}

#[test]
fn dxt51946_real_oracle_rejects_motion_and_requires_exact_primary_fallback() {
    let auxiliaries = fixture_auxiliaries(
        0.699_380_818_684_895_9,
        0.909_782_200_294_806_3,
        0.044_922_579_079_866_41,
        1.349_273_301_305_555_8,
        0.599_580_157_047_056_8,
        0.130_369_454_094_528_21,
        0.118_852_459_016_393_44,
        4.027_274_417_005_658,
        0.004_320_672_559_028_57,
        0.006_626_338_232_308_626,
        [3.654_389_842_768_756_7, 0.256_042_701_224_790_2],
    );
    let (checks, _) = static_gate_decision(&auxiliaries, StaticGateThresholds::default());
    assert!(!checks.all());
    assert!(!checks.phase_response);
    assert!(!checks.ecc_correlation);
    assert!(!checks.radiometric_span);
    assert!(!checks.radiometric_consistent_fraction);
    assert!(!checks.radiometric_median);
    assert!(!checks.tile_radiometric_consistent_fraction);
    assert!(!checks.tile_radiometric_span);
}

#[test]
fn irreversible_dark_registration_failure_skips_warps_and_bright_loader() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let primary_path = directory.path().join("primary.f32");
    let dark_path = directory.path().join("dark.f32");
    write_constant_rgb_cache(&primary_path, 0, 0.0, 0.2);
    write_constant_rgb_cache(&dark_path, 1, -2.0, 0.05);
    let mut primary = FloatFrameReader::open(&primary_path).expect("primary cache");
    let loads = Arc::new(AtomicUsize::new(0));
    let warps = Arc::new(AtomicUsize::new(0));
    let backend = RejectingRegistrationBackend {
        warps: Arc::clone(&warps),
    };
    let paths = RegistrationScratchPaths::in_directory(directory.path());
    let outcome = analyze_and_register_triplet(
        &mut primary,
        [0.0, -2.0, 2.0],
        &paths,
        &backend,
        &NeverCancel,
        |frame_index| {
            loads.fetch_add(1, Ordering::Relaxed);
            assert_eq!(frame_index, 1, "bright loader must never run");
            FloatFrameReader::open(&dark_path)
        },
    )
    .expect("gate outcome");
    let TripletRegistration::Rejected(rejection) = outcome else {
        panic!("low phase response must reject fusion");
    };
    assert_eq!(rejection.frame_index, 1);
    assert!(rejection.failed_checks.contains(&"phase_response"));
    assert_eq!(loads.load(Ordering::Relaxed), 1);
    assert_eq!(warps.load(Ordering::Relaxed), 0);
    assert!(!paths.unit_support.exists());
    assert!(!paths.registered_dark.exists());
    assert!(!paths.bright_signal.exists());
}

fn assert_close(actual: f64, expected: f64, tolerance: f64) {
    assert!(
        (actual - expected).abs() <= tolerance,
        "actual {actual:.17e}, expected {expected:.17e}, tolerance {tolerance:.3e}"
    );
}

#[derive(Debug)]
struct MockSource {
    data: Vec<f32>,
    reads: Arc<AtomicUsize>,
    fail: bool,
}

impl MockSource {
    fn new(data: Vec<f32>, reads: Arc<AtomicUsize>, fail: bool) -> Self {
        Self { data, reads, fail }
    }
}

impl CacheRowSource for MockSource {
    fn dimensions(&self) -> [u32; 2] {
        [2, 2]
    }

    fn read_rows(
        &mut self,
        first_row: u32,
        row_count: u32,
        destination: &mut Vec<f32>,
    ) -> Result<(), PipelineIoError> {
        self.reads.fetch_add(1, Ordering::Relaxed);
        if self.fail {
            return Err(PipelineIoError::new("auxiliary must not be read"));
        }
        let row_samples = 6;
        let start = first_row as usize * row_samples;
        let end = start + row_count as usize * row_samples;
        destination.clear();
        destination.extend_from_slice(&self.data[start..end]);
        Ok(())
    }
}

#[derive(Debug)]
struct RejectingRegistrationBackend {
    warps: Arc<AtomicUsize>,
}

impl RegistrationBackend for RejectingRegistrationBackend {
    fn runtime(&self) -> RegistrationRuntime {
        RegistrationRuntime {
            library: "mock".to_owned(),
            version: "1".to_owned(),
            requested_threads: 1,
            reported_threads: 1,
            thread_limit_enforced: true,
            parallel_framework: "serial".to_owned(),
            opencl_enabled: false,
        }
    }

    fn resize_area(
        &self,
        source: &FloatFrameReader,
        destination_size: [u32; 2],
    ) -> HdrResult<Vec<f32>> {
        Ok(vec![
            0.0;
            destination_size[0] as usize
                * destination_size[1] as usize
                * source.info().channels.count()
        ])
    }

    fn register_small(
        &self,
        _template: &[f32],
        _moving: &[f32],
        _dimensions: [u32; 2],
    ) -> HdrResult<SmallRegistration> {
        Ok(SmallRegistration {
            method: RegistrationMethod::PhaseCorrelationTranslation,
            phase_shift: [0.0, 0.0],
            phase_response: 0.70,
            selected_warp: [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0]],
            inverse_map: true,
            ecc_correlation: Some(0.99),
            gradient_rmse_before: 0.01,
            gradient_rmse_after: 0.005,
        })
    }

    fn warp_rows(
        &self,
        _source: &FloatFrameReader,
        _affine: [[f32; 3]; 2],
        _inverse_map: bool,
        _border: WarpBorder,
        _first_row: u32,
        _row_count: u32,
        _destination: &mut Vec<f32>,
    ) -> HdrResult<()> {
        self.warps.fetch_add(1, Ordering::Relaxed);
        panic!("full-resolution warp must not run after registration gate failure");
    }
}

fn write_constant_rgb_cache(
    path: &std::path::Path,
    frame_index: u32,
    exposure_ev: f64,
    value: f32,
) {
    let info = FloatFrameInfo {
        width: 64,
        height: 64,
        channels: FrameChannels::Rgb,
        frame_index,
        exposure_ev,
    };
    let mut writer = FloatFrameWriter::create(path, info).expect("create fixture cache");
    let row = vec![value; 64 * 3];
    for _ in 0..64 {
        writer.write_rows(&row).expect("write fixture row");
    }
    drop(writer.finish().expect("finish fixture cache"));
}

#[allow(clippy::too_many_arguments)]
fn fixture_auxiliaries(
    phase: f64,
    ecc: f64,
    gradient: f64,
    span: f64,
    within: f64,
    absolute_median: f64,
    tile_within: f64,
    tile_span: f64,
    translation: f64,
    affine: f64,
    fitted: [f64; 2],
) -> [AuxiliaryAnalysis; 2] {
    std::array::from_fn(|index| AuxiliaryAnalysis {
        frame_index: index as u32 + 1,
        exposure_ev: if index == 0 { -2.0 } else { 2.0 },
        tag_scale_to_primary: if index == 0 { 4.0 } else { 0.25 },
        fitted_scale_to_primary: fitted[index],
        registration: RegistrationMetrics {
            method: RegistrationMethod::PhaseCorrelationThenGradientEccAffine,
            runtime: RegistrationRuntime {
                library: "opencv".to_owned(),
                version: "4.9.0".to_owned(),
                requested_threads: 1,
                reported_threads: 1,
                thread_limit_enforced: true,
                parallel_framework: "pthreads".to_owned(),
                opencl_enabled: false,
            },
            phase_shift_small_pixels: [0.0, 0.0],
            phase_response: phase,
            downsample_scale: 1.0,
            analysis_size: [900, 600],
            full_resolution_size: [2106, 1404],
            selected_warp_small: [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0]],
            selected_warp_full_resolution: [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0]],
            translation_fraction_of_long_edge: translation,
            affine_linear_deviation_from_identity: affine,
            valid_source_support_fraction: 0.999,
            inverse_map: true,
            ecc_correlation: Some(ecc),
            gradient_rmse_before: gradient * 2.0,
            gradient_rmse_after: gradient,
            improvement_fraction: Some(0.5),
        },
        radiometric: RadiometricFeatures::Valid {
            sample_pixels: 100_000,
            analysis_size: [900, 600],
            median_ev_error_after_tag_normalization: absolute_median,
            central_80_percent_span_ev: span,
            median_absolute_deviation_ev: absolute_median / 2.0,
            fraction_within_0_35_ev: within,
            populated_tiles: 96,
            minimum_tile_fraction_within_0_35_ev: tile_within,
            maximum_tile_central_80_percent_span_ev: tile_span,
            fitted_scale_to_primary: fitted[index],
        },
    })
}
