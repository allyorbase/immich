use std::env;
use std::fs;
use std::path::PathBuf;

use super::*;

const COLOR_MATRIX_1: [[i32; 3]; 3] = [
    [13_240, -8_203, 1_401],
    [-2_281, 9_572, 3_184],
    [329, 141, 6_790],
];
const COLOR_MATRIX_2: [[i32; 3]; 3] = [
    [11_809, -5_358, -1_141],
    [-4_248, 12_164, 2_343],
    [-514, 1_097, 5_848],
];
const FORWARD_MATRIX_1: [[i32; 3]; 3] =
    [[4_116, 4_388, 1_138], [1_488, 8_203, 310], [285, 25, 7_941]];
const FORWARD_MATRIX_2: [[i32; 3]; 3] =
    [[4_016, 4_015, 1_612], [2_150, 7_362, 489], [955, 26, 7_270]];

struct IfdEntry {
    tag: u16,
    value_type: u16,
    count: u32,
    data: Vec<u8>,
}

fn ascii_entry(tag: u16, value: &str) -> IfdEntry {
    let mut data = value.as_bytes().to_vec();
    data.push(0);
    IfdEntry {
        tag,
        value_type: 2,
        count: data.len() as u32,
        data,
    }
}

fn short_entry(tag: u16, value: u16) -> IfdEntry {
    IfdEntry {
        tag,
        value_type: 3,
        count: 1,
        data: value.to_le_bytes().to_vec(),
    }
}

fn matrix_entry(tag: u16, matrix: [[i32; 3]; 3]) -> IfdEntry {
    let mut data = Vec::with_capacity(72);
    for numerator in matrix.into_iter().flatten() {
        data.extend_from_slice(&numerator.to_le_bytes());
        data.extend_from_slice(&10_000_i32.to_le_bytes());
    }
    IfdEntry {
        tag,
        value_type: 10,
        count: 9,
        data,
    }
}

fn adobe_standard_bytes(model: &str) -> Vec<u8> {
    let mut entries = vec![
        ascii_entry(50_708, model),
        matrix_entry(50_721, COLOR_MATRIX_1),
        matrix_entry(50_722, COLOR_MATRIX_2),
        short_entry(50_778, 17),
        short_entry(50_779, 21),
        ascii_entry(50_936, "Adobe Standard"),
        matrix_entry(50_964, FORWARD_MATRIX_1),
        matrix_entry(50_965, FORWARD_MATRIX_2),
    ];
    entries.sort_by_key(|entry| entry.tag);
    let ifd_size = 2 + entries.len() * 12 + 4;
    let mut payload = vec![0_u8; 8 + ifd_size];
    payload[0..4].copy_from_slice(b"II*\0");
    payload[4..8].copy_from_slice(&8_u32.to_le_bytes());
    payload[8..10].copy_from_slice(&(entries.len() as u16).to_le_bytes());
    for (index, entry) in entries.into_iter().enumerate() {
        let position = 10 + index * 12;
        payload[position..position + 2].copy_from_slice(&entry.tag.to_le_bytes());
        payload[position + 2..position + 4].copy_from_slice(&entry.value_type.to_le_bytes());
        payload[position + 4..position + 8].copy_from_slice(&entry.count.to_le_bytes());
        if entry.data.len() <= 4 {
            payload[position + 8..position + 8 + entry.data.len()].copy_from_slice(&entry.data);
        } else {
            let offset = payload.len() as u32;
            payload[position + 8..position + 12].copy_from_slice(&offset.to_le_bytes());
            payload.extend_from_slice(&entry.data);
        }
    }
    payload
}

fn profile(model: &str) -> DcpProfile {
    DcpProfile::from_bytes(&adobe_standard_bytes(model)).expect("synthetic Adobe Standard DCP")
}

fn supported_profiles() -> [(FujiCamera, DcpProfile); 2] {
    [
        (FujiCamera::XT5, profile("Fujifilm X-T5")),
        (FujiCamera::X100Vi, profile("Fujifilm X100VI")),
    ]
}

fn assert_close(actual: f64, expected: f64, tolerance: f64) {
    assert!(
        (actual - expected).abs() <= tolerance,
        "expected {expected:.17e}, got {actual:.17e}, delta {:.3e}",
        (actual - expected).abs()
    );
}

fn ordered_f32(value: f32) -> i64 {
    let bits = i64::from(value.to_bits());
    if bits & 0x8000_0000 != 0 {
        0x8000_0000_i64 - (bits & 0x7fff_ffff)
    } else {
        0x8000_0000_i64 + bits
    }
}

