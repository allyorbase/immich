//! Adobe DCP creative tables and hue-preserving profile tone curves.

use super::{validate_rgb_buffer, ColorError};

const TAG_UNIQUE_CAMERA_MODEL: u16 = 50_708;
const TAG_COLOR_MATRIX_1: u16 = 50_721;
const TAG_COLOR_MATRIX_2: u16 = 50_722;
const TAG_CALIBRATION_ILLUMINANT_1: u16 = 50_778;
const TAG_CALIBRATION_ILLUMINANT_2: u16 = 50_779;
const TAG_PROFILE_HUE_SAT_MAP_DIMS: u16 = 50_937;
const TAG_PROFILE_HUE_SAT_MAP_DATA_1: u16 = 50_938;
const TAG_PROFILE_HUE_SAT_MAP_DATA_2: u16 = 50_939;
const TAG_PROFILE_TONE_CURVE: u16 = 50_940;
const TAG_PROFILE_LOOK_TABLE_DIMS: u16 = 50_981;
const TAG_PROFILE_LOOK_TABLE_DATA: u16 = 50_982;
const TAG_PROFILE_NAME: u16 = 50_936;
const TAG_FORWARD_MATRIX_1: u16 = 50_964;
const TAG_FORWARD_MATRIX_2: u16 = 50_965;
const TAG_PROFILE_HUE_SAT_MAP_ENCODING: u16 = 51_107;
const TAG_PROFILE_LOOK_TABLE_ENCODING: u16 = 51_108;
const TAG_BASELINE_EXPOSURE_OFFSET: u16 = 51_109;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ValueEncoding {
    Linear,
    Srgb,
}

impl ValueEncoding {
    fn from_code(code: u32, name: &str) -> Result<Self, ColorError> {
        match code {
            0 => Ok(Self::Linear),
            1 => Ok(Self::Srgb),
            _ => Err(ColorError::Unsupported(format!(
                "unsupported {name} encoding {code}"
            ))),
        }
    }
}

/// A DCP HSV adjustment table in value-major, hue, saturation order.
#[derive(Debug, Clone)]
pub struct HsvMap {
    hue_divisions: usize,
    saturation_divisions: usize,
    value_divisions: usize,
    encoding: ValueEncoding,
    entries: Vec<[f32; 3]>,
}

impl HsvMap {
    pub fn new(
        hue_divisions: usize,
        saturation_divisions: usize,
        value_divisions: usize,
        encoding: ValueEncoding,
        entries: Vec<[f32; 3]>,
    ) -> Result<Self, ColorError> {
        if hue_divisions < 2 || saturation_divisions < 2 || value_divisions == 0 {
            return Err(ColorError::invalid(format!(
                "unsupported HSV-table dimensions ({hue_divisions}, {saturation_divisions}, {value_divisions})"
            )));
        }
        let expected = hue_divisions
            .checked_mul(saturation_divisions)
            .and_then(|count| count.checked_mul(value_divisions))
            .ok_or_else(|| ColorError::invalid("HSV-table dimensions overflow"))?;
        if entries.len() != expected {
            return Err(ColorError::invalid(format!(
                "HSV table contains {} entries; expected {expected}",
                entries.len()
            )));
        }
        if entries.iter().flatten().any(|value| !value.is_finite()) {
            return Err(ColorError::invalid("HSV table contains a non-finite value"));
        }
        Ok(Self {
            hue_divisions,
            saturation_divisions,
            value_divisions,
            encoding,
            entries,
        })
    }

    pub const fn dimensions(&self) -> [usize; 3] {
        [
            self.hue_divisions,
            self.saturation_divisions,
            self.value_divisions,
        ]
    }

    pub const fn encoding(&self) -> ValueEncoding {
        self.encoding
    }

    pub fn entries(&self) -> &[[f32; 3]] {
        &self.entries
    }

    /// Apply the table directly to normalized, linear ProPhoto/D50 pixels.
    ///
    /// Validation happens before the first write, so invalid input cannot
    /// leave a partially transformed tile. Per-pixel scratch is constant.
    pub fn apply_in_place(&self, rgb: &mut [f32]) -> Result<(), ColorError> {
        validate_normalized_rgb(rgb)?;
        for pixel in rgb.chunks_exact_mut(3) {
            let output = self.apply_pixel([pixel[0], pixel[1], pixel[2]]);
            pixel.copy_from_slice(&output);
        }
        Ok(())
    }

    fn sample(&self, value: usize, hue: usize, saturation: usize) -> [f64; 3] {
        let index = (value * self.hue_divisions + hue) * self.saturation_divisions + saturation;
        let sample = self.entries[index];
        [
            f64::from(sample[0]),
            f64::from(sample[1]),
            f64::from(sample[2]),
        ]
    }

