//! Adobe DNG RGB-table decoding and tetrahedral interpolation.

use super::{validate_rgb_buffer, ColorError};

const TABLE_TYPE_RGB: u32 = 1;
const TABLE_VERSION: u32 = 1;
const DIMENSIONS_RGB: u32 = 3;
const PRIMARIES_ADOBE_RGB: u32 = 1;
const GAMMA_DNG_22: u32 = 3;

// NumPy evaluation of inv(normalized AdobeRGB->PCS) * normalized
// ProPhoto->PCS from the DNG SDK constants used by the Python implementation.
const PROPHOTO_TO_ADOBE: [[f64; 3]; 3] = [
    [
        1.389_756_169_414_658,
        -0.169_439_555_728_663_26,
        -0.220_316_613_685_994_95,
    ],
    [
        -0.228_921_598_696_449_7,
        1.231_739_065_405_418,
        -0.002_817_466_708_968_63,
    ],
    [
        -0.017_672_468_362_841_86,
        -0.096_305_180_964_922_15,
        1.113_977_649_327_764,
    ],
];

const ADOBE_TO_PROPHOTO: [[f64; 3]; 3] = [
    [
        0.740_073_789_898_356_8,
        0.113_271_839_608_739_71,
        0.146_654_370_492_903_59,
    ],
    [
        0.137_598_517_871_765_22,
        0.833_080_950_097_627_8,
        0.029_320_532_030_607_18,
    ],
    [
        0.023_636_363_636_363_64,
        0.073_818_181_818_181_82,
        0.902_545_454_545_454_5,
    ],
];

/// A decoded Adobe enhanced-profile RGB table.
#[derive(Debug, Clone)]
pub struct RgbTable {
    dimensions: u32,
    divisions: usize,
    samples: Vec<[u16; 3]>,
    primaries: u32,
    gamma: u32,
    gamut: u32,
    minimum_amount: f64,
    maximum_amount: f64,
    flags: u32,
}

impl RgbTable {
    pub fn from_bytes(data: &[u8]) -> Result<Self, ColorError> {
        if data.len() < 44 {
            return Err(ColorError::invalid("RGB table is too short"));
        }
        let table_type = read_u32(data, 0)?;
        let version = read_u32(data, 4)?;
        let dimensions = read_u32(data, 8)?;
        let divisions = read_u32(data, 12)? as usize;
        if table_type != TABLE_TYPE_RGB {
            return Err(ColorError::Unsupported(format!(
                "unsupported big-table type {table_type}; expected 1"
            )));
        }
        if version != TABLE_VERSION {
            return Err(ColorError::Unsupported(format!(
                "unsupported RGB-table version {version}"
            )));
        }
        if !matches!(dimensions, 1 | DIMENSIONS_RGB) {
            return Err(ColorError::Unsupported(format!(
                "unsupported RGB-table dimensions {dimensions}"
            )));
        }
        if divisions < 2 {
            return Err(ColorError::invalid(format!(
                "invalid division count {divisions}"
            )));
        }
        let point_count = if dimensions == 1 {
            divisions
        } else {
            divisions
                .checked_pow(3)
                .ok_or_else(|| ColorError::invalid("RGB-table dimensions overflow"))?
        };
        let samples_size = point_count
            .checked_mul(3)
            .and_then(|count| count.checked_mul(2))
            .ok_or_else(|| ColorError::invalid("RGB-table sample size overflow"))?;
        let samples_end = 16usize
            .checked_add(samples_size)
            .ok_or_else(|| ColorError::invalid("RGB-table offset overflow"))?;
        let required_size = samples_end
            .checked_add(28)
            .ok_or_else(|| ColorError::invalid("RGB-table size overflow"))?;
        if data.len() < required_size {
            return Err(ColorError::invalid(format!(
                "truncated RGB table: got {} bytes, need {required_size}",
                data.len()
            )));
        }

        let identity: Vec<u16> = (0..divisions)
            .map(|index| {
                let numerator = (index as u64) * u64::from(u16::MAX) + (divisions >> 1) as u64;
                (numerator / (divisions - 1) as u64) as u16
            })
            .collect();
        let mut samples = Vec::with_capacity(point_count);
        let sample_bytes = &data[16..samples_end];
        for (point, delta_bytes) in sample_bytes.chunks_exact(6).enumerate() {
            let bases = if dimensions == 1 {
                [identity[point]; 3]
            } else {
                let blue = point % divisions;
                let green = (point / divisions) % divisions;
                let red = point / (divisions * divisions);
                [identity[red], identity[green], identity[blue]]
            };
            samples.push([
                read_u16_from(delta_bytes, 0).wrapping_add(bases[0]),
                read_u16_from(delta_bytes, 2).wrapping_add(bases[1]),
                read_u16_from(delta_bytes, 4).wrapping_add(bases[2]),
            ]);
        }

        let primaries = read_u32(data, samples_end)?;
        let gamma = read_u32(data, samples_end + 4)?;
        let gamut = read_u32(data, samples_end + 8)?;
        let minimum_amount = read_f64(data, samples_end + 12)?;
        let maximum_amount = read_f64(data, samples_end + 20)?;
        let flags = if data.len() >= samples_end + 32 {
            read_u32(data, samples_end + 28)?
        } else {
            0
        };
        if primaries > 4 {
            return Err(ColorError::invalid(format!(
                "unknown primaries value {primaries}"
            )));
        }
        if gamma > 4 {
            return Err(ColorError::invalid(format!("unknown gamma value {gamma}")));
        }
        if gamut > 1 {
            return Err(ColorError::invalid(format!("unknown gamut value {gamut}")));
        }

        Ok(Self {
            dimensions,
            divisions,
            samples,
            primaries,
            gamma,
            gamut,
            minimum_amount,
            maximum_amount,
            flags,
        })
    }

