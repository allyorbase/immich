use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};

use super::geometry::explicit_geometry_scale;
use super::*;

fn rational(numerator: i32, denominator: i32) -> SignedRational {
    SignedRational::new(numerator, denominator).expect("valid rational")
}

fn fixture() -> Vec<f32> {
    let mut result = Vec::with_capacity(4 * 6 * 3);
    for y in 0..4 {
        for x in 0..6 {
            result.extend_from_slice(&[
                (x + 10 * y) as f32,
                (100 + 2 * x + y) as f32,
                (200 + x + 3 * y) as f32,
            ]);
        }
    }
    result
}

fn orient_rgb(
    native: &[f32],
    native_width: u32,
    native_height: u32,
    orientation: DecodedOrientation,
) -> (Vec<f32>, u32, u32) {
    let [width, height] = match orientation {
        DecodedOrientation::Native | DecodedOrientation::Rotate180 => [native_width, native_height],
        DecodedOrientation::Rotate90Cw | DecodedOrientation::Rotate90Ccw => {
            [native_height, native_width]
        }
    };
    let mut oriented = vec![0.0_f32; native.len()];
    for native_y in 0..native_height {
        for native_x in 0..native_width {
            let (oriented_x, oriented_y) = orientation.native_index_to_oriented(
                native_x,
                native_y,
                native_width,
                native_height,
            );
            let source = (native_y as usize * native_width as usize + native_x as usize) * 3;
            let destination = (oriented_y as usize * width as usize + oriented_x as usize) * 3;
            oriented[destination..destination + 3].copy_from_slice(&native[source..source + 3]);
        }
    }
    (oriented, width, height)
}

fn oracle_warp() -> FujiLensWarp {
    let distortion = OddRadialPolynomial::new([0.92, 0.01, 0.0, 0.0]).unwrap();
    FujiLensWarp::new_resolved(
        [12, 8],
        [6.0, 3.0],
        2.0 / f64::hypot(12.0, 8.0),
        1.0,
        1.0,
        1.0,
        distortion,
        OddRadialPolynomial::new([0.85, 0.02, 0.0, 0.0]).unwrap(),
        distortion,
        OddRadialPolynomial::identity(),
    )
    .unwrap()
}

fn oracle_vignette() -> FujiVignetteModel {
    FujiVignetteModel::new(
        10,
        vec![rational(0, 1), rational(1, 1)],
        vec![rational(100, 1), rational(50, 1)],
        [5, -5],
        [12, 8],
        1,
    )
    .unwrap()
}

fn run_plan(
    mut source: Vec<f32>,
    width: u32,
    height: u32,
    orientation: DecodedOrientation,
    vignette: Option<&FujiVignetteModel>,
) -> Vec<f32> {
    let plan = LensCorrectionPlan::from_resolved(
        width,
        height,
        orientation,
        vignette,
        Some(oracle_warp()),
    )
    .unwrap();
    let row_samples = width as usize * 3;
    if vignette.is_some() {
        for row in 0..height {
            let start = row as usize * row_samples;
            plan.apply_vignette_row_in_place(row, &mut source[start..start + row_samples])
                .unwrap();
        }
    }
    let mut output = vec![0.0_f32; source.len()];
    for row in 0..height {
        let start = row as usize * row_samples;
        plan.remap_row(&source, row, &mut output[start..start + row_samples])
            .unwrap();
    }
    output
}

fn assert_bits(actual: &[f32], expected: &[u32]) {
    assert_eq!(actual.len(), expected.len());
    let differences = actual
        .iter()
        .zip(expected)
        .filter(|(actual, expected)| actual.to_bits() != **expected)
        .count();
    if differences != 0 {
        for (index, (actual, expected)) in actual.iter().zip(expected).enumerate() {
            if actual.to_bits() != *expected {
                eprintln!(
                    "{index}: actual={:#010x} {:?}, expected={:#010x} {:?}, ulp={}",
                    actual.to_bits(),
                    actual,
                    expected,
                    f32::from_bits(*expected),
                    i64::from(actual.to_bits()) - i64::from(*expected)
                );
            }
        }
    }
    assert_eq!(differences, 0, "{differences} float codes differ");
}