    #[allow(clippy::many_single_char_names)]
    fn apply_pixel(&self, pixel: [f32; 3]) -> [f32; 3] {
        let (mut hue, mut saturation, value) = rgb_to_hsv([
            f64::from(pixel[0]),
            f64::from(pixel[1]),
            f64::from(pixel[2]),
        ]);
        let mut encoded_value = match self.encoding {
            ValueEncoding::Linear => value,
            ValueEncoding::Srgb => srgb_encode(value),
        };

        let hue_scaled = hue * (self.hue_divisions as f64 / 6.0);
        let saturation_scaled = saturation * (self.saturation_divisions - 1) as f64;
        let value_scaled = encoded_value * self.value_divisions.saturating_sub(1) as f64;

        let hue_0 = (hue_scaled.floor() as usize).min(self.hue_divisions - 1);
        let hue_1 = (hue_0 + 1) % self.hue_divisions;
        let saturation_0 = (saturation_scaled.floor() as usize).min(self.saturation_divisions - 2);
        let saturation_1 = saturation_0 + 1;
        let (value_0, value_1, value_fraction) = if self.value_divisions == 1 {
            (0, 0, 0.0)
        } else {
            let lower = (value_scaled.floor() as usize).min(self.value_divisions - 2);
            (lower, lower + 1, value_scaled - lower as f64)
        };

        let hue_fraction = hue_scaled - hue_0 as f64;
        let saturation_fraction = saturation_scaled - saturation_0 as f64;
        let lower = self.interpolate_saturation(
            value_0,
            value_1,
            hue_0,
            hue_1,
            saturation_0,
            hue_fraction,
            value_fraction,
        );
        let upper = self.interpolate_saturation(
            value_0,
            value_1,
            hue_0,
            hue_1,
            saturation_1,
            hue_fraction,
            value_fraction,
        );
        let modifications = lerp3(lower, upper, saturation_fraction);

        hue += modifications[0] * (6.0 / 360.0);
        saturation = (saturation * modifications[1]).min(1.0);
        encoded_value = (encoded_value * modifications[2]).clamp(0.0, 1.0);
        let output_value = match self.encoding {
            ValueEncoding::Linear => encoded_value,
            ValueEncoding::Srgb => srgb_decode(encoded_value),
        };
        let output = hsv_to_rgb(hue, saturation, output_value);
        [output[0] as f32, output[1] as f32, output[2] as f32]
    }

    #[allow(clippy::too_many_arguments)]
    fn interpolate_saturation(
        &self,
        value_0: usize,
        value_1: usize,
        hue_0: usize,
        hue_1: usize,
        saturation: usize,
        hue_fraction: f64,
        value_fraction: f64,
    ) -> [f64; 3] {
        let at_value_0 = lerp3(
            self.sample(value_0, hue_0, saturation),
            self.sample(value_0, hue_1, saturation),
            hue_fraction,
        );
        let at_value_1 = lerp3(
            self.sample(value_1, hue_0, saturation),
            self.sample(value_1, hue_1, saturation),
            hue_fraction,
        );
        lerp3(at_value_0, at_value_1, value_fraction)
    }
}

/// Adobe's natural cubic-spline profile curve and BaselineRGBTone operation.
#[derive(Debug, Clone)]
pub struct ToneCurve {
    x: Vec<f64>,
    y: Vec<f64>,
    slopes: Vec<f64>,
}

impl ToneCurve {
    pub fn new(points: &[[f64; 2]]) -> Result<Self, ColorError> {
        if points.len() < 2 {
            return Err(ColorError::invalid(
                "tone curve must contain at least two points",
            ));
        }
        if points
            .iter()
            .flatten()
            .any(|coordinate| !coordinate.is_finite())
        {
            return Err(ColorError::invalid(
                "tone curve contains a non-finite value",
            ));
        }
        let x: Vec<_> = points.iter().map(|point| point[0]).collect();
        let y: Vec<_> = points.iter().map(|point| point[1]).collect();
        if x.windows(2).any(|pair| pair[1] <= pair[0]) {
            return Err(ColorError::invalid(
                "tone-curve knots must be strictly increasing",
            ));
        }
        let slopes = solve_spline_slopes(&x, &y);
        Ok(Self { x, y, slopes })
    }