    pub const fn dimensions(&self) -> u32 {
        self.dimensions
    }

    pub const fn divisions(&self) -> usize {
        self.divisions
    }

    pub const fn primaries(&self) -> u32 {
        self.primaries
    }

    pub const fn gamma(&self) -> u32 {
        self.gamma
    }

    pub const fn gamut(&self) -> u32 {
        self.gamut
    }

    pub const fn amount_range(&self) -> [f64; 2] {
        [self.minimum_amount, self.maximum_amount]
    }

    pub const fn flags(&self) -> u32 {
        self.flags
    }

    pub fn samples(&self) -> &[[u16; 3]] {
        &self.samples
    }

    /// Apply tetrahedral interpolation to encoded RGB pixels in place.
    pub fn apply_encoded_in_place(&self, rgb: &mut [f32], amount: f64) -> Result<(), ColorError> {
        validate_rgb_buffer(rgb)?;
        self.validate_application(amount)?;
        for pixel in rgb.chunks_exact_mut(3) {
            let source = [
                f64::from(pixel[0]).clamp(0.0, 1.0),
                f64::from(pixel[1]).clamp(0.0, 1.0),
                f64::from(pixel[2]).clamp(0.0, 1.0),
            ];
            let mut result = self.interpolate(source);
            if amount != 1.0 {
                for channel in 0..3 {
                    result[channel] = (source[channel]
                        + amount * (result[channel] - source[channel]))
                        .clamp(0.0, 1.0);
                }
            }
            pixel.copy_from_slice(&[result[0] as f32, result[1] as f32, result[2] as f32]);
        }
        Ok(())
    }

    /// Apply the X-T5/X100VI enhanced table in its declared DNG stage.
    ///
    /// Input and output are normalized linear ProPhoto/D50. The only scratch
    /// storage is a handful of three-component f64 values per pixel.
    pub fn apply_linear_prophoto_in_place(
        &self,
        rgb: &mut [f32],
        amount: f64,
    ) -> Result<(), ColorError> {
        validate_rgb_buffer(rgb)?;
        self.validate_application(amount)?;
        if self.primaries != PRIMARIES_ADOBE_RGB || self.gamma != GAMMA_DNG_22 {
            return Err(ColorError::Unsupported(format!(
                "linear-ProPhoto application requires Adobe RGB primaries (1) and DNG gamma 2.2 (3); got {} and {}",
                self.primaries, self.gamma
            )));
        }
        for pixel in rgb.chunks_exact_mut(3) {
            let prophoto = [
                f64::from(pixel[0]),
                f64::from(pixel[1]),
                f64::from(pixel[2]),
            ];
            let mut adobe_linear = matrix_multiply(PROPHOTO_TO_ADOBE, prophoto);
            adobe_linear.iter_mut().for_each(|value| {
                *value = value.clamp(0.0, 1.0);
            });
            let encoded = adobe_linear.map(dng_gamma22_encode);
            let mut transformed = self.interpolate(encoded);
            if amount != 1.0 {
                for channel in 0..3 {
                    transformed[channel] = (encoded[channel]
                        + amount * (transformed[channel] - encoded[channel]))
                        .clamp(0.0, 1.0);
                }
            }
            let decoded = transformed.map(dng_gamma22_decode);
            let mut output = matrix_multiply(ADOBE_TO_PROPHOTO, decoded);
            output.iter_mut().for_each(|value| {
                *value = value.clamp(0.0, 1.0);
            });
            pixel.copy_from_slice(&[output[0] as f32, output[1] as f32, output[2] as f32]);
        }
        Ok(())
    }