fn assert_f32_ulp(actual: f32, expected_bits: u32, maximum_ulp: i64) {
    let expected = f32::from_bits(expected_bits);
    let distance = (ordered_f32(actual) - ordered_f32(expected)).abs();
    assert!(
        distance <= maximum_ulp,
        "expected {expected:?} ({expected_bits:#010x}), got {actual:?} ({:#010x}), {distance} ULP",
        actual.to_bits()
    );
}

#[test]
fn lightroom_external_control_axes_match_python_boundaries() {
    let temperature_positions = [
        (0.0, 2000.0),
        (23.0, 4300.0),
        (59.0, 7900.0),
        (69.5, 10_000.0),
        (83.5, 17_000.0),
        (100.0, 50_000.0),
    ];
    for (position, temperature) in temperature_positions {
        assert_eq!(
            lightroom_temperature_from_position(position).expect("valid position"),
            temperature
        );
        assert_eq!(
            lightroom_temperature_to_position(temperature).expect("valid temperature"),
            position
        );
    }
    for (position, tint) in [(0.0, -150.0), (50.0, 0.0), (100.0, 150.0)] {
        assert_eq!(lightroom_tint_from_position(position).unwrap(), tint);
        assert_eq!(lightroom_tint_to_position(tint).unwrap(), position);
    }
    for position in [-1.0, 101.0, f64::NAN, f64::INFINITY] {
        assert!(lightroom_temperature_from_position(position).is_err());
        assert!(lightroom_tint_from_position(position).is_err());
    }
}

#[test]
fn robertson_xy_projection_matches_broad_python_oracle() {
    // Generated by fuji_luts.white_balance.py. The f64 path uses the same
    // operation order, so these coordinate fixtures are intentionally tight.
    let fixtures = [
        (
            2000.0,
            -150.0,
            0.432_837_992_403_255_8,
            0.288_386_653_874_922,
        ),
        (
            2000.0,
            0.0,
            0.526_692_910_666_804_7,
            0.413_308_470_596_360_33,
        ),
        (
            2850.0,
            -40.0,
            0.428_056_895_911_734_35,
            0.369_222_177_926_628_65,
        ),
        (3200.0, 0.0, 0.422_700_451_232_211, 0.398_952_909_869_258_3),
        (
            5000.0,
            -150.0,
            0.337_096_832_658_289_66,
            0.262_110_148_633_971_5,
        ),
        (
            5000.0,
            0.0,
            0.345_104_141_728_513_34,
            0.351_622_521_600_975_1,
        ),
        (
            5000.0,
            150.0,
            0.356_951_385_470_571_54,
            0.484_060_883_998_354_9,
        ),
        (
            5500.0,
            10.0,
            0.332_455_938_530_443_9,
            0.347_453_777_844_953_46,
        ),
        (
            6500.0,
            0.0,
            0.313_527_922_934_049_4,
            0.323_534_082_050_986_05,
        ),
        (
            10_000.0,
            75.0,
            0.264_474_255_336_359_54,
            0.319_542_424_633_115_3,
        ),
        (
            17_000.0,
            -75.0,
            0.278_646_529_824_529_8,
            0.242_086_125_182_475_9,
        ),
        (
            50_000.0,
            150.0,
            0.198_120_255_038_802_12,
            0.279_399_647_063_730_7,
        ),
    ];
    for (temperature, tint, expected_x, expected_y) in fixtures {
        let xy = temperature_tint_to_xy(temperature, tint).expect("valid white point");
        assert_close(xy.x, expected_x, 3.0e-15);
        assert_close(xy.y, expected_y, 3.0e-15);
        let (round_trip_temperature, round_trip_tint) =
            xy_to_temperature_tint(xy).expect("project white point");
        // The Robertson table itself is piecewise-linear. Its documented
        // forward/reverse round trip is not exact around table knots.
        assert!((round_trip_temperature - temperature).abs() <= 0.21);
        assert!((round_trip_tint - tint).abs() <= 0.001);
    }
}

#[test]
fn both_camera_profiles_match_python_camera_neutral_fixtures() {
    let fixtures = [
        (
            2000.0,
            -150.0,
            [1.0, 0.765_011_256_824_902_1, 0.604_285_021_984_088_1],
        ),
        (
            2850.0,
            0.0,
            [0.773_968_639_657_892_1, 1.0, 0.359_508_764_054_640_33],
        ),
        (
            5000.0,
            0.0,
            [0.500_783_380_672_264_5, 1.0, 0.585_073_359_496_275_8],
        ),
        (
            6500.0,
            25.0,
            [0.376_848_577_514_055_9, 1.0, 0.634_291_643_083_274_6],
        ),
        (
            10_000.0,
            -75.0,
            [0.493_230_766_523_721, 1.0, 0.934_467_312_251_223_7],
        ),
        (
            50_000.0,
            150.0,
            [0.060_354_666_651_778_43, 1.0, 0.872_911_473_956_272_4],
        ),
    ];
    for (expected_camera, profile) in supported_profiles() {
        assert_eq!(FujiCamera::from_profile(&profile).unwrap(), expected_camera);
        for (temperature, tint, expected) in fixtures {
            let neutral = camera_neutral_for_white(&profile, temperature, tint).unwrap();
            for channel in 0..3 {
                assert_close(neutral[channel], expected[channel], 8.0e-15);
            }
            let xy = camera_neutral_to_xy(&profile, neutral).unwrap();
            let (resolved_temperature, resolved_tint) = xy_to_temperature_tint(xy).unwrap();
            assert!((resolved_temperature - temperature).abs() <= 0.21);
            assert!((resolved_tint - tint).abs() <= 0.001);
        }
    }
}

