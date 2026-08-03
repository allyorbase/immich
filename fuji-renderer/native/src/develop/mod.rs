//! Lightroom-PV2012-compatible pointwise develop controls.
//!
//! All public transforms operate in place on interleaved, normalized linear
//! ProPhoto/D50 RGB `f32` tiles. Calculations use `f64`, matching NumPy's
//! working dtype, and cast back to `f32` at the same stage boundaries as the
//! Python renderer. No transform allocates storage proportional to the tile.

mod tone_tables;

use std::fmt;

use serde::{Deserialize, Serialize};

use tone_tables::*;

const DISTRIBUTION_EPSILON: f64 = 1.0 / 4096.0;
const PLUS_WHITES_Q99_NEUTRAL_LOG2: f64 = -0.55;
const PLUS_WHITES_MAX_COMPATIBILITY_EV: f64 = 1.85;
const PLUS_WHITES_COMPATIBILITY_POWER: f64 = 2.5;

const YCC_RED: f64 = 0.288_085_937_5;
const YCC_GREEN: f64 = 0.711_914_062_5;
const YCC_RED_INVERSE: f64 = 1.423_828_125;
const YCC_GREEN_INVERSE: f64 = 0.576_171_875;
const YCC_BLUE_INVERSE: f64 = 4.0;

const PROPHOTO_TO_SRGB: [[f64; 3]; 3] = [
    [
        2.034_289_455_890_549_5,
        -0.727_308_148_688_450_7,
        -0.306_981_307_202_098_65,
    ],
    [
        -0.228_924_753_291_997_02,
        1.231_716_583_507_363_3,
        -0.002_791_830_215_366_489_3,
    ],
    [
        -0.008_469_443_904_531_193,
        -0.153_326_000_548_656_42,
        1.161_795_444_453_187_7,
    ],
];

/// Public develop settings in the same units accepted by Lightroom.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DevelopSettings {
    pub exposure: f64,
    pub contrast: f64,
    pub highlights: f64,
    pub shadows: f64,
    pub whites: f64,
    pub blacks: f64,
    pub vibrance: f64,
    pub saturation: f64,
}

impl Default for DevelopSettings {
    fn default() -> Self {
        Self {
            exposure: 0.0,
            contrast: 0.0,
            highlights: 0.0,
            shadows: 0.0,
            whites: 0.0,
            blacks: 0.0,
            vibrance: 0.0,
            saturation: 0.0,
        }
    }
}

impl DevelopSettings {
    pub fn validate(self) -> Result<(), DevelopError> {
        validate_control("exposure", self.exposure, -5.0, 5.0)?;
        for (name, value) in [
            ("contrast", self.contrast),
            ("highlights", self.highlights),
            ("shadows", self.shadows),
            ("whites", self.whites),
            ("blacks", self.blacks),
            ("vibrance", self.vibrance),
            ("saturation", self.saturation),
        ] {
            validate_control(name, value, -100.0, 100.0)?;
        }
        Ok(())
    }

    pub fn has_tone_adjustment(self) -> bool {
        self.exposure != 0.0
            || self.contrast != 0.0
            || self.highlights != 0.0
            || self.shadows != 0.0
            || self.whites != 0.0
            || self.blacks != 0.0
    }

    pub fn has_color_adjustment(self) -> bool {
        self.vibrance != 0.0 || self.saturation != 0.0
    }
}

/// RAW-wide log-luminance quantiles measured before the tone controls.
///
/// The renderer cache computes this descriptor once. Passing it into every
/// tile keeps positive Exposure and positive Whites exact without an
/// image-sized temporary allocation in a worker.
#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Pv2012ImageStatistics {
    pub q0001_log2: f64,
    pub q001_log2: f64,
    pub q005_log2: f64,
    pub q01_log2: f64,
    pub q99_log2: f64,
    pub q995_log2: f64,
    pub q999_log2: f64,
    pub q9999_log2: f64,
    pub included_sample_count: u64,
}