    pub fn points(&self) -> impl Iterator<Item = [f64; 2]> + '_ {
        self.x
            .iter()
            .copied()
            .zip(self.y.iter().copied())
            .map(|(x, y)| [x, y])
    }

    pub fn evaluate(&self, value: f64) -> f64 {
        evaluate_spline(value, &self.x, &self.y, &self.slopes)
    }

    pub fn apply_in_place(&self, rgb: &mut [f32]) -> Result<(), ColorError> {
        validate_rgb_buffer(rgb)?;
        for pixel in rgb.chunks_exact_mut(3) {
            let pinned = [
                f64::from(pixel[0]).clamp(0.0, 1.0),
                f64::from(pixel[1]).clamp(0.0, 1.0),
                f64::from(pixel[2]).clamp(0.0, 1.0),
            ];
            let low = pinned[0].min(pinned[1]).min(pinned[2]);
            let high = pinned[0].max(pinned[1]).max(pinned[2]);
            let curved_low = self.evaluate(low);
            let curved_high = self.evaluate(high);
            let scale = if high > low {
                (curved_high - curved_low) / (high - low)
            } else {
                0.0
            };
            for (destination, source) in pixel.iter_mut().zip(pinned) {
                *destination = (curved_low + (source - low) * scale) as f32;
            }
        }
        Ok(())
    }
}

/// Creative stages decoded from a little-endian Adobe DCP/TIFF payload.
#[derive(Debug, Clone)]
pub struct DcpProfile {
    protected: bool,
    unique_camera_model: Option<String>,
    profile_name: Option<String>,
    baseline_exposure_offset: Option<f64>,
    calibration_illuminants: [Option<u32>; 2],
    color_matrices: [Option<[[f64; 3]; 3]>; 2],
    forward_matrices: [Option<[[f64; 3]; 3]>; 2],
    hue_sat_maps: [Option<HsvMap>; 2],
    look_table: Option<HsvMap>,
    tone_curve: Option<ToneCurve>,
}

impl DcpProfile {
    pub fn from_bytes(data: &[u8]) -> Result<Self, ColorError> {
        let entries = parse_ifd(data)?;
        let unique_camera_model = optional_ascii(&entries, TAG_UNIQUE_CAMERA_MODEL)?;
        let profile_name = optional_ascii(&entries, TAG_PROFILE_NAME)?;
        let calibration_illuminants = [
            optional_integer(&entries, TAG_CALIBRATION_ILLUMINANT_1)?,
            optional_integer(&entries, TAG_CALIBRATION_ILLUMINANT_2)?,
        ];
        let color_matrices = [
            optional_matrix(&entries, TAG_COLOR_MATRIX_1)?,
            optional_matrix(&entries, TAG_COLOR_MATRIX_2)?,
        ];
        let forward_matrices = [
            optional_matrix(&entries, TAG_FORWARD_MATRIX_1)?,
            optional_matrix(&entries, TAG_FORWARD_MATRIX_2)?,
        ];
        let hue_dimensions = optional_dimensions(&entries, TAG_PROFILE_HUE_SAT_MAP_DIMS)?;
        let look_dimensions = optional_dimensions(&entries, TAG_PROFILE_LOOK_TABLE_DIMS)?;
        let hue_encoding = ValueEncoding::from_code(
            optional_integer(&entries, TAG_PROFILE_HUE_SAT_MAP_ENCODING)?.unwrap_or(0),
            "ProfileHueSatMap",
        )?;
        let look_encoding = ValueEncoding::from_code(
            optional_integer(&entries, TAG_PROFILE_LOOK_TABLE_ENCODING)?.unwrap_or(0),
            "ProfileLookTable",
        )?;

        let hue_sat_map_1 = optional_hsv_map(
            &entries,
            hue_dimensions,
            TAG_PROFILE_HUE_SAT_MAP_DATA_1,
            hue_encoding,
            false,
        )?;
        let hue_sat_map_2 = optional_hsv_map(
            &entries,
            hue_dimensions,
            TAG_PROFILE_HUE_SAT_MAP_DATA_2,
            hue_encoding,
            false,
        )?;
        let look_table = optional_hsv_map(
            &entries,
            look_dimensions,
            TAG_PROFILE_LOOK_TABLE_DATA,
            look_encoding,
            true,
        )?;
        let tone_values = optional_floats(&entries, TAG_PROFILE_TONE_CURVE)?;
        let tone_curve = match tone_values {
            Some(values) => {
                if values.len() < 4 || values.len() % 2 != 0 {
                    return Err(ColorError::invalid(
                        "DCP does not contain a valid ProfileToneCurve",
                    ));
                }
                let points: Vec<_> = values
                    .chunks_exact(2)
                    .map(|point| [point[0], point[1]])
                    .collect();
                Some(ToneCurve::new(&points)?)
            }
            None => None,
        };
        let baseline_exposure_offset = optional_rationals(&entries, TAG_BASELINE_EXPOSURE_OFFSET)?
            .and_then(|values| values.into_iter().next());
        if baseline_exposure_offset.is_some_and(|value| !value.is_finite()) {
            return Err(ColorError::invalid(
                "DCP BaselineExposureOffset is not finite",
            ));
        }

        Ok(Self {
            protected: data.starts_with(b"IIRC"),
            unique_camera_model,
            profile_name,
            baseline_exposure_offset,
            calibration_illuminants,
            color_matrices,
            forward_matrices,
            hue_sat_maps: [hue_sat_map_1, hue_sat_map_2],
            look_table,
            tone_curve,
        })
    }