    fn validate_application(&self, amount: f64) -> Result<(), ColorError> {
        if self.dimensions != DIMENSIONS_RGB {
            return Err(ColorError::Unsupported(
                "only 3D RGB tables can be applied".to_owned(),
            ));
        }
        if !amount.is_finite() || amount < self.minimum_amount || amount > self.maximum_amount {
            return Err(ColorError::AmountOutOfRange {
                amount,
                minimum: self.minimum_amount,
                maximum: self.maximum_amount,
            });
        }
        Ok(())
    }

    #[allow(clippy::many_single_char_names)]
    fn interpolate(&self, rgb: [f64; 3]) -> [f64; 3] {
        let scale = (self.divisions - 1) as f64;
        let scaled = [rgb[0] * scale, rgb[1] * scale, rgb[2] * scale];
        let indexes =
            scaled.map(|value| (value.floor() as usize).min(self.divisions.saturating_sub(2)));
        let fractions = [
            scaled[0] - indexes[0] as f64,
            scaled[1] - indexes[1] as f64,
            scaled[2] - indexes[2] as f64,
        ];
        let [rf, gf, bf] = fractions;
        let (offset_1, offset_2, f1, f2, f3) = if gf >= rf {
            if bf >= gf {
                ([0, 0, 1], [0, 1, 1], bf, gf, rf)
            } else if bf >= rf {
                ([0, 1, 0], [0, 1, 1], gf, bf, rf)
            } else {
                ([0, 1, 0], [1, 1, 0], gf, rf, bf)
            }
        } else if bf >= rf {
            ([0, 0, 1], [1, 0, 1], bf, rf, gf)
        } else if bf >= gf {
            ([1, 0, 0], [1, 0, 1], rf, bf, gf)
        } else {
            ([1, 0, 0], [1, 1, 0], rf, gf, bf)
        };
        let base = self.sample(indexes);
        let sample_1 = self.sample([
            indexes[0] + offset_1[0],
            indexes[1] + offset_1[1],
            indexes[2] + offset_1[2],
        ]);
        let sample_2 = self.sample([
            indexes[0] + offset_2[0],
            indexes[1] + offset_2[1],
            indexes[2] + offset_2[2],
        ]);
        let sample_3 = self.sample([indexes[0] + 1, indexes[1] + 1, indexes[2] + 1]);
        let weights = [1.0 - f1, f1 - f2, f2 - f3, f3];
        [
            weights[0] * base[0]
                + weights[1] * sample_1[0]
                + weights[2] * sample_2[0]
                + weights[3] * sample_3[0],
            weights[0] * base[1]
                + weights[1] * sample_1[1]
                + weights[2] * sample_2[1]
                + weights[3] * sample_3[1],
            weights[0] * base[2]
                + weights[1] * sample_1[2]
                + weights[2] * sample_2[2]
                + weights[3] * sample_3[2],
        ]
    }

    fn sample(&self, indexes: [usize; 3]) -> [f64; 3] {
        let index = (indexes[0] * self.divisions + indexes[1]) * self.divisions + indexes[2];
        let sample = self.samples[index];
        [
            f64::from(sample[0]) / f64::from(u16::MAX),
            f64::from(sample[1]) / f64::from(u16::MAX),
            f64::from(sample[2]) / f64::from(u16::MAX),
        ]
    }
}

fn matrix_multiply(matrix: [[f64; 3]; 3], value: [f64; 3]) -> [f64; 3] {
    [
        value[0] * matrix[0][0] + value[1] * matrix[0][1] + value[2] * matrix[0][2],
        value[0] * matrix[1][0] + value[1] * matrix[1][1] + value[2] * matrix[1][2],
        value[0] * matrix[2][0] + value[1] * matrix[2][1] + value[2] * matrix[2][2],
    ]
}

#[allow(clippy::many_single_char_names)]
fn spline_segment(x: f64, x0: f64, y0: f64, slope0: f64, x1: f64, y1: f64, slope1: f64) -> f64 {
    let width = x1 - x0;
    let b = (x - x0) / width;
    let c = (x1 - x) / width;
    (y0 * (2.0 - c + b) + slope0 * width * b) * c * c
        + (y1 * (2.0 - b + c) - slope1 * width * c) * b * b
}

fn dng_gamma22_encode(value: f64) -> f64 {
    let value = value.max(0.0);
    if value <= 0.003_480_073_1 {
        spline_segment(
            value,
            0.0,
            0.0,
            32.0,
            0.003_480_073_1,
            0.076_302_745_8,
            9.966_189_007_5,
        )
    } else {
        value.powf(1.0 / 2.2)
    }
}