impl Pv2012ImageStatistics {
    pub fn validate(self) -> Result<(), DevelopError> {
        for value in [
            self.q0001_log2,
            self.q001_log2,
            self.q005_log2,
            self.q01_log2,
            self.q99_log2,
            self.q995_log2,
            self.q999_log2,
            self.q9999_log2,
        ] {
            if !value.is_finite() {
                return Err(DevelopError::InvalidStatistics);
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum DevelopError {
    InvalidBufferLength(usize),
    NonFiniteInput {
        pixel: usize,
        channel: usize,
    },
    InvalidControl {
        name: &'static str,
        value: f64,
        minimum: f64,
        maximum: f64,
    },
    InvalidStatistics,
    InconsistentStatisticsSource,
    MissingImageStatistics,
}

impl fmt::Display for DevelopError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidBufferLength(length) => write!(
                formatter,
                "interleaved RGB buffer length {length} is not divisible by three"
            ),
            Self::NonFiniteInput { pixel, channel } => {
                write!(formatter, "pixel {pixel}, channel {channel} is not finite")
            }
            Self::InvalidControl {
                name,
                value,
                minimum,
                maximum,
            } => write!(
                formatter,
                "{name} value {value} is outside [{minimum}, {maximum}]"
            ),
            Self::InvalidStatistics => {
                formatter.write_str("PV2012 image statistics contain a non-finite value")
            }
            Self::InconsistentStatisticsSource => {
                formatter.write_str("PV2012 statistics source changed between ordered radix passes")
            }
            Self::MissingImageStatistics => formatter.write_str(
                "positive Exposure or positive Whites requires pre-tone image statistics",
            ),
        }
    }
}

impl std::error::Error for DevelopError {}

/// Apply Contrast, Highlights, Shadows, then Blacks in Python operation order.
pub fn apply_tone_controls_in_place(
    rgb: &mut [f32],
    settings: DevelopSettings,
) -> Result<(), DevelopError> {
    validate_inputs(rgb, settings)?;
    if settings.contrast == 0.0
        && settings.highlights == 0.0
        && settings.shadows == 0.0
        && settings.blacks == 0.0
    {
        return Ok(());
    }
    let tone_controls = PreparedToneControls::new(settings);
    for pixel in rgb.chunks_exact_mut(3) {
        pixel.copy_from_slice(&tone_controls.apply(pixel_array(pixel)));
    }
    Ok(())
}

/// Apply bounded Exposure and Whites using a cache-owned image descriptor.
pub fn apply_exposure_controls_in_place(
    rgb: &mut [f32],
    settings: DevelopSettings,
    profile_baseline_exposure_ev: f64,
    image_statistics: Option<&Pv2012ImageStatistics>,
) -> Result<(), DevelopError> {
    validate_inputs(rgb, settings)?;
    validate_control(
        "profile_baseline_exposure_ev",
        profile_baseline_exposure_ev,
        -8.0,
        8.0,
    )?;
    if let Some(statistics) = image_statistics {
        statistics.validate()?;
    }
    let total_exposure = settings.exposure + profile_baseline_exposure_ev;
    if total_exposure == 0.0 && settings.whites == 0.0 {
        return Ok(());
    }
    let statistics = exposure_statistics(total_exposure, settings.whites, image_statistics)?;
    for pixel in rgb.chunks_exact_mut(3) {
        pixel.copy_from_slice(&exposure_pixel(
            pixel_array(pixel),
            settings.whites,
            total_exposure,
            statistics,
        ));
    }
    Ok(())
}

/// Apply global Saturation in Camera Raw's bounded YCC stage.
pub fn apply_saturation_in_place(
    rgb: &mut [f32],
    settings: DevelopSettings,
) -> Result<(), DevelopError> {
    validate_inputs(rgb, settings)?;
    if settings.saturation == 0.0 {
        return Ok(());
    }
    for pixel in rgb.chunks_exact_mut(3) {
        pixel.copy_from_slice(&saturation_pixel(pixel_array(pixel), settings.saturation));
    }
    Ok(())
}

/// Apply Vibrance at its post-profile checkpoint.
pub fn apply_vibrance_in_place(
    rgb: &mut [f32],
    settings: DevelopSettings,
) -> Result<(), DevelopError> {
    validate_inputs(rgb, settings)?;
    if settings.vibrance == 0.0 {
        return Ok(());
    }
    for pixel in rgb.chunks_exact_mut(3) {
        pixel.copy_from_slice(&vibrance_pixel(pixel_array(pixel), settings.vibrance));
    }
    Ok(())
}

/// Fuse all pre-profile pointwise controls while preserving Python's `f32`
/// casts between the tone, exposure, and saturation stages.
pub fn apply_pre_profile_in_place(
    rgb: &mut [f32],
    settings: DevelopSettings,
    profile_baseline_exposure_ev: f64,
    image_statistics: Option<&Pv2012ImageStatistics>,
) -> Result<(), DevelopError> {
    validate_inputs(rgb, settings)?;
    validate_control(
        "profile_baseline_exposure_ev",
        profile_baseline_exposure_ev,
        -8.0,
        8.0,
    )?;
    if let Some(statistics) = image_statistics {
        statistics.validate()?;
    }
    let total_exposure = settings.exposure + profile_baseline_exposure_ev;
    let statistics = exposure_statistics(total_exposure, settings.whites, image_statistics)?;
    let tone_controls = PreparedToneControls::new(settings);
    for pixel in rgb.chunks_exact_mut(3) {
        let mut output = pixel_array(pixel);
        if settings.contrast != 0.0
            || settings.highlights != 0.0
            || settings.shadows != 0.0
            || settings.blacks != 0.0
        {
            output = tone_controls.apply(output);
        }
        if total_exposure != 0.0 || settings.whites != 0.0 {
            output = exposure_pixel(output, settings.whites, total_exposure, statistics);
        }
        if settings.saturation != 0.0 {
            output = saturation_pixel(output, settings.saturation);
        }
        pixel.copy_from_slice(&output);
    }
    Ok(())
}

/// Convert normalized linear ProPhoto/D50 RGB to encoded sRGB in place.
pub fn linear_prophoto_to_srgb_in_place(rgb: &mut [f32]) -> Result<(), DevelopError> {
    validate_rgb(rgb)?;
    for pixel in rgb.chunks_exact_mut(3) {
        let output =
            linear_prophoto_pixel_to_srgb(pixel_array_f64(pixel)).map(|value| value as f32);
        pixel.copy_from_slice(&output);
    }
    Ok(())
}

/// Convert and NumPy-`rint` a linear ProPhoto tile directly to RGB8.
///
/// This retains the Python renderer's `f64` output-transfer stage through
/// quantization rather than inserting an extra `f32` image. `output` is
/// caller-owned and reused across tiles.
pub fn linear_prophoto_to_srgb8(rgb: &[f32], output: &mut Vec<u8>) -> Result<(), DevelopError> {
    validate_rgb(rgb)?;
    output.clear();
    output.reserve(rgb.len());
    for pixel in rgb.chunks_exact(3) {
        for value in linear_prophoto_pixel_to_srgb(pixel_array_f64(pixel)) {
            output.push(round_ties_even_u8(value * 255.0));
        }
    }
    Ok(())
}

fn linear_prophoto_pixel_to_srgb(source: [f64; 3]) -> [f64; 3] {
    std::array::from_fn(|row| {
        let linear = (PROPHOTO_TO_SRGB[row][0] * source[0]
            + PROPHOTO_TO_SRGB[row][1] * source[1]
            + PROPHOTO_TO_SRGB[row][2] * source[2])
            .clamp(0.0, 1.0);
        if linear <= 0.003_130_8 {
            linear * 12.92
        } else {
            1.055 * linear.powf(1.0 / 2.4) - 0.055
        }
        .clamp(0.0, 1.0)
    })
}

fn round_ties_even_u8(value: f64) -> u8 {
    let lower = value.floor();
    let fraction = value - lower;
    let rounded = if fraction < 0.5 {
        lower
    } else if fraction > 0.5 || (lower as u16) % 2 == 1 {
        lower + 1.0
    } else {
        lower
    };
    rounded.clamp(0.0, 255.0) as u8
}

fn validate_control(
    name: &'static str,
    value: f64,
    minimum: f64,
    maximum: f64,
) -> Result<(), DevelopError> {
    if !value.is_finite() || !(minimum..=maximum).contains(&value) {
        return Err(DevelopError::InvalidControl {
            name,
            value,
            minimum,
            maximum,
        });
    }
    Ok(())
}

fn validate_inputs(rgb: &[f32], settings: DevelopSettings) -> Result<(), DevelopError> {
    validate_rgb(rgb)?;
    settings.validate()
}

fn validate_rgb(rgb: &[f32]) -> Result<(), DevelopError> {
    if rgb.len() % 3 != 0 {
        return Err(DevelopError::InvalidBufferLength(rgb.len()));
    }
    for (index, value) in rgb.iter().enumerate() {
        if !value.is_finite() {
            return Err(DevelopError::NonFiniteInput {
                pixel: index / 3,
                channel: index % 3,
            });
        }
    }
    Ok(())
}

fn pixel_array(pixel: &[f32]) -> [f32; 3] {
    [pixel[0], pixel[1], pixel[2]]
}

fn pixel_array_f64(pixel: &[f32]) -> [f64; 3] {
    [
        f64::from(pixel[0]),
        f64::from(pixel[1]),
        f64::from(pixel[2]),
    ]
}

#[derive(Debug, Clone, Copy)]
enum ToneControl {
    Contrast,
    Highlights,
    Shadows,
    Blacks,
}

struct PreparedToneControls {
    contrast: Option<[f64; 13]>,
    highlights: Option<[f64; 13]>,
    shadows: Option<[f64; 13]>,
    blacks: Option<[f64; 13]>,
}

impl PreparedToneControls {
    fn new(settings: DevelopSettings) -> Self {
        Self {
            contrast: prepare_tone_curve(ToneControl::Contrast, settings.contrast),
            highlights: prepare_tone_curve(ToneControl::Highlights, settings.highlights),
            shadows: prepare_tone_curve(ToneControl::Shadows, settings.shadows),
            blacks: prepare_tone_curve(ToneControl::Blacks, settings.blacks),
        }
    }