    pub const fn is_protected(&self) -> bool {
        self.protected
    }

    pub const fn baseline_exposure_offset(&self) -> Option<f64> {
        self.baseline_exposure_offset
    }

    pub fn unique_camera_model(&self) -> Option<&str> {
        self.unique_camera_model.as_deref()
    }

    pub fn profile_name(&self) -> Option<&str> {
        self.profile_name.as_deref()
    }

    pub fn calibration_illuminant(&self, index: usize) -> Option<u32> {
        self.calibration_illuminants.get(index).copied().flatten()
    }

    pub fn color_matrix(&self, index: usize) -> Option<[[f64; 3]; 3]> {
        self.color_matrices.get(index).copied().flatten()
    }

    pub fn forward_matrix(&self, index: usize) -> Option<[[f64; 3]; 3]> {
        self.forward_matrices.get(index).copied().flatten()
    }

    pub fn hue_sat_map(&self, index: usize) -> Option<&HsvMap> {
        self.hue_sat_maps.get(index).and_then(Option::as_ref)
    }

    pub const fn look_table(&self) -> Option<&HsvMap> {
        self.look_table.as_ref()
    }

    pub const fn tone_curve(&self) -> Option<&ToneCurve> {
        self.tone_curve.as_ref()
    }

    pub fn apply_hue_sat_map_in_place(
        &self,
        index: usize,
        rgb: &mut [f32],
    ) -> Result<(), ColorError> {
        let table = self
            .hue_sat_map(index)
            .ok_or(ColorError::MissingData("requested ProfileHueSatMap"))?;
        table.apply_in_place(rgb)
    }

    pub fn apply_look_table_in_place(&self, rgb: &mut [f32]) -> Result<(), ColorError> {
        self.look_table
            .as_ref()
            .ok_or(ColorError::MissingData("ProfileLookTable"))?
            .apply_in_place(rgb)
    }

    pub fn apply_tone_curve_in_place(&self, rgb: &mut [f32]) -> Result<(), ColorError> {
        self.tone_curve
            .as_ref()
            .ok_or(ColorError::MissingData("ProfileToneCurve"))?
            .apply_in_place(rgb)
    }

    /// Apply the same creative-stage ordering as Python: look table, then tone.
    pub fn apply_look_and_tone_in_place(&self, rgb: &mut [f32]) -> Result<(), ColorError> {
        // Validate both stages before mutation, preserving transactional error
        // behavior if a malformed profile omitted one of the required stages.
        let look_table = self
            .look_table
            .as_ref()
            .ok_or(ColorError::MissingData("ProfileLookTable"))?;
        let tone_curve = self
            .tone_curve
            .as_ref()
            .ok_or(ColorError::MissingData("ProfileToneCurve"))?;
        look_table.apply_in_place(rgb)?;
        tone_curve.apply_in_place(rgb)
    }
}

fn validate_normalized_rgb(rgb: &[f32]) -> Result<(), ColorError> {
    validate_rgb_buffer(rgb)?;
    for (pixel_index, pixel) in rgb.chunks_exact(3).enumerate() {
        for (channel, value) in pixel.iter().copied().enumerate() {
            if !value.is_finite() {
                return Err(ColorError::NonFiniteInput {
                    pixel: pixel_index,
                    channel,
                });
            }
            if !(0.0..=1.0).contains(&value) {
                return Err(ColorError::OutOfRangeInput {
                    pixel: pixel_index,
                    channel,
                    value,
                });
            }
        }
    }
    Ok(())
}

#[allow(clippy::many_single_char_names, clippy::float_cmp)]
fn rgb_to_hsv(rgb: [f64; 3]) -> (f64, f64, f64) {
    let [r, g, b] = rgb;
    let value = r.max(g).max(b);
    let minimum = r.min(g).min(b);
    let gap = value - minimum;
    if gap <= 0.0 {
        return (0.0, 0.0, value);
    }
    let saturation = gap / value;
    let hue = if r == value {
        let red_hue = (g - b) / gap;
        if red_hue < 0.0 {
            red_hue + 6.0
        } else {
            red_hue
        }
    } else if g == value {
        2.0 + (b - r) / gap
    } else {
        4.0 + (r - g) / gap
    };
    (hue, saturation, value)
}