#[test]
fn odd_fit_and_xt5_geometry_match_python_oracle() {
    let known = OddRadialPolynomial::new([1.01, -0.02, 0.003, -0.0004]).unwrap();
    let inputs = (1..=12)
        .map(|value| value as f64 / 10.0)
        .collect::<Vec<_>>();
    let outputs = inputs
        .iter()
        .map(|radius| known.evaluate(*radius))
        .collect::<Vec<_>>();
    let fitted = OddRadialPolynomial::fit(&inputs, &outputs).unwrap();
    for (actual, expected) in fitted.coefficients().into_iter().zip(known.coefficients()) {
        assert!((actual - expected).abs() <= 2.0e-13);
    }

    let radii = [502, 710, 870, 1004, 1123, 1230, 1328, 1420, 1506]
        .into_iter()
        .map(|value| rational(value, 1420))
        .collect();
    let distortion = [
        10842, 21684, 32631, 43473, 53684, 63263, 72947, 82526, 92105,
    ]
    .into_iter()
    .map(|value| rational(value, 65_536))
    .collect();
    let table = FujiDistortionTable::new(rational(4643, 9), radii, distortion).unwrap();
    let model = FujiLensGeometryModel::new(Some(table), None, [0, 0], [7728, 5152]).unwrap();
    let warp = model.build_warp().unwrap();
    assert_eq!(warp.geometry_scale(), 0.9875335693359375);
    let expected = [
        0.9872893485775927,
        0.014607314842067272,
        -0.002918777645994292,
        0.0009966197227734626,
    ];
    for (actual, expected) in warp
        .distortion_polynomial()
        .coefficients()
        .into_iter()
        .zip(expected)
    {
        assert!((actual - expected).abs() <= 2.0e-13);
    }
}

#[test]
fn vignette_piecewise_and_pixel_centers_match_python() {
    let model = FujiVignetteModel::new(
        100,
        vec![rational(1, 2), rational(1, 1)],
        vec![rational(80, 1), rational(50, 1)],
        [10, -20],
        [200, 100],
        1,
    )
    .unwrap();
    let expected = [1.0, 0.9, 0.8, 0.65, 0.5, 0.5];
    for (radius, expected) in [0.0, 25.0, 50.0, 75.0, 100.0, 200.0]
        .into_iter()
        .zip(expected)
    {
        assert!((model.transmission_at_radius_pixels(radius) - expected).abs() <= 1.0e-15);
    }
    assert_eq!(model.center_offset_pixels(), [1.0, -2.0]);
    assert_eq!(model.active_center_pixels(), [101.0, 48.0]);
    assert_eq!(model.gain_at_squared_radius_pixels(-1.0), 1.0);
}

#[test]
fn cubic_radial_remap_is_bit_exact_to_python_opencv() {
    const EXPECTED: &[u32] = &[
        0x3fbce881, 0x42c8b5cb, 0x43480000, 0x402e0e00, 0x42ccce1d, 0x43490000, 0x4065ae01,
        0x42d07e5b, 0x434a0000, 0x408c12bf, 0x42d3f592, 0x434b0000, 0x40a60100, 0x42d7a0c2,
        0x434c0000, 0x40c5c880, 0x42dbab20, 0x434d0000, 0x412bfb41, 0x42cac1f1, 0x434b0000,
        0x413c053f, 0x42cec145, 0x434c0000, 0x4149ed3f, 0x42d27185, 0x434d0000, 0x41568b1f,
        0x42d5e8bb, 0x434e0000, 0x41638241, 0x42d993ec, 0x434f0000, 0x41736600, 0x42dd9e4a,
        0x43500000, 0x41981821, 0x42cc648f, 0x434e0000, 0x41a01d21, 0x42d07cdf, 0x434f0000,
        0x41a40c00, 0x42d42d20, 0x43500000, 0x41aa5af0, 0x42d7a457, 0x43510000, 0x41b0d680,
        0x42db4f87, 0x43520000, 0x41bbcd80, 0x42df59e6, 0x43530000, 0x41e50568, 0x42ce6171,
        0x43510000, 0x41eb1000, 0x42d279c1, 0x43520000, 0x41f1b6b1, 0x42d629fe, 0x43530000,
        0x41f852f1, 0x42d9a138, 0x43540000, 0x41fece81, 0x42dd4c68, 0x43550000, 0x42036030,
        0x42e156c6, 0x43560000,
    ];
    assert_bits(
        &run_plan(fixture(), 6, 4, DecodedOrientation::Native, None),
        EXPECTED,
    );
}

#[test]
fn combined_vignette_then_remap_is_bit_exact_to_python() {
    const EXPECTED: &[u32] = &[
        0x3ff9eb4a, 0x430cf5c8, 0x438f4838, 0x405015da, 0x42ff6f84, 0x438008f3, 0x407f7bff,
        0x42f17598, 0x436c78a9, 0x4098dac6, 0x42f0d9be, 0x4368a881, 0x40bff10e, 0x4300eeb3,
        0x4377ce6f, 0x40ffa2c9, 0x4311a088, 0x438a06df, 0x41648baf, 0x43090466, 0x438c3826,
        0x415c337d, 0x42f5d54e, 0x4377ce6f, 0x41586592, 0x42e29572, 0x435e9910, 0x415e5710,
        0x42dd2e47, 0x43558cd6, 0x417d674f, 0x42f56930, 0x436d3e1c, 0x4198eab8, 0x430d2fef,
        0x43866f09, 0x41cb776a, 0x430bf68b, 0x43901096, 0x41bd6e88, 0x42fb86c0, 0x437fae16,
        0x41b2dc25, 0x42ea8005, 0x4368adeb, 0x41b5b702, 0x42e82572, 0x4362f0f8, 0x41c79538,
        0x42fc2d33, 0x4375d627, 0x41edc557, 0x430ff057, 0x438a4d0b, 0x4222b0f5, 0x4315c1a0,
        0x439b090c, 0x4215e0a0, 0x4308a70c, 0x438b8855, 0x4211eadc, 0x430274b7, 0x43824f73,
        0x4213eddb, 0x4302adcb, 0x4380c31c, 0x421d10c8, 0x430a747e, 0x4387adc8, 0x42314a03,
        0x431ad034, 0x4395a8d7,
    ];
    let vignette = oracle_vignette();
    assert_bits(
        &run_plan(fixture(), 6, 4, DecodedOrientation::Native, Some(&vignette)),
        EXPECTED,
    );
}