    fn apply(&self, pixel: [f32; 3]) -> [f32; 3] {
        let mut work = [
            f64::from(pixel[0]),
            f64::from(pixel[1]),
            f64::from(pixel[2]),
        ];
        if let Some(curve) = &self.contrast {
            work = apply_extrema_curve(work, |value| evaluate_prepared_curve(curve, value))
                .map(|value| value.clamp(0.0, 1.0));
        }
        if let Some(curve) = &self.highlights {
            work = apply_extrema_curve(work, |value| evaluate_prepared_curve(curve, value))
                .map(|value| value.clamp(0.0, 1.0));
        }
        if let Some(curve) = &self.shadows {
            work = apply_maximum_scale_curve(work, |value| evaluate_prepared_curve(curve, value));
        }
        if let Some(curve) = &self.blacks {
            work = apply_extrema_curve(work, |value| evaluate_prepared_curve(curve, value))
                .map(|value| value.clamp(0.0, 1.0));
        }
        work.map(|value| value as f32)
    }
}

fn apply_maximum_scale_curve<F>(pixel: [f64; 3], curve: F) -> [f64; 3]
where
    F: Fn(f64) -> f64,
{
    let maximum = pixel[0].max(pixel[1]).max(pixel[2]);
    let mapped_maximum = curve(maximum);
    if maximum <= 1.0e-12 {
        return [mapped_maximum; 3];
    }
    let scale = mapped_maximum / maximum;
    pixel.map(|value| (value * scale).clamp(0.0, 1.0))
}

fn apply_extrema_curve<F>(pixel: [f64; 3], curve: F) -> [f64; 3]
where
    F: Fn(f64) -> f64,
{
    let minimum = pixel[0].min(pixel[1]).min(pixel[2]);
    let maximum = pixel[0].max(pixel[1]).max(pixel[2]);
    let mapped_minimum = curve(minimum);
    let mapped_maximum = curve(maximum);
    let span = maximum - minimum;
    if span <= 1.0e-12 {
        return [mapped_maximum; 3];
    }
    let scale = (mapped_maximum - mapped_minimum) / span;
    pixel.map(|value| mapped_minimum + (value - minimum) * scale)
}

fn prepare_tone_curve(control: ToneControl, amount: f64) -> Option<[f64; 13]> {
    (amount != 0.0).then(|| std::array::from_fn(|index| tone_knot(control, amount, index)))
}

fn evaluate_prepared_curve(curve: &[f64; 13], value: f64) -> f64 {
    let value = value.clamp(0.0, 1.0);
    let upper = KNOT_X.partition_point(|knot| *knot < value);
    if upper == 0 {
        return curve[0];
    }
    if upper == KNOT_X.len() {
        return curve[KNOT_X.len() - 1];
    }
    let lower = upper - 1;
    let fraction = (value - KNOT_X[lower]) / (KNOT_X[upper] - KNOT_X[lower]);
    curve[lower] + fraction * (curve[upper] - curve[lower])
}

fn tone_knot(control: ToneControl, amount: f64, index: usize) -> f64 {
    if amount == 0.0 {
        return KNOT_X[index];
    }
    let (lower, upper) = if amount <= -50.0 {
        (-100, -50)
    } else if amount <= 0.0 {
        (-50, 0)
    } else if amount <= 50.0 {
        (0, 50)
    } else {
        (50, 100)
    };
    if amount == f64::from(lower) {
        return anchor_knot(control, lower, index);
    }
    if amount == f64::from(upper) {
        return anchor_knot(control, upper, index);
    }
    let fraction = (amount - f64::from(lower)) / f64::from(upper - lower);
    let low = anchor_knot(control, lower, index);
    low + fraction * (anchor_knot(control, upper, index) - low)
}

fn anchor_knot(control: ToneControl, anchor: i32, index: usize) -> f64 {
    if anchor == 0 {
        return KNOT_X[index];
    }
    let (curve, strength): (&[f64; 13], f64) = match (control, anchor) {
        (ToneControl::Contrast, -100) => (&CONTRAST_MINUS_100, 1.0),
        (ToneControl::Contrast, -50) => (&CONTRAST_MINUS_50, 1.0),
        (ToneControl::Contrast, 50) => (&CONTRAST_50, 1.0),
        (ToneControl::Contrast, 100) => (&CONTRAST_100, 0.60),
        (ToneControl::Highlights, -100) => (&HIGHLIGHTS_MINUS_100, 0.7170),
        (ToneControl::Highlights, -50) => (&HIGHLIGHTS_MINUS_50, 0.8172),
        (ToneControl::Highlights, 50) => (&HIGHLIGHTS_50, 0.6839),
        (ToneControl::Highlights, 100) => (&HIGHLIGHTS_100, 0.5838),
        (ToneControl::Shadows, -100) => (&SHADOWS_MINUS_100, 1.0),
        (ToneControl::Shadows, -50) => (&SHADOWS_MINUS_50, 1.0),
        (ToneControl::Shadows, 50) => (&SHADOWS_50, 1.0),
        (ToneControl::Shadows, 100) => (&SHADOWS_100, 0.70),
        (ToneControl::Blacks, -100) => (&BLACKS_MINUS_100, 1.0),
        (ToneControl::Blacks, -50) => (&BLACKS_MINUS_50, 1.0),
        (ToneControl::Blacks, 50) => (&BLACKS_50, 1.0),
        (ToneControl::Blacks, 100) => (&BLACKS_100, 1.0),
        _ => unreachable!("validated slider anchor"),
    };
    KNOT_X[index] + strength * (curve[index] - KNOT_X[index])
}

fn exposure_statistics(
    total_exposure: f64,
    whites: f64,
    statistics: Option<&Pv2012ImageStatistics>,
) -> Result<Option<&Pv2012ImageStatistics>, DevelopError> {
    let required = total_exposure > 0.0 || (total_exposure <= 0.0 && whites > 0.0);
    if required && statistics.is_none() {
        return Err(DevelopError::MissingImageStatistics);
    }
    Ok(statistics)
}

fn exposure_pixel(
    pixel: [f32; 3],
    whites: f64,
    total_exposure: f64,
    statistics: Option<&Pv2012ImageStatistics>,
) -> [f32; 3] {
    let mut work = [
        f64::from(pixel[0]),
        f64::from(pixel[1]),
        f64::from(pixel[2]),
    ];
    if total_exposure <= 0.0 {
        if total_exposure != 0.0 {
            work = apply_extrema_curve(work, |value| exposure_rolloff_curve(value, total_exposure));
        }
        if whites < 0.0 {
            work = apply_minus_whites(work, -whites / 50.0);
        } else if whites > 0.0 {
            work = apply_plus_whites(
                work,
                whites / 50.0,
                0.0,
                0.0,
                statistics.expect("statistics validated before pixel loop"),
            );
        }
        return work.map(|value| value as f32);
    }

    let statistics = statistics.expect("statistics validated before pixel loop");
    let mut direct_exposure = (-statistics.q9999_log2 - 1.0).clamp(0.0, total_exposure);
    let mut residual_rolloff = total_exposure - direct_exposure;
    let normalized_whites = whites / 50.0;
    let mut whites_kernel = 0.0;
    if normalized_whites < 0.0 {
        whites_kernel = -normalized_whites;
        let shifted = direct_exposure.min(whites_kernel);
        direct_exposure -= shifted;
        residual_rolloff += shifted;
    } else if normalized_whites > 0.0 {
        whites_kernel = -normalized_whites;
        let shifted = residual_rolloff.min(normalized_whites);
        residual_rolloff -= shifted;
        direct_exposure += shifted;
        let compatibility_distance = (-statistics.q99_log2 + PLUS_WHITES_Q99_NEUTRAL_LOG2).max(0.0);
        let compatibility_headroom =
            (compatibility_distance * compatibility_distance).min(PLUS_WHITES_MAX_COMPATIBILITY_EV);
        direct_exposure +=
            compatibility_headroom * (whites / 100.0).powf(PLUS_WHITES_COMPATIBILITY_POWER);
    }

    if direct_exposure != 0.0 {
        work =
            hue_preserving_highlight_clip(work.map(|value| value * 2.0f64.powf(direct_exposure)));
    }
    if whites_kernel < 0.0 {
        work = apply_plus_whites(
            work,
            -whites_kernel,
            direct_exposure,
            residual_rolloff,
            statistics,
        );
    }
    if residual_rolloff != 0.0 {
        work = apply_extrema_curve(work, |value| {
            exposure_rolloff_curve(value, residual_rolloff)
        });
    }
    if whites_kernel > 0.0 {
        work = apply_minus_whites(work, whites_kernel);
    }
    work.map(|value| value as f32)
}

fn hue_preserving_highlight_clip(pixel: [f64; 3]) -> [f64; 3] {
    let maximum = pixel[0].max(pixel[1]).max(pixel[2]);
    if maximum <= 1.0 {
        return pixel;
    }
    let minimum = pixel[0].min(pixel[1]).min(pixel[2]);
    let span = maximum - minimum;
    let clipped_minimum = minimum.min(1.0);
    let clipped_maximum = maximum.min(1.0);
    if span <= 1.0e-12 {
        return [clipped_maximum; 3];
    }
    pixel.map(|value| {
        clipped_minimum + ((value - minimum) / span) * (clipped_maximum - clipped_minimum)
    })
}

fn exposure_rolloff_curve(value: f64, stops: f64) -> f64 {
    if stops == 0.0 {
        return value;
    }
    if stops > 0.0 {
        let work = value.clamp(0.0, 1.0);
        let gain_squared = 2.0f64.powf(2.0 * stops);
        return work * (gain_squared / (1.0 + (gain_squared - 1.0) * work * work)).sqrt();
    }

    let mut encoded = value.clamp(0.0, 1.0).powf(1.0 / 2.2);
    let magnitude = stops.abs();
    let segments = [
        magnitude.clamp(0.0, 2.0),
        (magnitude - 2.0).clamp(0.0, 2.0),
        (magnitude - 4.0).clamp(0.0, 2.0),
        (magnitude - 6.0).clamp(0.0, 2.0),
    ];
    for segment_stops in segments.into_iter().rev() {
        if segment_stops != 0.0 {
            encoded = exposure_rolloff_segment(encoded, segment_stops, true);
        }
    }
    encoded.clamp(0.0, 1.0).powf(2.2)
}

fn exposure_rolloff_segment(encoded: f64, stops: f64, inverse: bool) -> f64 {
    let z = 2.0f64.powf(stops / 2.2);
    let x_0 = 0.5 / z;
    let width = 1.0 - x_0;
    let slope_0 = z;
    let slope_1 = 0.1f64.max(1.0 / (1.0 + 12.0 * (z - 1.0)));
    let hermite = |coordinate: f64| {
        let coordinate_2 = coordinate * coordinate;
        let coordinate_3 = coordinate_2 * coordinate;
        (2.0 * coordinate_3 - 3.0 * coordinate_2 + 1.0) * 0.5
            + (coordinate_3 - 2.0 * coordinate_2 + coordinate) * width * slope_0
            + (-2.0 * coordinate_3 + 3.0 * coordinate_2)
            + (coordinate_3 - coordinate_2) * width * slope_1
    };
    if !inverse {
        let coordinate = ((encoded - x_0) / width).clamp(0.0, 1.0);
        return if encoded < x_0 {
            z * encoded
        } else {
            hermite(coordinate)
        };
    }
    let mut lower = 0.0;
    let mut upper = 1.0;
    for _ in 0..24 {
        let middle = (lower + upper) * 0.5;
        if hermite(middle) < encoded {
            lower = middle;
        } else {
            upper = middle;
        }
    }
    let inverse_high = x_0 + width * ((lower + upper) * 0.5);
    if encoded < 0.5 {
        encoded / z
    } else {
        inverse_high
    }
}

fn apply_minus_whites(pixel: [f64; 3], normalized: f64) -> [f64; 3] {
    let exponent = 3.0f64.powf(normalized / 2.0);
    let luminance = (pixel[0] + 2.0 * pixel[1] + pixel[2]) * 0.25;
    let scale = luminance.clamp(0.0, 1.0).powf(exponent) + 1.0 - luminance;
    pixel.map(|value| (value * scale).clamp(0.0, 1.0))
}

fn apply_plus_whites(
    pixel: [f64; 3],
    normalized: f64,
    direct_exposure: f64,
    residual_rolloff: f64,
    statistics: &Pv2012ImageStatistics,
) -> [f64; 3] {
    let distribution_pivot =
        statistics.q99_log2 - ((statistics.q99_log2 - statistics.q01_log2) / 5.0).min(1.0);
    let pivot_input = 2.0f64
        .powf(direct_exposure + distribution_pivot)
        .clamp(0.0, 1.0);
    let clip_base = exposure_rolloff_curve(pivot_input, residual_rolloff).clamp(0.5, 1.0);
    let clip_exponent = (0.5 * normalized).powf(2.0f64.sqrt());
    let clip_squared = clip_base.powf(clip_exponent).powi(2);
    apply_extrema_curve(pixel, |value| {
        let value = value.clamp(0.0, 1.0);
        (value * (1.0 + value / clip_squared) / (1.0 + value)).min(1.0)
    })
    .map(|value| value.clamp(0.0, 1.0))
}

fn saturation_pixel(pixel: [f32; 3], amount: f64) -> [f32; 3] {
    let rgb = pixel.map(|value| f64::from(value).clamp(0.0, 1.0));
    let scale = 1.0 + amount / 100.0;
    let luminance = (YCC_RED * rgb[0] + YCC_GREEN * rgb[1]).clamp(0.0, 1.0);
    let chroma_1 = ((rgb[0] - luminance) * (scale / YCC_RED_INVERSE) + 0.5).clamp(0.0, 1.0);
    let chroma_2 = ((rgb[2] - luminance) * (scale / YCC_BLUE_INVERSE) + 0.5).clamp(0.0, 1.0);
    let centered_1 = chroma_1 - 0.5;
    let centered_2 = chroma_2 - 0.5;
    [
        (luminance + YCC_RED_INVERSE * centered_1).clamp(0.0, 1.0) as f32,
        (luminance - YCC_GREEN_INVERSE * centered_1).clamp(0.0, 1.0) as f32,
        (luminance + YCC_BLUE_INVERSE * centered_2).clamp(0.0, 1.0) as f32,
    ]
}

fn vibrance_pixel(pixel: [f32; 3], vibrance: f64) -> [f32; 3] {
    let work = pixel.map(|value| f64::from(value).clamp(0.0, 1.0));
    let minimum = work[0].min(work[1]).min(work[2]);
    let maximum = work[0].max(work[1]).max(work[2]);
    let span = maximum - minimum;
    let middle = work[0] + work[1] + work[2] - minimum - maximum;
    let relative_middle = if span > 1.0e-12 {
        (middle - minimum) / span
    } else {
        0.0
    };
    let q = relative_middle.clamp(0.0, 1.0);

    let smooth_maximum = maximum - 0.5 * span * q * q * (1.0 - q);
    let smooth_minimum = minimum + 0.5 * span * q * (1.0 - q) * (1.0 - q);
    let smooth_saturation = if smooth_maximum > 1.0e-12 {
        ((smooth_maximum - smooth_minimum) / smooth_maximum).clamp(0.0, 1.0)
    } else {
        0.0
    };

    let hue = rgb_hue(work);
    let amount = vibrance / 100.0;
    let black_coordinate = (16.0 * smooth_maximum).min(1.0);
    let black_weight = black_coordinate * (2.0 - black_coordinate);
    let (adjusted_saturation, adjusted_maximum) = if amount > 0.0 {
        let hue_weight = if hue + 1.0 >= 6.0 {
            hue - 5.0
        } else {
            hue + 1.0
        };
        let skin_weight = hue_weight
            .clamp(0.0, 1.0)
            .min((7.0 - 4.0 * hue_weight).clamp(0.0, 1.0));
        let protection = skin_weight * (1.0 - smooth_saturation * smooth_saturation);
        let effective = amount * (1.0 + (amount - 1.0) * protection);
        let response = effective
            * (5.0 / 6.0 - (17.0 / 42.0) * protection)
            * (1.0 - smooth_minimum)
            * black_weight;
        let adjusted_saturation =
            smooth_saturation / (1.0 - response * (1.0 - smooth_saturation)).max(1.0e-12);
        let mut saturation_weight = smooth_saturation * (1.0 - smooth_saturation);
        saturation_weight *= 2.0 - saturation_weight;
        let adjusted_maximum = smooth_maximum
            * (1.0
                + 0.25
                    * effective
                    * black_weight
                    * saturation_weight
                    * (1.0 - smooth_maximum.min(1.0)));
        (adjusted_saturation, adjusted_maximum)
    } else {
        let saturation_weight = smooth_saturation * (1.0 - smooth_saturation);
        let luminance_response =
            (-amount) * black_weight * saturation_weight * (2.0 - saturation_weight);
        let adjusted_saturation = smooth_saturation
            * (1.0
                + amount
                + (-amount) * smooth_saturation * (0.5 * smooth_saturation + 0.5) * black_weight)
            * (1.0 + 0.25 * amount);
        let adjusted_maximum =
            smooth_maximum * (1.0 - luminance_response * (1.0 - smooth_maximum.min(1.0)));
        (adjusted_saturation, adjusted_maximum)
    };

    let adjusted_saturation = adjusted_saturation.clamp(0.0, 1.0);
    let adjusted_maximum = adjusted_maximum.clamp(0.0, 1.0);
    let adjusted_minimum = adjusted_maximum * (1.0 - adjusted_saturation);
    let alpha = 0.5 * q * q * (1.0 - q);
    let beta = 0.5 * q * (1.0 - q) * (1.0 - q);
    let denominator = (1.0 - alpha - beta).max(1.0e-12);
    let target_maximum = ((adjusted_maximum * (1.0 - beta) - alpha * adjusted_minimum)
        / denominator)
        .clamp(0.0, 1.0);
    let target_minimum = ((adjusted_minimum * (1.0 - alpha) - beta * adjusted_maximum)
        / denominator)
        .clamp(0.0, 1.0);

    if span <= 1.0e-12 {
        return work.map(|value| value as f32);
    }
    let scale = (target_maximum - target_minimum) / span;
    work.map(|value| (target_minimum + (value - minimum) * scale).clamp(0.0, 1.0) as f32)
}

fn rgb_hue(rgb: [f64; 3]) -> f64 {
    let red = rgb[0];
    let green = rgb[1];
    let blue = rgb[2];
    let value = red.max(green).max(blue);
    let minimum = red.min(green).min(blue);
    let gap = value - minimum;
    if gap <= 0.0 {
        return 0.0;
    }
    if red == value {
        let hue = (green - blue) / gap;
        if hue < 0.0 {
            hue + 6.0
        } else {
            hue
        }
    } else if green == value {
        2.0 + (blue - red) / gap
    } else {
        4.0 + (red - green) / gap
    }
}

/// Values used by a bounded-memory statistics pass over pre-tone pixels.
pub const PV2012_DISTRIBUTION_EPSILON: f64 = DISTRIBUTION_EPSILON;
pub const PV2012_DISTRIBUTION_MINIMUM_LOG2: f64 = -11.0;
pub const PV2012_DISTRIBUTION_LUMINANCE: [f64; 3] = [
    0.300_000_011_920_928_96,
    0.589_999_973_773_956_3,
    0.110_000_014_305_114_75,
];
pub const PV2012_DISTRIBUTION_QUANTILES: [f64; 8] =
    [0.0001, 0.001, 0.005, 0.01, 0.99, 0.995, 0.999, 0.9999];

/// Maximum heap scratch used by [`measure_pv2012_image_statistics`].
///
/// Eight target order statistics can occupy different 48-bit prefixes. Each
/// prefix gets one 65,536-entry `u64` radix histogram. This bound is
/// independent of image dimensions and is exactly 4 MiB.
pub const PV2012_STATISTICS_MAX_SCRATCH_BYTES: usize =
    PV2012_DISTRIBUTION_QUANTILES.len() * (1 << 16) * std::mem::size_of::<u64>();

/// An error from a rewindable source or the PV2012 statistics calculation.
#[derive(Debug)]
pub enum StatisticsError<SourceError> {
    Source(SourceError),
    Develop(DevelopError),
}

impl<SourceError: fmt::Display> fmt::Display for StatisticsError<SourceError> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Source(error) => write!(formatter, "statistics source failed: {error}"),
            Self::Develop(error) => error.fmt(formatter),
        }
    }
}