#[allow(clippy::many_single_char_names)]
fn hsv_to_rgb(hue: f64, saturation: f64, value: f64) -> [f64; 3] {
    if saturation <= 0.0 {
        return [value; 3];
    }
    // IEEE rounding can turn the remainder of a tiny negative hue into
    // exactly 6.0. HSV is cyclic, so normalize that endpoint back to zero;
    // leaving it as sector 6 caused NumPy's old masked implementation to
    // return uninitialized pixels because it only populated sectors 0..=5.
    let remainder = hue.rem_euclid(6.0);
    let wrapped = if remainder >= 6.0 { 0.0 } else { remainder };
    let sector = wrapped.floor() as u8;
    let fraction = wrapped - f64::from(sector);
    let low = value * (1.0 - saturation);
    let falling = value * (1.0 - saturation * fraction);
    let rising = value * (1.0 - saturation * (1.0 - fraction));
    match sector {
        0 => [value, rising, low],
        1 => [falling, value, low],
        2 => [low, value, rising],
        3 => [low, falling, value],
        4 => [rising, low, value],
        _ => [value, low, falling],
    }
}

fn lerp3(left: [f64; 3], right: [f64; 3], amount: f64) -> [f64; 3] {
    [
        (1.0 - amount) * left[0] + amount * right[0],
        (1.0 - amount) * left[1] + amount * right[1],
        (1.0 - amount) * left[2] + amount * right[2],
    ]
}

fn srgb_encode(value: f64) -> f64 {
    let value = value.max(0.0);
    if value <= 0.003_130_8 {
        value * 12.92
    } else {
        1.055 * value.powf(1.0 / 2.4) - 0.055
    }
}

fn srgb_decode(value: f64) -> f64 {
    let value = value.max(0.0);
    if value <= 0.040_45 {
        value / 12.92
    } else {
        ((value + 0.055) / 1.055).powf(2.4)
    }
}

fn solve_spline_slopes(x: &[f64], y: &[f64]) -> Vec<f64> {
    let count = x.len();
    let mut slopes = vec![0.0; count];
    let mut width = x[1] - x[0];
    let mut secant = (y[1] - y[0]) / width;
    slopes[0] = secant;

    for index in 2..count {
        let next_width = x[index] - x[index - 1];
        let next_secant = (y[index] - y[index - 1]) / next_width;
        slopes[index - 1] = (secant * next_width + next_secant * width) / (width + next_width);
        width = next_width;
        secant = next_secant;
    }

    slopes[count - 1] = 2.0 * secant - slopes[count - 2];
    slopes[0] = 2.0 * slopes[0] - slopes[1];

    if count > 2 {
        let mut e = vec![0.0; count];
        let mut f = vec![0.0; count];
        let mut g = vec![0.0; count];
        f[0] = 0.5;
        e[count - 1] = 0.5;
        g[0] = 0.75 * (slopes[0] + slopes[1]);
        g[count - 1] = 0.75 * (slopes[count - 2] + slopes[count - 1]);

        for index in 1..count - 1 {
            let span = (x[index + 1] - x[index - 1]) * 2.0;
            e[index] = (x[index + 1] - x[index]) / span;
            f[index] = (x[index] - x[index - 1]) / span;
            g[index] = 1.5 * slopes[index];
        }

        for index in 1..count {
            let scale = 1.0 - f[index - 1] * e[index];
            if index != count - 1 {
                f[index] /= scale;
            }
            g[index] = (g[index] - g[index - 1] * e[index]) / scale;
        }

        for index in (0..count - 1).rev() {
            g[index] -= f[index] * g[index + 1];
        }
        slopes = g;
    }
    slopes
}

fn evaluate_spline(value: f64, x: &[f64], y: &[f64], slopes: &[f64]) -> f64 {
    if value <= x[0] {
        return y[0];
    }
    if value >= x[x.len() - 1] {
        return y[y.len() - 1];
    }
    let upper = x.partition_point(|coordinate| *coordinate < value);
    let lower = upper - 1;
    let width = x[upper] - x[lower];
    let b = (value - x[lower]) / width;
    let c = (x[upper] - value) / width;
    (y[lower] * (2.0 - c + b) + slopes[lower] * width * b) * c * c
        + (y[upper] * (2.0 - b + c) - slopes[upper] * width * c) * b * b
}

#[derive(Debug)]
struct TiffEntry<'a> {
    tag: u16,
    value_type: u16,
    data: &'a [u8],
}