#[test]
fn rgb16_direct_rows_match_materialized_f32_stage() {
    let source_u16 = (0..4 * 6 * 3)
        .map(|index| ((index * 887 + 31) % 65_536) as u16)
        .collect::<Vec<_>>();
    let scale = 1.0_f32 / 65_535.0;
    let source_f32 = source_u16
        .iter()
        .map(|value| *value as f32 * scale)
        .collect::<Vec<_>>();
    let vignette = oracle_vignette();
    let materialized = run_plan(
        source_f32,
        6,
        4,
        DecodedOrientation::Native,
        Some(&vignette),
    );
    let plan = LensCorrectionPlan::from_resolved(
        6,
        4,
        DecodedOrientation::Native,
        Some(&vignette),
        Some(oracle_warp()),
    )
    .unwrap();
    let mut direct = vec![0.0_f32; source_u16.len()];
    for row in 0..4 {
        let start = row as usize * 18;
        plan.correct_rgb16_row(&source_u16, scale, row, &mut direct[start..start + 18])
            .unwrap();
    }
    assert_eq!(
        direct
            .iter()
            .map(|value| value.to_bits())
            .collect::<Vec<_>>(),
        materialized
            .iter()
            .map(|value| value.to_bits())
            .collect::<Vec<_>>()
    );
}

#[test]
fn every_decoded_orientation_matches_rotate_correct_rotate_back_semantics() {
    let native = fixture();
    let vignette = oracle_vignette();
    let native_result = run_plan(
        native.clone(),
        6,
        4,
        DecodedOrientation::Native,
        Some(&vignette),
    );
    for orientation in [
        DecodedOrientation::Native,
        DecodedOrientation::Rotate90Cw,
        DecodedOrientation::Rotate180,
        DecodedOrientation::Rotate90Ccw,
    ] {
        let (oriented_source, width, height) = orient_rgb(&native, 6, 4, orientation);
        let (oriented_expected, _, _) = orient_rgb(&native_result, 6, 4, orientation);
        let actual = run_plan(oriented_source, width, height, orientation, Some(&vignette));
        assert_eq!(
            actual
                .iter()
                .map(|value| value.to_bits())
                .collect::<Vec<_>>(),
            oriented_expected
                .iter()
                .map(|value| value.to_bits())
                .collect::<Vec<_>>()
        );
    }
}

#[test]
fn cancellation_abandons_owned_partial_work_between_rows() {
    let vignette = oracle_vignette();
    let models = FujiLensModels::from_parts(None, Some(vignette), 1, "X-T5").unwrap();
    let cancellation_checks = AtomicUsize::new(0);
    let cancellation = || cancellation_checks.fetch_add(1, Ordering::SeqCst) >= 1;
    let error = apply_default_lens_corrections(
        fixture(),
        6,
        4,
        &models,
        LensCorrectionOptions::default(),
        &cancellation,
    )
    .unwrap_err();
    assert!(matches!(error, LensError::Cancelled));
    assert_eq!(cancellation_checks.load(Ordering::SeqCst), 2);
}

#[test]
fn real_raf_metadata_parser_is_opt_in() {
    let Some(path) = std::env::var_os("FUJI_TEST_RAF") else {
        return;
    };
    let models = read_fuji_lens_models(Path::new(&path)).expect("parse real RAF lens tables");
    assert!(!models.is_empty());
    assert!(models.geometry().is_some());
    assert!(models.vignette().is_some());
    assert!(models.camera_model().starts_with('X'));
}

#[test]
fn explicit_scale_handles_contraction_and_expansion() {
    let contraction = OddRadialPolynomial::new([1.02, 0.0, 0.0, 0.0]).unwrap();
    let expansion = OddRadialPolynomial::new([0.9, 0.0, 0.0, 0.0]).unwrap();
    assert!(explicit_geometry_scale(contraction, [0, 0, 10, 20]).unwrap() < 1.0);
    assert!(explicit_geometry_scale(expansion, [10, 20, 30, 30]).unwrap() > 1.0);
}