impl<SourceError> std::error::Error for StatisticsError<SourceError> where
    SourceError: std::error::Error + 'static
{
}

/// Measure Python-equivalent PV2012 quantiles from one in-memory RGB buffer.
pub fn measure_pv2012_image_statistics(rgb: &[f32]) -> Result<Pv2012ImageStatistics, DevelopError> {
    use std::convert::Infallible;

    match measure_pv2012_image_statistics_streaming::<Infallible, _>(|visitor| {
        visitor(rgb);
        Ok(())
    }) {
        Ok(statistics) => Ok(statistics),
        Err(StatisticsError::Develop(error)) => Err(error),
        Err(StatisticsError::Source(error)) => match error {},
    }
}

/// Measure exact quantiles from a rewindable stream of interleaved RGB chunks.
///
/// The callback is invoked four times and must emit the same finite pixels in
/// the same order on every invocation. Chunk boundaries may change between
/// passes, but every chunk must contain complete RGB triplets. NumPy's
/// image-sized `f64` partition buffer is replaced by fixed radix histograms;
/// scratch is bounded by [`PV2012_STATISTICS_MAX_SCRATCH_BYTES`].
pub fn measure_pv2012_image_statistics_streaming<SourceError, ForEachChunk>(
    mut for_each_chunk: ForEachChunk,
) -> Result<Pv2012ImageStatistics, StatisticsError<SourceError>>
where
    ForEachChunk: FnMut(&mut dyn FnMut(&[f32])) -> Result<(), SourceError>,
{
    const RADIX_SIZE: usize = 1 << 16;
    let mut first_counts = vec![0_u64; RADIX_SIZE];
    let mut sample_count = 0_u64;
    stream_luminances(&mut for_each_chunk, |luminance| {
        sample_count += 1;
        first_counts[(luminance.to_bits() >> 48) as usize] += 1;
    })?;
    if sample_count == 0 {
        return Ok(Pv2012ImageStatistics {
            q0001_log2: -12.0,
            q001_log2: -12.0,
            q005_log2: -12.0,
            q01_log2: -12.0,
            q99_log2: -12.0,
            q995_log2: -12.0,
            q999_log2: -12.0,
            q9999_log2: -12.0,
            included_sample_count: 0,
        });
    }

    let mut selections: [RadixSelection; 8] = std::array::from_fn(|index| {
        let target = ((sample_count as f64) * PV2012_DISTRIBUTION_QUANTILES[index]).floor() as u64;
        RadixSelection {
            rank: target.min(sample_count - 1),
            prefix: 0,
        }
    });
    for selection in &mut selections {
        let bucket = select_radix_bucket(&first_counts, &mut selection.rank).ok_or(
            StatisticsError::Develop(DevelopError::InconsistentStatisticsSource),
        )?;
        selection.prefix = bucket as u64;
    }
    drop(first_counts);

    for shift in [32_u32, 16, 0] {
        let mut prefixes = Vec::with_capacity(selections.len());
        for selection in selections {
            if !prefixes.contains(&selection.prefix) {
                prefixes.push(selection.prefix);
            }
        }
        let mut counts = vec![0_u64; prefixes.len() * RADIX_SIZE];
        let prefix_bits = 48 - shift;
        let mut pass_sample_count = 0_u64;
        stream_luminances(&mut for_each_chunk, |luminance| {
            pass_sample_count += 1;
            let bits = luminance.to_bits();
            let prefix = bits >> (64 - prefix_bits);
            let Some(group) = prefixes.iter().position(|candidate| *candidate == prefix) else {
                return;
            };
            let bucket = ((bits >> shift) & 0xffff) as usize;
            counts[group * RADIX_SIZE + bucket] += 1;
        })?;
        if pass_sample_count != sample_count {
            return Err(StatisticsError::Develop(
                DevelopError::InconsistentStatisticsSource,
            ));
        }
        for selection in &mut selections {
            let group = prefixes
                .iter()
                .position(|candidate| *candidate == selection.prefix)
                .ok_or(StatisticsError::Develop(
                    DevelopError::InconsistentStatisticsSource,
                ))?;
            let start = group * RADIX_SIZE;
            let bucket =
                select_radix_bucket(&counts[start..start + RADIX_SIZE], &mut selection.rank)
                    .ok_or(StatisticsError::Develop(
                        DevelopError::InconsistentStatisticsSource,
                    ))?;
            selection.prefix = (selection.prefix << 16) | bucket as u64;
        }
    }

    let values = selections
        .map(|selection| (f64::from_bits(selection.prefix) + PV2012_DISTRIBUTION_EPSILON).log2());
    Ok(Pv2012ImageStatistics {
        q0001_log2: values[0],
        q001_log2: values[1],
        q005_log2: values[2],
        q01_log2: values[3],
        q99_log2: values[4],
        q995_log2: values[5],
        q999_log2: values[6],
        q9999_log2: values[7],
        included_sample_count: sample_count,
    })
}