fn parse_ifd(data: &[u8]) -> Result<Vec<TiffEntry<'_>>, ColorError> {
    if data.len() < 10 || !data.starts_with(b"II") {
        return Err(ColorError::invalid("not a little-endian DCP/TIFF payload"));
    }
    if !matches!(data.get(..4), Some(b"IIRC" | b"II*\0")) {
        return Err(ColorError::invalid("unsupported DCP signature"));
    }
    let ifd_offset = read_u32(data, 4)? as usize;
    let entry_count = usize::from(read_u16(data, ifd_offset)?);
    let mut entries = Vec::with_capacity(entry_count);
    for index in 0..entry_count {
        let position = ifd_offset
            .checked_add(2)
            .and_then(|value| value.checked_add(index.checked_mul(12)?))
            .ok_or_else(|| ColorError::invalid("DCP IFD offset overflow"))?;
        let tag = read_u16(data, position)?;
        let value_type = read_u16(data, position + 2)?;
        let count = read_u32(data, position + 4)? as usize;
        let item_size: usize = match value_type {
            1 | 2 | 6 | 7 => 1,
            3 | 8 => 2,
            4 | 9 | 11 => 4,
            5 | 10 | 12 => 8,
            _ => {
                return Err(ColorError::invalid(format!(
                    "unsupported TIFF type {value_type} for tag {tag}"
                )))
            }
        };
        let byte_count = item_size
            .checked_mul(count)
            .ok_or_else(|| ColorError::invalid("DCP entry size overflow"))?;
        let value_offset = if byte_count <= 4 {
            position + 8
        } else {
            read_u32(data, position + 8)? as usize
        };
        let value_end = value_offset
            .checked_add(byte_count)
            .ok_or_else(|| ColorError::invalid("DCP entry offset overflow"))?;
        let entry_data = data.get(value_offset..value_end).ok_or_else(|| {
            ColorError::invalid(format!("tag {tag} data lies outside the DCP payload"))
        })?;
        entries.push(TiffEntry {
            tag,
            value_type,
            data: entry_data,
        });
    }
    Ok(entries)
}

fn find_entry<'entries, 'data>(
    entries: &'entries [TiffEntry<'data>],
    tag: u16,
) -> Option<&'entries TiffEntry<'data>> {
    entries.iter().find(|entry| entry.tag == tag)
}