fn dng_gamma22_decode(value: f64) -> f64 {
    let value = value.max(0.0);
    if value <= 0.0 || value >= 0.076_302_745_8 {
        return value.powf(2.2);
    }
    let mut lower = 0.0;
    let mut upper = 0.003_480_073_1;
    for _ in 0..32 {
        let middle = (lower + upper) * 0.5;
        let trial = spline_segment(
            middle,
            0.0,
            0.0,
            32.0,
            0.003_480_073_1,
            0.076_302_745_8,
            9.966_189_007_5,
        );
        if trial < value {
            lower = middle;
        } else {
            upper = middle;
        }
    }
    (lower + upper) * 0.5
}

fn read_u16_from(data: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes(
        data[offset..offset + 2]
            .try_into()
            .expect("checked RGB-table sample"),
    )
}

fn read_u32(data: &[u8], offset: usize) -> Result<u32, ColorError> {
    let bytes = data
        .get(offset..offset.saturating_add(4))
        .ok_or_else(|| ColorError::invalid("truncated RGB table"))?;
    Ok(u32::from_le_bytes(
        bytes.try_into().expect("four-byte checked slice"),
    ))
}

fn read_f64(data: &[u8], offset: usize) -> Result<f64, ColorError> {
    let bytes = data
        .get(offset..offset.saturating_add(8))
        .ok_or_else(|| ColorError::invalid("truncated RGB table"))?;
    Ok(f64::from_le_bytes(
        bytes.try_into().expect("eight-byte checked slice"),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn identity_payload(divisions: usize) -> Vec<u8> {
        let point_count = divisions.pow(3);
        let mut payload = Vec::new();
        payload.extend_from_slice(&1u32.to_le_bytes());
        payload.extend_from_slice(&1u32.to_le_bytes());
        payload.extend_from_slice(&3u32.to_le_bytes());
        payload.extend_from_slice(&(divisions as u32).to_le_bytes());
        payload.resize(16 + point_count * 3 * 2, 0);
        payload.extend_from_slice(&1u32.to_le_bytes());
        payload.extend_from_slice(&3u32.to_le_bytes());
        payload.extend_from_slice(&0u32.to_le_bytes());
        payload.extend_from_slice(&0.0f64.to_le_bytes());
        payload.extend_from_slice(&2.0f64.to_le_bytes());
        payload.extend_from_slice(&0u32.to_le_bytes());
        payload
    }

    fn assert_close(actual: &[f32], expected: &[f32], tolerance: f32) {
        assert_eq!(actual.len(), expected.len());
        for (index, (actual, expected)) in actual.iter().zip(expected).enumerate() {
            assert!(
                (actual - expected).abs() <= tolerance,
                "index {index}: expected {expected}, got {actual}"
            );
        }
    }

    #[test]
    fn identity_table_decodes_and_applies_like_python() {
        let table = RgbTable::from_bytes(&identity_payload(4)).expect("identity table");
        let mut pixels = [0.0, 0.25, 1.0, 0.2, 0.4, 0.8, 1.0, 1.0, 1.0];
        let source = pixels;
        table
            .apply_encoded_in_place(&mut pixels, 1.0)
            .expect("encoded application");
        assert_close(&pixels, &source, 2.0e-5);
    }

    #[test]
    fn identity_round_trips_linear_prophoto_gray_like_python() {
        let table = RgbTable::from_bytes(&identity_payload(4)).expect("identity table");
        let mut pixels = [0.01, 0.01, 0.01, 0.18, 0.18, 0.18, 0.5, 0.5, 0.5];
        let source = pixels;
        table
            .apply_linear_prophoto_in_place(&mut pixels, 1.0)
            .expect("linear application");
        assert_close(&pixels, &source, 2.0e-6);
    }

    #[test]
    fn tetrahedral_interpolation_covers_all_six_orderings() {
        let divisions = 3usize;
        let payload = identity_payload(divisions);
        // Identity deltas are enough to distinguish all case orderings while
        // retaining an analytically known result.
        let table = RgbTable::from_bytes(&payload).expect("identity table");
        let mut pixels = [
            0.2, 0.4, 0.7, 0.2, 0.7, 0.4, 0.4, 0.7, 0.2, 0.4, 0.2, 0.7, 0.7, 0.2, 0.4, 0.7, 0.4,
            0.2,
        ];
        let source = pixels;
        table
            .apply_encoded_in_place(&mut pixels, 1.0)
            .expect("tetrahedral interpolation");
        assert_close(&pixels, &source, 2.0e-5);
    }

    #[test]
    fn amount_is_validated_before_tile_mutation() {
        let table = RgbTable::from_bytes(&identity_payload(4)).expect("identity table");
        let original = [0.1, 0.2, 0.3];
        let mut pixel = original;
        assert!(matches!(
            table.apply_encoded_in_place(&mut pixel, 3.0),
            Err(ColorError::AmountOutOfRange { .. })
        ));
        assert_eq!(pixel, original);
    }
}