fn stream_luminances<SourceError, ForEachChunk, Visit>(
    for_each_chunk: &mut ForEachChunk,
    mut visit: Visit,
) -> Result<(), StatisticsError<SourceError>>
where
    ForEachChunk: FnMut(&mut dyn FnMut(&[f32])) -> Result<(), SourceError>,
    Visit: FnMut(f64),
{
    let mut validation_error = None;
    for_each_chunk(&mut |chunk| {
        if validation_error.is_some() {
            return;
        }
        if let Err(error) = validate_rgb(chunk) {
            validation_error = Some(error);
            return;
        }
        for pixel in chunk.chunks_exact(3) {
            if let Some(luminance) = included_luminance(pixel) {
                visit(luminance);
            }
        }
    })
    .map_err(StatisticsError::Source)?;
    if let Some(error) = validation_error {
        return Err(StatisticsError::Develop(error));
    }
    Ok(())
}

#[derive(Clone, Copy)]
struct RadixSelection {
    rank: u64,
    prefix: u64,
}

fn included_luminance(pixel: &[f32]) -> Option<f64> {
    let luminance = (PV2012_DISTRIBUTION_LUMINANCE[0] * f64::from(pixel[0])
        + PV2012_DISTRIBUTION_LUMINANCE[1] * f64::from(pixel[1])
        + PV2012_DISTRIBUTION_LUMINANCE[2] * f64::from(pixel[2]))
    .max(0.0);
    // `log2(luminance + 2^-12) >= -11` is exactly equivalent to this
    // threshold, without evaluating log2 on every pixel in every radix pass.
    (luminance >= PV2012_DISTRIBUTION_EPSILON).then_some(luminance)
}