fn optional_ascii(entries: &[TiffEntry<'_>], tag: u16) -> Result<Option<String>, ColorError> {
    let Some(entry) = find_entry(entries, tag) else {
        return Ok(None);
    };
    if entry.value_type != 2 {
        return Err(ColorError::invalid(format!(
            "tag {} is not an ASCII type",
            entry.tag
        )));
    }
    let bytes = entry.data.strip_suffix(&[0]).unwrap_or(entry.data);
    if bytes.contains(&0) {
        return Err(ColorError::invalid(format!(
            "tag {} contains an embedded NUL",
            entry.tag
        )));
    }
    let value = std::str::from_utf8(bytes)
        .map_err(|_| ColorError::invalid(format!("tag {} is not valid ASCII", entry.tag)))?;
    if !value.is_ascii() {
        return Err(ColorError::invalid(format!(
            "tag {} is not valid ASCII",
            entry.tag
        )));
    }
    Ok(Some(value.to_owned()))
}

fn optional_matrix(
    entries: &[TiffEntry<'_>],
    tag: u16,
) -> Result<Option<[[f64; 3]; 3]>, ColorError> {
    let Some(values) = optional_rationals(entries, tag)? else {
        return Ok(None);
    };
    if values.len() != 9 || values.iter().any(|value| !value.is_finite()) {
        return Err(ColorError::invalid(format!(
            "DCP matrix tag {tag} must contain exactly nine finite rationals"
        )));
    }
    Ok(Some([
        [values[0], values[1], values[2]],
        [values[3], values[4], values[5]],
        [values[6], values[7], values[8]],
    ]))
}

fn optional_dimensions(
    entries: &[TiffEntry<'_>],
    tag: u16,
) -> Result<Option<[usize; 3]>, ColorError> {
    let Some(entry) = find_entry(entries, tag) else {
        return Ok(None);
    };
    let values = entry_integers(entry)?;
    if values.len() != 3 {
        return Err(ColorError::invalid(format!(
            "DCP dimensions tag {tag} must contain exactly three values"
        )));
    }
    Ok(Some([
        values[0] as usize,
        values[1] as usize,
        values[2] as usize,
    ]))
}

fn optional_integer(entries: &[TiffEntry<'_>], tag: u16) -> Result<Option<u32>, ColorError> {
    let Some(entry) = find_entry(entries, tag) else {
        return Ok(None);
    };
    Ok(entry_integers(entry)?.first().copied())
}

fn entry_integers(entry: &TiffEntry<'_>) -> Result<Vec<u32>, ColorError> {
    match entry.value_type {
        1 => Ok(entry.data.iter().copied().map(u32::from).collect()),
        3 => entry
            .data
            .chunks_exact(2)
            .map(|chunk| Ok(u32::from(u16::from_le_bytes([chunk[0], chunk[1]]))))
            .collect(),
        4 => entry
            .data
            .chunks_exact(4)
            .map(|chunk| {
                Ok(u32::from_le_bytes(
                    chunk.try_into().expect("four-byte chunk"),
                ))
            })
            .collect(),
        _ => Err(ColorError::invalid(format!(
            "tag {} is not an unsigned integer type",
            entry.tag
        ))),
    }
}

fn optional_floats(entries: &[TiffEntry<'_>], tag: u16) -> Result<Option<Vec<f64>>, ColorError> {
    let Some(entry) = find_entry(entries, tag) else {
        return Ok(None);
    };
    let values = match entry.value_type {
        11 => entry
            .data
            .chunks_exact(4)
            .map(|chunk| {
                f64::from(f32::from_le_bytes(
                    chunk.try_into().expect("four-byte chunk"),
                ))
            })
            .collect(),
        12 => entry
            .data
            .chunks_exact(8)
            .map(|chunk| f64::from_le_bytes(chunk.try_into().expect("eight-byte chunk")))
            .collect(),
        _ => {
            return Err(ColorError::invalid(format!(
                "tag {} is not a floating-point type",
                entry.tag
            )))
        }
    };
    Ok(Some(values))
}

fn optional_rationals(entries: &[TiffEntry<'_>], tag: u16) -> Result<Option<Vec<f64>>, ColorError> {
    let Some(entry) = find_entry(entries, tag) else {
        return Ok(None);
    };
    if !matches!(entry.value_type, 5 | 10) {
        return Err(ColorError::invalid(format!(
            "tag {} is not a rational type",
            entry.tag
        )));
    }
    let mut values = Vec::with_capacity(entry.data.len() / 8);
    for pair in entry.data.chunks_exact(8) {
        let (numerator, denominator) = if entry.value_type == 5 {
            (
                f64::from(u32::from_le_bytes(
                    pair[0..4].try_into().expect("four-byte chunk"),
                )),
                f64::from(u32::from_le_bytes(
                    pair[4..8].try_into().expect("four-byte chunk"),
                )),
            )
        } else {
            (
                f64::from(i32::from_le_bytes(
                    pair[0..4].try_into().expect("four-byte chunk"),
                )),
                f64::from(i32::from_le_bytes(
                    pair[4..8].try_into().expect("four-byte chunk"),
                )),
            )
        };
        if denominator == 0.0 {
            return Err(ColorError::invalid(format!(
                "tag {} contains a zero rational denominator",
                entry.tag
            )));
        }
        values.push(numerator / denominator);
    }
    Ok(Some(values))
}

fn optional_hsv_map(
    entries: &[TiffEntry<'_>],
    dimensions: Option<[usize; 3]>,
    data_tag: u16,
    encoding: ValueEncoding,
    require_value_axis: bool,
) -> Result<Option<HsvMap>, ColorError> {
    let Some(values) = optional_floats(entries, data_tag)? else {
        return Ok(None);
    };
    let dimensions = dimensions.ok_or_else(|| {
        ColorError::invalid(format!("table data tag {data_tag} has no dimensions tag"))
    })?;
    if require_value_axis && dimensions[2] < 2 {
        return Err(ColorError::invalid(format!(
            "unsupported look-table dimensions {dimensions:?}"
        )));
    }
    if values.len() % 3 != 0 {
        return Err(ColorError::invalid(format!(
            "table data tag {data_tag} does not contain complete HSV triples"
        )));
    }
    let table_entries = values
        .chunks_exact(3)
        .map(|entry| [entry[0] as f32, entry[1] as f32, entry[2] as f32])
        .collect();
    Ok(Some(HsvMap::new(
        dimensions[0],
        dimensions[1],
        dimensions[2],
        encoding,
        table_entries,
    )?))
}

fn read_u16(data: &[u8], offset: usize) -> Result<u16, ColorError> {
    let bytes = data
        .get(offset..offset.saturating_add(2))
        .ok_or_else(|| ColorError::invalid("truncated DCP IFD"))?;
    Ok(u16::from_le_bytes(
        bytes.try_into().expect("two-byte checked slice"),
    ))
}

fn read_u32(data: &[u8], offset: usize) -> Result<u32, ColorError> {
    let bytes = data
        .get(offset..offset.saturating_add(4))
        .ok_or_else(|| ColorError::invalid("truncated DCP IFD"))?;
    Ok(u32::from_le_bytes(
        bytes.try_into().expect("four-byte checked slice"),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn nonlinear_tone_curve() -> ToneCurve {
        ToneCurve::new(&[
            [0.0, 0.0],
            [0.2, 0.06],
            [0.5, 0.36],
            [0.8, 0.78],
            [1.0, 1.0],
        ])
        .expect("valid test curve")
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
    fn baseline_tone_equal_channels_follow_curve() {
        let curve = nonlinear_tone_curve();
        let mut pixels = [
            0.0, 0.0, 0.0, 0.04, 0.04, 0.04, 0.18, 0.18, 0.18, 0.5, 0.5, 0.5, 0.91, 0.91, 0.91,
            1.0, 1.0, 1.0,
        ];
        curve.apply_in_place(&mut pixels).expect("tone application");
        let expected = [
            0.0,
            0.0,
            0.0,
            0.007_256_47,
            0.007_256_47,
            0.007_256_47,
            0.049_775_29,
            0.049_775_29,
            0.049_775_29,
            0.36,
            0.36,
            0.36,
            0.906_488_66,
            0.906_488_66,
            0.906_488_66,
            1.0,
            1.0,
            1.0,
        ];
        assert_close(&pixels, &expected, 2.0e-7);
    }

    #[test]
    fn baseline_tone_uses_one_min_max_mapping_for_all_channel_orders() {
        let curve = nonlinear_tone_curve();
        let permutations = [
            [0.13, 0.41, 0.87],
            [0.13, 0.87, 0.41],
            [0.41, 0.13, 0.87],
            [0.41, 0.87, 0.13],
            [0.87, 0.13, 0.41],
            [0.87, 0.41, 0.13],
        ];
        let mut pixels: Vec<f32> = permutations.into_iter().flatten().collect();
        curve.apply_in_place(&mut pixels).expect("tone application");
        let first = [pixels[0], pixels[1], pixels[2]];
        for (source, output) in permutations.iter().zip(pixels.chunks_exact(3)) {
            for channel in 0..3 {
                let reference_channel = permutations[0]
                    .iter()
                    .position(|value| *value == source[channel])
                    .expect("permutation member");
                assert!((output[channel] - first[reference_channel]).abs() <= 1.0e-7);
            }
        }
    }

    #[test]
    fn baseline_tone_pins_components_before_curve() {
        let curve = nonlinear_tone_curve();
        let mut pixel = [-0.25, 0.4, 1.5];
        curve.apply_in_place(&mut pixel).expect("tone application");
        assert_close(&pixel, &[0.0, 0.4, 1.0], 1.0e-7);
    }

    #[test]
    fn hsv_map_is_in_place_and_supports_single_value_dimension() {
        let mut entries = Vec::new();
        for hue in 0..2 {
            for saturation in 0..2 {
                entries.push([
                    if hue == 0 { 12.0 } else { -8.0 },
                    if saturation == 0 { 1.0 } else { 0.8 },
                    0.9,
                ]);
            }
        }
        let table =
            HsvMap::new(2, 2, 1, ValueEncoding::Linear, entries).expect("valid one-value map");
        let mut pixel = [0.7, 0.35, 0.2];
        table.apply_in_place(&mut pixel).expect("HSV application");
        assert_close(&pixel, &[0.63, 0.424_285_7, 0.244_285_72], 2.0e-6);
    }

    #[test]
    fn srgb_encoded_look_table_matches_python_value_interpolation() {
        let mut entries = Vec::new();
        for value in 0..3 {
            for hue in 0..3 {
                for saturation in 0..3 {
                    entries.push([
                        (hue * 7 + saturation * 2) as f32 - (value * 3) as f32,
                        0.85 + 0.05 * hue as f32 + 0.03 * saturation as f32 - 0.02 * value as f32,
                        0.9 + 0.04 * value as f32 + 0.01 * hue as f32 - 0.02 * saturation as f32,
                    ]);
                }
            }
        }
        let table =
            HsvMap::new(3, 3, 3, ValueEncoding::Srgb, entries).expect("valid encoded look table");
        let mut pixels = [
            0.02, 0.03, 0.04, 0.2, 0.4, 0.8, 0.95, 0.2, 0.1, 0.18, 0.18, 0.18, 0.0, 0.0, 0.0, 1.0,
            0.5, 0.25,
        ];
        table.apply_in_place(&mut pixels).expect("look application");
        let expected = [
            f32::from_bits(0x3c90_1cc5),
            f32::from_bits(0x3cb5_de95),
            f32::from_bits(0x3d0a_6449),
            f32::from_bits(0x3e56_f4af),
            f32::from_bits(0x3e96_2e35),
            f32::from_bits(0x3f3b_1eb0),
            f32::from_bits(0x3f54_e3f9),
            f32::from_bits(0x3e77_ae82),
            f32::from_bits(0x3e3e_945d),
            f32::from_bits(0x3e20_5c15),
            f32::from_bits(0x3e20_5c15),
            f32::from_bits(0x3e20_5c15),
            0.0,
            0.0,
            0.0,
            f32::from_bits(0x3f64_bfcf),
            f32::from_bits(0x3efa_f5cd),
            f32::from_bits(0x3ea1_44aa),
        ];
        assert_close(&pixels, &expected, 0.0);
    }

    #[test]
    fn hsv_map_rejects_bad_tile_without_partial_mutation() {
        let entries = vec![[0.0, 1.0, 1.0]; 8];
        let table =
            HsvMap::new(2, 2, 2, ValueEncoding::Linear, entries).expect("valid identity map");
        let original = [0.2, 0.3, 0.4, 1.1, 0.2, 0.3];
        let mut pixels = original;
        assert!(matches!(
            table.apply_in_place(&mut pixels),
            Err(ColorError::OutOfRangeInput { pixel: 1, .. })
        ));
        assert_eq!(pixels, original);
    }
}