#[test]
fn libraw_multiplier_resolution_matches_python_and_preserves_green() {
    struct Fixture {
        current: [f32; 4],
        temperature: Option<f64>,
        tint: Option<f64>,
        expected: [f32; 4],
        as_shot: [f64; 2],
    }
    let fixtures = [
        Fixture {
            current: [2.0, 1.0, 1.5, 0.0],
            temperature: None,
            tint: None,
            expected: [1.999_996_5, 1.0, 1.500_001_9, 0.0],
            as_shot: [5_551.990_155_162_121, -20.713_579_960_560_97],
        },
        Fixture {
            current: [2.0, 1.0, 1.5, 0.0],
            temperature: Some(2000.0),
            tint: Some(-150.0),
            expected: [0.765_011_25, 1.0, 1.265_977_5, 0.0],
            as_shot: [5_551.990_155_162_121, -20.713_579_960_560_97],
        },
        Fixture {
            current: [2.0, 1.0, 1.5, 0.0],
            temperature: Some(5000.0),
            tint: None,
            expected: [1.867_033_5, 1.0, 1.585_879_4, 0.0],
            as_shot: [5_551.990_155_162_121, -20.713_579_960_560_97],
        },
        Fixture {
            current: [2.0, 1.0, 1.5, 0.0],
            temperature: None,
            tint: Some(75.0),
            expected: [2.887_086_9, 1.0, 2.087_551_4, 0.0],
            as_shot: [5_551.990_155_162_121, -20.713_579_960_560_97],
        },
        Fixture {
            current: [1.934_570_3, 1.0, 1.509_765_6, 0.0],
            temperature: Some(6500.0),
            tint: Some(25.0),
            expected: [2.653_585_7, 1.0, 1.576_561_8, 0.0],
            as_shot: [5_366.847_910_369_669, -23.938_326_468_511_026],
        },
        Fixture {
            current: [2.25, 1.25, 1.75, 1.25],
            temperature: Some(50_000.0),
            tint: Some(150.0),
            expected: [20.710_909, 1.25, 1.431_989_4, 1.25],
            as_shot: [5_394.621_168_244_535, -47.501_741_230_318_01],
        },
    ];
    for (_, profile) in supported_profiles() {
        for fixture in &fixtures {
            let resolution = resolve_camera_white_balance(
                &profile,
                fixture.current,
                fixture.temperature,
                fixture.tint,
            )
            .unwrap();
            // Python ultimately crosses LibRaw's float API. Compare those
            // rounded f32 values exactly, not the unobservable f64 temporaries.
            assert_eq!(resolution.libraw_user_multipliers, fixture.expected);
            assert_eq!(resolution.libraw_user_multipliers[1], fixture.current[1]);
            assert_eq!(resolution.libraw_user_multipliers[3], fixture.current[3]);
            assert_close(resolution.as_shot.temperature, fixture.as_shot[0], 1.0e-8);
            assert_close(resolution.as_shot.tint, fixture.as_shot[1], 1.0e-8);
            assert_eq!(resolution.requested_temperature, fixture.temperature);
            assert_eq!(resolution.requested_tint, fixture.tint);
        }
    }
}