fn select_radix_bucket(counts: &[u64], rank: &mut u64) -> Option<usize> {
    let mut below = 0_u64;
    for (bucket, count) in counts.iter().copied().enumerate() {
        let end = below + count;
        if *rank < end {
            *rank -= below;
            return Some(bucket);
        }
        below = end;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    const PYTHON_FIXTURE_SOURCE: [f32; 36] = [
        0.0,
        0.0,
        0.0,
        0.001,
        0.002,
        0.003,
        0.02,
        0.18,
        0.7,
        0.9,
        0.4,
        0.1,
        1.2,
        0.8,
        0.3,
        -0.1,
        0.05,
        0.2,
        0.5,
        0.5,
        0.5,
        1.0,
        1.0,
        1.0,
        0.7,
        0.2,
        0.7,
        0.18,
        0.9,
        0.3,
        0.003_130_8,
        0.040_45,
        0.95,
        0.999,
        0.02,
        0.45,
    ];

    fn python_fixture_statistics() -> Pv2012ImageStatistics {
        Pv2012ImageStatistics {
            q0001_log2: -11.4,
            q001_log2: -9.2,
            q005_log2: -7.0,
            q01_log2: -5.3,
            q99_log2: -0.72,
            q995_log2: -0.4,
            q999_log2: -0.2,
            q9999_log2: -0.08,
            included_sample_count: 123_456,
        }
    }

    fn assert_close(actual: &[f32], expected: &[f32], tolerance: f32) {
        assert_eq!(actual.len(), expected.len());
        for (index, (actual, expected)) in actual.iter().zip(expected).enumerate() {
            assert!(
                (actual - expected).abs() <= tolerance,
                "index {index}: expected {expected:.9}, got {actual:.9}"
            );
        }
    }

    #[test]
    fn defaults_are_exact_no_ops() {
        let source = [-0.25, 0.0, 0.5, 1.0, 1.25, 0.75];
        let mut actual = source;
        apply_tone_controls_in_place(&mut actual, DevelopSettings::default()).unwrap();
        apply_exposure_controls_in_place(&mut actual, DevelopSettings::default(), 0.0, None)
            .unwrap();
        apply_saturation_in_place(&mut actual, DevelopSettings::default()).unwrap();
        apply_vibrance_in_place(&mut actual, DevelopSettings::default()).unwrap();
        assert_eq!(actual, source);
    }

    #[test]
    fn invalid_input_is_rejected_before_writing() {
        let mut pixels = [0.1, 0.2, 0.3, f32::NAN, 0.5, 0.6];
        let original = pixels;
        let error = apply_tone_controls_in_place(
            &mut pixels,
            DevelopSettings {
                contrast: 50.0,
                ..DevelopSettings::default()
            },
        )
        .unwrap_err();
        assert!(matches!(
            error,
            DevelopError::NonFiniteInput {
                pixel: 1,
                channel: 0
            }
        ));
        assert_eq!(pixels[0..3], original[0..3]);
    }

    #[test]
    fn positive_exposure_requires_global_statistics() {
        let mut pixel = [0.1, 0.2, 0.3];
        let error = apply_exposure_controls_in_place(
            &mut pixel,
            DevelopSettings {
                exposure: 1.0,
                ..DevelopSettings::default()
            },
            0.0,
            None,
        )
        .unwrap_err();
        assert_eq!(error, DevelopError::MissingImageStatistics);
    }

    #[test]
    fn bounded_statistics_match_python_exact_partition_fixture() {
        let mut pixels = Vec::with_capacity(4_096 * 3);
        for value in 0_u32..(4_096 * 3) {
            let generated = value.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            pixels.push(((f64::from(generated) / 4_294_967_295.0) * 1.35 - 0.15) as f32);
        }
        let actual = measure_pv2012_image_statistics(&pixels).unwrap();
        let expected = Pv2012ImageStatistics {
            q0001_log2: -10.298_095_510_054_265,
            q001_log2: -9.633_561_065_317_597,
            q005_log2: -7.081_693_413_675_027,
            q01_log2: -6.051_655_551_400_561,
            q99_log2: 0.247_997_026_071_699_07,
            q995_log2: 0.255_416_924_200_166_5,
            q999_log2: 0.261_283_203_540_659_6,
            q9999_log2: 0.261_842_430_650_966_6,
            included_sample_count: 3_716,
        };
        assert_eq!(actual.included_sample_count, expected.included_sample_count);
        for (actual, expected) in [
            actual.q0001_log2,
            actual.q001_log2,
            actual.q005_log2,
            actual.q01_log2,
            actual.q99_log2,
            actual.q995_log2,
            actual.q999_log2,
            actual.q9999_log2,
        ]
        .into_iter()
        .zip([
            expected.q0001_log2,
            expected.q001_log2,
            expected.q005_log2,
            expected.q01_log2,
            expected.q99_log2,
            expected.q995_log2,
            expected.q999_log2,
            expected.q9999_log2,
        ]) {
            assert!(
                (actual - expected).abs() <= 2.0e-15,
                "expected {expected:.17}, got {actual:.17}"
            );
        }
        assert_eq!(PV2012_STATISTICS_MAX_SCRATCH_BYTES, 4 * 1024 * 1024);
    }

    #[test]
    fn empty_statistics_match_python_floor_fallback() {
        let actual = measure_pv2012_image_statistics(&[0.0, 0.0, 0.0]).unwrap();
        assert_eq!(actual.included_sample_count, 0);
        assert_eq!(actual.q0001_log2, -12.0);
        assert_eq!(actual.q9999_log2, -12.0);
    }

    #[test]
    fn every_tone_table_and_interpolation_interval_matches_python() {
        let amounts = [-100.0, -75.0, -50.0, -25.0, 25.0, 50.0, 75.0, 100.0];
        let expected = [
            [
                843.939_662_588_294_6,
                865.617_860_984_057_2,
                887.296_043_447_218_8,
                912.623_036_547_098_3,
                961.359_328_435_733_9,
                984.768_631_717_655_8,
                987.787_898_140_493_8,
                990.807_168_032_042_7,
            ],
            [
                503.583_588_463_719_93,
                641.956_312_942_318_6,
                780.329_042_817_466,
                859.139_532_494_824_4,
                995.077_470_341_697_3,
                1_052.204_953_860_957_2,
                1_074.317_175_383_912_4,
                1_096.429_413_558_915_3,
            ],
            [
                910.343_598_795_356_2,
                916.973_915_830_953,
                923.604_246_086_673_8,
                930.777_134_948_642_9,
                946.354_372_034_315,
                954.758_760_049_007_8,
                955.113_636_490_423_2,
                955.468_509_986_065_3,
            ],
            [
                879.296_298_835_252,
                898.438_603_122_864_2,
                917.580_908_968_273_4,
                927.765_457_410_598_2,
                951.109_178_426_209_8,
                964.268_353_597_726_7,
                966.231_277_408_078_3,
                968.194_183_272_309_6,
            ],
        ];
        for (control_index, control) in [
            ToneControl::Contrast,
            ToneControl::Highlights,
            ToneControl::Shadows,
            ToneControl::Blacks,
        ]
        .into_iter()
        .enumerate()
        {
            for (amount_index, amount) in amounts.into_iter().enumerate() {
                let mut pixels = Vec::with_capacity(KNOT_X.len().pow(3) * 3);
                for red in KNOT_X {
                    for green in KNOT_X {
                        for blue in KNOT_X {
                            pixels.extend_from_slice(&[red as f32, green as f32, blue as f32]);
                        }
                    }
                }
                let mut settings = DevelopSettings::default();
                match control {
                    ToneControl::Contrast => settings.contrast = amount,
                    ToneControl::Highlights => settings.highlights = amount,
                    ToneControl::Shadows => settings.shadows = amount,
                    ToneControl::Blacks => settings.blacks = amount,
                }
                apply_tone_controls_in_place(&mut pixels, settings).unwrap();
                let sum: f64 = pixels
                    .chunks_exact(3)
                    .map(|pixel| f64::from(pixel[0]))
                    .sum();
                assert!(
                    (sum - expected[control_index][amount_index]).abs() <= 1.0e-8,
                    "{control:?} {amount}: expected {}, got {sum}",
                    expected[control_index][amount_index]
                );
            }
        }
    }

    #[test]
    fn fused_pre_profile_path_matches_python_float32_fixture() {
        let settings = DevelopSettings {
            exposure: 1.35,
            contrast: 37.25,
            highlights: -63.5,
            shadows: 81.25,
            whites: 72.0,
            blacks: -27.75,
            saturation: -37.5,
            ..DevelopSettings::default()
        };
        let mut actual = PYTHON_FIXTURE_SOURCE;
        apply_pre_profile_in_place(
            &mut actual,
            settings,
            0.21,
            Some(&python_fixture_statistics()),
        )
        .unwrap();
        let expected = [
            0.0,
            0.0,
            0.0,
            0.002_207_958_6,
            0.003_297_756_7,
            0.004_387_554_7,
            0.083_704_26,
            0.227_485_37,
            0.694_774_03,
            0.861_528_64,
            0.537_352_3,
            0.342_846_54,
            0.948_332_25,
            0.827_372_5,
            0.676_172_9,
            0.061_963_327,
            0.207_026_08,
            0.352_088_8,
            1.0,
            1.0,
            1.0,
            1.0,
            1.0,
            1.0,
            0.843_065_9,
            0.475_666_6,
            0.843_065_9,
            0.516_838_4,
            0.928_793,
            0.585_497_5,
            0.012_021_131,
            0.036_617_097,
            0.636_074_24,
            0.738_137_6,
            0.125_089_9,
            0.394_354_97,
        ];
        assert_close(&actual, &expected, 1.0e-7);
    }

    #[test]
    fn negative_exposure_and_whites_match_python_float32_fixture() {
        let mut actual = PYTHON_FIXTURE_SOURCE;
        apply_exposure_controls_in_place(
            &mut actual,
            DevelopSettings {
                exposure: -2.3,
                whites: -45.0,
                ..DevelopSettings::default()
            },
            0.15,
            None,
        )
        .unwrap();
        let expected = [
            0.0,
            0.0,
            0.0,
            0.000_225_211_83,
            0.000_450_423_66,
            0.000_675_635_47,
            0.004_215_061,
            0.049_878_94,
            0.198_286_53,
            0.367_696_46,
            0.150_175_69,
            0.019_663_213,
            0.826_484_44,
            0.484_073,
            0.056_058_72,
            0.0,
            0.022_068_5,
            0.044_137,
            0.112_404_466,
            0.112_404_466,
            0.112_404_466,
            0.999_999_46,
            0.999_999_46,
            0.999_999_46,
            0.192_076_56,
            0.040_830_534,
            0.192_076_56,
            0.034_637_827,
            0.359_843_02,
            0.088_838_7,
            0.000_630_236_75,
            0.020_417_456,
            0.502_675,
            0.814_707_76,
            0.003_730_089_2,
            0.359_930_66,
        ];
        assert_close(&actual, &expected, 1.0e-7);
    }

    #[test]
    fn positive_and_negative_vibrance_match_python_float32_fixtures() {
        let fixtures = [
            (
                64.0,
                [
                    0.0,
                    0.0,
                    0.0,
                    0.000_969_998_95,
                    0.001_995_226_6,
                    0.003_020_454_2,
                    0.0,
                    0.166_272_71,
                    0.706_658_96,
                    0.907_029_87,
                    0.371_909_4,
                    0.050_837_114,
                    1.0,
                    0.776_286,
                    0.217_000_92,
                    0.0,
                    0.050_878_398,
                    0.203_513_59,
                    0.5,
                    0.5,
                    0.5,
                    1.0,
                    1.0,
                    1.0,
                    0.712_314_84,
                    0.132_883_04,
                    0.712_314_84,
                    0.098_684_03,
                    0.906_248_3,
                    0.233_278_08,
                    0.0,
                    0.037_455_52,
                    0.950_327_93,
                    1.0,
                    0.0,
                    0.439_223_68,
                ],
            ),
            (
                -72.0,
                [
                    0.0,
                    0.0,
                    0.0,
                    0.002_330_907_4,
                    0.002_579_568_2,
                    0.002_828_229_2,
                    0.187_927_5,
                    0.301_289_17,
                    0.669_714_6,
                    0.864_359_9,
                    0.539_595_8,
                    0.344_737_26,
                    0.963_016_03,
                    0.853_706_24,
                    0.580_431_9,
                    0.043_770_514,
                    0.078_823_44,
                    0.183_982_21,
                    0.5,
                    0.5,
                    0.5,
                    1.0,
                    1.0,
                    1.0,
                    0.644_583_1,
                    0.372_445,
                    0.644_583_1,
                    0.439_860_2,
                    0.873_124_6,
                    0.512_070_95,
                    0.190_983_09,
                    0.220_836_15,
                    0.948_42,
                    0.979_096_53,
                    0.258_663_56,
                    0.575_094_76,
                ],
            ),
        ];
        for (amount, expected) in fixtures {
            let mut actual = PYTHON_FIXTURE_SOURCE;
            apply_vibrance_in_place(
                &mut actual,
                DevelopSettings {
                    vibrance: amount,
                    ..DevelopSettings::default()
                },
            )
            .unwrap();
            assert_close(&actual, &expected, 1.0e-7);
        }
    }

    #[test]
    fn prophoto_srgb_neutral_and_primary_fixture() {
        let mut pixels = [0.0, 0.0, 0.0, 0.18, 0.18, 0.18, 1.0, 0.0, 0.0];
        linear_prophoto_to_srgb_in_place(&mut pixels).unwrap();
        assert_close(
            &pixels,
            &[
                0.0,
                0.0,
                0.0,
                0.461_356_13,
                0.461_356_13,
                0.461_356_13,
                1.0,
                0.0,
                0.0,
            ],
            2.0e-7,
        );
    }

    #[test]
    fn prophoto_to_srgb_matches_python_float32_fixture() {
        let mut actual = PYTHON_FIXTURE_SOURCE;
        linear_prophoto_to_srgb_in_place(&mut actual).unwrap();
        let expected = [
            0.0,
            0.0,
            0.0,
            0.0,
            0.028_761_638,
            0.040_949_4,
            0.0,
            0.501_224_46,
            0.899_027_2,
            1.0,
            0.571_578_56,
            0.240_685_76,
            1.0,
            0.859_602_6,
            0.501_803_8,
            0.0,
            0.320_718_82,
            0.512_233_73,
            0.735_357,
            0.735_357,
            0.735_357,
            1.0,
            1.0,
            1.0,
            1.0,
            0.321_132_2,
            0.894_546_1,
            0.0,
            1.0,
            0.494_538_4,
            0.0,
            0.238_660_37,
            1.0,
            1.0,
            0.0,
            0.742_738_3,
        ];
        assert_close(&actual, &expected, 2.0e-7);
    }

    #[test]
    fn direct_srgb8_matches_python_rint_fixture() {
        let mut actual = Vec::new();
        linear_prophoto_to_srgb8(&PYTHON_FIXTURE_SOURCE, &mut actual).unwrap();
        assert_eq!(
            actual,
            [
                0, 0, 0, 0, 7, 10, 0, 128, 229, 255, 146, 61, 255, 219, 128, 0, 82, 131, 188, 188,
                188, 255, 255, 255, 255, 82, 228, 0, 255, 126, 0, 61, 255, 255, 0, 189,
            ]
        );
        assert_eq!(round_ties_even_u8(0.5), 0);
        assert_eq!(round_ties_even_u8(1.5), 2);
        assert_eq!(round_ties_even_u8(2.5), 2);
        assert_eq!(round_ties_even_u8(254.5), 254);
    }
}