#[test]
fn relative_forward_matrix_and_tile_match_python_float32_oracle() {
    let expected_matrix = [
        [
            0.945_845_074_066_346_8,
            -0.001_574_864_900_669_957_3,
            0.055_729_790_834_323_084,
        ],
        [
            0.160_155_993_873_985_77,
            0.857_256_843_775_100_3,
            -0.017_412_837_649_086_025,
        ],
        [
            0.126_180_049_918_013_46,
            -0.047_803_358_734_796_04,
            0.921_623_308_816_782_4,
        ],
    ];
    let expected_bits = [
        0,
        0,
        0,
        1_043_878_380,
        1_043_878_380,
        1_043_878_380,
        1_047_443_397,
        1_052_300_665,
        1_061_048_406,
        1_026_524_062,
        1_064_835_816,
        1_074_723_611,
    ];
    for (_, profile) in supported_profiles() {
        let from = temperature_tint_to_xy(5000.0, 0.0).unwrap();
        let to = temperature_tint_to_xy(2000.0, -150.0).unwrap();
        let correction = relative_forward_matrix_correction(&profile, from, to).unwrap();
        for row in 0..3 {
            assert_close(correction[row].iter().sum(), 1.0, 3.0e-16);
            for column in 0..3 {
                // Rust's closed-form 3x3 inverse and NumPy/LAPACK differ only
                // in final f64 rounding; both produce the same f32 tile within
                // one ULP, the actual renderer precision.
                assert_close(
                    correction[row][column],
                    expected_matrix[row][column],
                    8.0e-16,
                );
            }
        }
        let mut tile = [
            0.0, 0.0, 0.0, 0.18, 0.18, 0.18, 0.2, 0.4, 0.8, -0.1, 1.2, 2.5,
        ];
        apply_forward_matrix_correction_in_place(&mut tile, correction).unwrap();
        for (actual, expected) in tile.into_iter().zip(expected_bits) {
            assert_f32_ulp(actual, expected, 1);
        }
    }
}

#[test]
fn correction_is_transactional_and_accepts_scene_linear_headroom() {
    let profile = profile("Fujifilm X-T5");
    let correction = relative_forward_matrix_correction(
        &profile,
        temperature_tint_to_xy(5000.0, 0.0).unwrap(),
        temperature_tint_to_xy(6500.0, 25.0).unwrap(),
    )
    .unwrap();
    let mut headroom = [-0.25, 0.5, 4.0];
    apply_forward_matrix_correction_in_place(&mut headroom, correction).unwrap();
    assert!(headroom.iter().all(|value| value.is_finite()));

    let original = [0.2, 0.3, 0.4, f32::NAN, 0.5, 0.6];
    let mut invalid = original;
    assert!(matches!(
        apply_forward_matrix_correction_in_place(&mut invalid, correction),
        Err(WhiteBalanceError::NonFiniteTileValue {
            pixel: 1,
            channel: 0
        })
    ));
    assert_eq!(invalid[0..3], original[0..3]);
    assert!(invalid[3].is_nan());
    assert_eq!(invalid[4..], original[4..]);

    let mut incomplete = [0.1, 0.2];
    assert!(matches!(
        apply_forward_matrix_correction_in_place(&mut incomplete, correction),
        Err(WhiteBalanceError::InvalidTileLength(2))
    ));
}

#[test]
fn optional_real_adobe_standard_profiles_match_the_embedded_python_oracle() {
    let Some(root) = env::var_os("FUJI_PROFILE_ROOT").map(PathBuf::from) else {
        return;
    };
    let fixtures = [
        ("adobe-standard.dcp", "Fujifilm X-T5", FujiCamera::XT5),
        (
            "adobe-standard-x100vi.dcp",
            "Fujifilm X100VI",
            FujiCamera::X100Vi,
        ),
    ];
    for (filename, model, camera) in fixtures {
        let bytes = fs::read(root.join("dcp").join(filename)).expect("read Adobe Standard DCP");
        let profile = DcpProfile::from_bytes(&bytes).expect("parse Adobe Standard DCP");
        assert_eq!(profile.unique_camera_model(), Some(model));
        assert_eq!(profile.profile_name(), Some("Adobe Standard"));
        let resolved = resolve_camera_white_balance(
            &profile,
            [1.934_570_3, 1.0, 1.509_765_6, 0.0],
            Some(6500.0),
            Some(25.0),
        )
        .expect("resolve actual profile");
        assert_eq!(resolved.camera, camera);
        assert_eq!(
            resolved.libraw_user_multipliers,
            [2.653_585_7, 1.0, 1.576_561_8, 0.0]
        );
    }
}

#[test]
fn invalid_inputs_and_unsupported_profiles_fail_before_use() {
    let unsupported_profile = profile("Fujifilm GFX100 II");
    assert!(matches!(
        camera_neutral_for_white(&unsupported_profile, 5000.0, 0.0),
        Err(WhiteBalanceError::UnsupportedCamera(_))
    ));
    let profile = profile("Fujifilm X-T5");
    for neutral in [[0.0, 1.0, 1.0], [f64::NAN, 1.0, 1.0], [-1.0, 1.0, 1.0]] {
        assert!(matches!(
            camera_neutral_to_xy(&profile, neutral),
            Err(WhiteBalanceError::InvalidCameraNeutral)
        ));
    }
    for multipliers in [
        [0.0, 1.0, 1.0, 0.0],
        [1.0, f32::NAN, 1.0, 0.0],
        [1.0, 1.0, 1.0, -1.0],
    ] {
        assert!(matches!(
            resolve_camera_white_balance(&profile, multipliers, None, None),
            Err(WhiteBalanceError::InvalidCameraMultipliers)
        ));
    }
}
