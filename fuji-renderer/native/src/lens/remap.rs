use std::sync::OnceLock;

use super::{
    validate_rgb_dimensions_and_length, DecodedOrientation, FujiLensModels, FujiLensWarp,
    FujiVignetteModel, LensChannel, LensError, LensResult,
};

const INTER_BITS: i32 = 5;
const INTER_TAB_SIZE: i32 = 1 << INTER_BITS;
const INTER_TAB_MASK: i32 = INTER_TAB_SIZE - 1;
const CUBIC_PARAMETER: f32 = -0.75;

pub trait LensCancellation: Sync {
    fn is_cancelled(&self) -> bool;
}

impl<Callback> LensCancellation for Callback
where
    Callback: Fn() -> bool + Sync,
{
    fn is_cancelled(&self) -> bool {
        self()
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct NeverCancel;

impl LensCancellation for NeverCancel {
    fn is_cancelled(&self) -> bool {
        false
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LensCorrectionOptions {
    pub enabled: bool,
    pub decoded_orientation: DecodedOrientation,
}

impl Default for LensCorrectionOptions {
    fn default() -> Self {
        Self {
            enabled: true,
            decoded_orientation: DecodedOrientation::Native,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LensCorrectionReport {
    pub requested: bool,
    pub enabled: bool,
    pub vignette_applied: bool,
    pub geometric_distortion_applied: bool,
    pub chromatic_aberration_applied: bool,
    pub width: u32,
    pub height: u32,
    pub processed_rows: u32,
    pub source_bytes: usize,
    pub destination_bytes: usize,
    pub peak_owned_bytes_upper_bound: usize,
    pub per_row_coordinate_scratch_bytes: usize,
    pub interpolation: &'static str,
    pub border_mode: &'static str,
}

/// Pre-resolved row transform. It retains no image-sized coordinate maps.
#[derive(Debug)]
pub struct LensCorrectionPlan<'models> {
    width: u32,
    height: u32,
    native_size: [u32; 2],
    orientation: DecodedOrientation,
    vignette: Option<&'models FujiVignetteModel>,
    warp: Option<FujiLensWarp>,
}

impl<'models> LensCorrectionPlan<'models> {
    pub fn new(
        models: &'models FujiLensModels,
        width: u32,
        height: u32,
        orientation: DecodedOrientation,
    ) -> LensResult<Self> {
        validate_rgb_dimensions_and_length(width, height, rgb_sample_count(width, height)?)?;
        let vignette = models.vignette();
        let warp = models
            .geometry()
            .map(|geometry| geometry.build_warp())
            .transpose()?;
        Self::from_resolved(width, height, orientation, vignette, warp)
    }

    pub fn from_resolved(
        width: u32,
        height: u32,
        orientation: DecodedOrientation,
        vignette: Option<&'models FujiVignetteModel>,
        warp: Option<FujiLensWarp>,
    ) -> LensResult<Self> {
        validate_rgb_dimensions_and_length(width, height, rgb_sample_count(width, height)?)?;
        let native_size = orientation.native_dimensions(width, height);
        if let (Some(vignette), Some(warp)) = (vignette, warp) {
            if vignette.active_size() != warp.active_size() {
                return Err(LensError::InvalidModel(
                    "Fuji vignette and geometry active-image sizes differ".to_owned(),
                ));
            }
        }
        Ok(Self {
            width,
            height,
            native_size,
            orientation,
            vignette,
            warp,
        })
    }

    pub const fn dimensions(&self) -> [u32; 2] {
        [self.width, self.height]
    }

    pub const fn has_vignette(&self) -> bool {
        self.vignette.is_some()
    }

    pub fn has_remap(&self) -> bool {
        self.warp.is_some_and(|warp| !warp.is_identity())
    }

    pub fn has_geometric_distortion(&self) -> bool {
        self.warp
            .is_some_and(|warp| !warp.distortion_polynomial().is_identity())
    }

    pub fn has_chromatic_aberration(&self) -> bool {
        self.warp
            .is_some_and(FujiLensWarp::has_chromatic_aberration)
    }

    /// Apply the vignette stage to one oriented RGB row in-place.
    ///
    /// This uses O(1) scratch space and deliberately does not clip highlights.
    pub fn apply_vignette_row_in_place(
        &self,
        oriented_row: u32,
        row: &mut [f32],
    ) -> LensResult<()> {
        if oriented_row >= self.height {
            return Err(LensError::InvalidInput(
                "vignette row is outside the image".to_owned(),
            ));
        }
        let expected = (self.width as usize)
            .checked_mul(3)
            .ok_or_else(|| LensError::InvalidInput("lens row size overflows".to_owned()))?;
        if row.len() != expected {
            return Err(LensError::InvalidInput(format!(
                "vignette row has {} samples; expected {expected}",
                row.len()
            )));
        }
        let Some(vignette) = self.vignette else {
            return Ok(());
        };
        for oriented_x in 0..self.width {
            let (native_x, native_y) = self.orientation.oriented_to_native(
                f64::from(oriented_x),
                f64::from(oriented_row),
                self.native_size[0],
                self.native_size[1],
            );
            let gain = vignette.gain_for_native_preview_pixel(native_x, native_y, self.native_size);
            let index = oriented_x as usize * 3;
            row[index] *= gain;
            row[index + 1] *= gain;
            row[index + 2] *= gain;
        }
        Ok(())
    }

    /// Render one oriented output row from a complete vignette-adjusted frame.
    ///
    /// No dense `map_x`/`map_y` allocation is created. The logical source is
    /// sampled in native orientation, preserving Python's rotate-remap-rotate
    /// semantics while avoiding two full-frame rotation buffers.
    pub fn remap_row(
        &self,
        source: &[f32],
        oriented_row: u32,
        destination: &mut [f32],
    ) -> LensResult<()> {
        validate_rgb_dimensions_and_length(self.width, self.height, source.len())?;
        if oriented_row >= self.height {
            return Err(LensError::InvalidInput(
                "remap row is outside the image".to_owned(),
            ));
        }
        let expected = self.width as usize * 3;
        if destination.len() != expected {
            return Err(LensError::InvalidInput(format!(
                "remap destination row has {} samples; expected {expected}",
                destination.len()
            )));
        }
        let Some(warp) = self.warp else {
            let start = oriented_row as usize * expected;
            destination.copy_from_slice(&source[start..start + expected]);
            return Ok(());
        };
        let step_x = f64::from(warp.active_size()[0]) / f64::from(self.native_size[0]);
        let step_y = f64::from(warp.active_size()[1]) / f64::from(self.native_size[1]);
        for oriented_x in 0..self.width {
            let (native_x, native_y) = self.orientation.oriented_to_native(
                f64::from(oriented_x),
                f64::from(oriented_row),
                self.native_size[0],
                self.native_size[1],
            );
            let full_x = (native_x + 0.5) * step_x - 0.5;
            let full_y = (native_y + 0.5) * step_y - 0.5;
            for channel in [LensChannel::Red, LensChannel::Green, LensChannel::Blue] {
                let destination_index = oriented_x as usize * 3 + channel.index();
                if warp.channel_polynomial(channel).is_identity() {
                    let source_index =
                        (oriented_row as usize * self.width as usize + oriented_x as usize) * 3
                            + channel.index();
                    destination[destination_index] = source[source_index];
                    continue;
                }
                let (source_full_x, source_full_y) =
                    warp.remap_coordinates(full_x, full_y, channel);
                let map_x = (((source_full_x + 0.5) / step_x) - 0.5) as f32;
                let map_y = (((source_full_y + 0.5) / step_y) - 0.5) as f32;
                destination[destination_index] = sample_opencv_cubic(
                    source,
                    self.width,
                    self.height,
                    self.native_size,
                    self.orientation,
                    map_x,
                    map_y,
                    channel.index(),
                );
            }
        }
        Ok(())
    }

    /// Correct one row directly from the decoder's interleaved RGB16 frame.
    ///
    /// Vignette gain is evaluated at each distorted source sample before the
    /// cubic remap, matching Python's `apply_linear` then `cv2.remap` order.
    /// Only the caller-provided f32 destination row is materialized.
    pub fn correct_rgb16_row(
        &self,
        source: &[u16],
        normalization_scale: f32,
        oriented_row: u32,
        destination: &mut [f32],
    ) -> LensResult<()> {
        validate_rgb_dimensions_and_length(self.width, self.height, source.len())?;
        if !normalization_scale.is_finite() || normalization_scale <= 0.0 {
            return Err(LensError::InvalidInput(
                "RGB16 lens normalization scale must be finite and positive".to_owned(),
            ));
        }
        if oriented_row >= self.height {
            return Err(LensError::InvalidInput(
                "RGB16 correction row is outside the image".to_owned(),
            ));
        }
        let expected = self.width as usize * 3;
        if destination.len() != expected {
            return Err(LensError::InvalidInput(format!(
                "RGB16 correction row has {} samples; expected {expected}",
                destination.len()
            )));
        }
        let step = self.warp.map(|warp| {
            [
                f64::from(warp.active_size()[0]) / f64::from(self.native_size[0]),
                f64::from(warp.active_size()[1]) / f64::from(self.native_size[1]),
            ]
        });
        for oriented_x in 0..self.width {
            let (native_x, native_y) = self.orientation.oriented_to_native(
                f64::from(oriented_x),
                f64::from(oriented_row),
                self.native_size[0],
                self.native_size[1],
            );
            for channel in [LensChannel::Red, LensChannel::Green, LensChannel::Blue] {
                let destination_index = oriented_x as usize * 3 + channel.index();
                let Some(warp) = self.warp else {
                    destination[destination_index] = self.rgb16_source_value(
                        source,
                        native_x as u32,
                        native_y as u32,
                        channel.index(),
                        normalization_scale,
                    );
                    continue;
                };
                if warp.channel_polynomial(channel).is_identity() {
                    destination[destination_index] = self.rgb16_source_value(
                        source,
                        native_x as u32,
                        native_y as u32,
                        channel.index(),
                        normalization_scale,
                    );
                    continue;
                }
                let step = step.expect("warp step is present");
                let full_x = (native_x + 0.5) * step[0] - 0.5;
                let full_y = (native_y + 0.5) * step[1] - 0.5;
                let (source_full_x, source_full_y) =
                    warp.remap_coordinates(full_x, full_y, channel);
                let map_x = (((source_full_x + 0.5) / step[0]) - 0.5) as f32;
                let map_y = (((source_full_y + 0.5) / step[1]) - 0.5) as f32;
                destination[destination_index] = self.sample_rgb16_cubic(
                    source,
                    normalization_scale,
                    map_x,
                    map_y,
                    channel.index(),
                );
            }
        }
        Ok(())
    }

    fn rgb16_source_value(
        &self,
        source: &[u16],
        native_x: u32,
        native_y: u32,
        channel: usize,
        normalization_scale: f32,
    ) -> f32 {
        let (oriented_x, oriented_y) = self.orientation.native_index_to_oriented(
            native_x,
            native_y,
            self.native_size[0],
            self.native_size[1],
        );
        let index = (oriented_y as usize * self.width as usize + oriented_x as usize) * 3 + channel;
        let gain = self.vignette.map_or(1.0, |vignette| {
            vignette.gain_for_native_preview_pixel(
                f64::from(native_x),
                f64::from(native_y),
                self.native_size,
            )
        });
        source[index] as f32 * normalization_scale * gain
    }

    fn sample_rgb16_cubic(
        &self,
        source: &[u16],
        normalization_scale: f32,
        map_x: f32,
        map_y: f32,
        channel: usize,
    ) -> f32 {
        let (base_x, fraction_x) = fixed_map_coordinate(map_x);
        let (base_y, fraction_y) = fixed_map_coordinate(map_y);
        let table = cubic_table();
        let horizontal = &table[fraction_x];
        let vertical = &table[fraction_y];
        let interior = base_x >= 1
            && base_x + 2 < self.native_size[0] as i32
            && base_y >= 1
            && base_y + 2 < self.native_size[1] as i32;
        let mut sum = 0.0_f32;
        for kernel_y in 0..4_i32 {
            let native_y = (base_y + kernel_y - 1).clamp(0, self.native_size[1] as i32 - 1) as u32;
            let mut row_sum = 0.0_f32;
            for kernel_x in 0..4_i32 {
                let native_x =
                    (base_x + kernel_x - 1).clamp(0, self.native_size[0] as i32 - 1) as u32;
                let weighted = self.rgb16_source_value(
                    source,
                    native_x,
                    native_y,
                    channel,
                    normalization_scale,
                ) * (vertical[kernel_y as usize] * horizontal[kernel_x as usize]);
                if interior {
                    row_sum += weighted;
                } else {
                    sum += weighted;
                }
            }
            if interior {
                sum += row_sum;
            }
        }
        sum
    }
}

/// Apply default embedded Fuji corrections to an owned float frame.
///
/// The input is consumed so cancellation can discard partially processed work
/// without corrupting a shared cache. Vignetting is in-place. A second frame is
/// allocated only when a geometric/channel remap is actually required.
pub fn apply_default_lens_corrections<Cancellation: LensCancellation>(
    mut source: Vec<f32>,
    width: u32,
    height: u32,
    models: &FujiLensModels,
    options: LensCorrectionOptions,
    cancellation: &Cancellation,
) -> LensResult<(Vec<f32>, LensCorrectionReport)> {
    let samples = validate_rgb_dimensions_and_length(width, height, source.len())?;
    let source_bytes = samples
        .checked_mul(std::mem::size_of::<f32>())
        .ok_or_else(|| LensError::InvalidInput("lens source byte size overflows".to_owned()))?;
    if !options.enabled || models.is_empty() {
        return Ok((
            source,
            LensCorrectionReport {
                requested: options.enabled,
                enabled: false,
                vignette_applied: false,
                geometric_distortion_applied: false,
                chromatic_aberration_applied: false,
                width,
                height,
                processed_rows: 0,
                source_bytes,
                destination_bytes: 0,
                peak_owned_bytes_upper_bound: source_bytes,
                per_row_coordinate_scratch_bytes: 0,
                interpolation: "OpenCV INTER_CUBIC compatible 5-bit table",
                border_mode: "BORDER_REPLICATE",
            },
        ));
    }
    let plan = LensCorrectionPlan::new(models, width, height, options.decoded_orientation)?;
    let row_samples = width as usize * 3;
    if plan.has_vignette() {
        for row in 0..height {
            if cancellation.is_cancelled() {
                return Err(LensError::Cancelled);
            }
            let start = row as usize * row_samples;
            plan.apply_vignette_row_in_place(row, &mut source[start..start + row_samples])?;
        }
    }
    let (result, destination_bytes) = if plan.has_remap() {
        let mut destination = vec![0.0_f32; samples];
        for row in 0..height {
            if cancellation.is_cancelled() {
                return Err(LensError::Cancelled);
            }
            let start = row as usize * row_samples;
            plan.remap_row(&source, row, &mut destination[start..start + row_samples])?;
        }
        (destination, source_bytes)
    } else {
        (source, 0)
    };
    let peak_owned_bytes_upper_bound = source_bytes
        .checked_add(destination_bytes)
        .ok_or_else(|| LensError::InvalidInput("lens peak byte size overflows".to_owned()))?;
    Ok((
        result,
        LensCorrectionReport {
            requested: true,
            enabled: true,
            vignette_applied: plan.has_vignette(),
            geometric_distortion_applied: plan.has_geometric_distortion(),
            chromatic_aberration_applied: plan.has_chromatic_aberration(),
            width,
            height,
            processed_rows: height,
            source_bytes,
            destination_bytes,
            peak_owned_bytes_upper_bound,
            per_row_coordinate_scratch_bytes: 0,
            interpolation: "OpenCV INTER_CUBIC compatible 5-bit table",
            border_mode: "BORDER_REPLICATE",
        },
    ))
}

fn rgb_sample_count(width: u32, height: u32) -> LensResult<usize> {
    u64::from(width)
        .checked_mul(u64::from(height))
        .and_then(|pixels| pixels.checked_mul(3))
        .and_then(|samples| usize::try_from(samples).ok())
        .ok_or_else(|| LensError::InvalidInput("lens image size overflows".to_owned()))
}

#[allow(clippy::too_many_arguments)]
fn sample_opencv_cubic(
    source: &[f32],
    oriented_width: u32,
    _oriented_height: u32,
    native_size: [u32; 2],
    orientation: DecodedOrientation,
    map_x: f32,
    map_y: f32,
    channel: usize,
) -> f32 {
    let (base_x, fraction_x) = fixed_map_coordinate(map_x);
    let (base_y, fraction_y) = fixed_map_coordinate(map_y);
    let table = cubic_table();
    let horizontal = &table[fraction_x];
    let vertical = &table[fraction_y];
    let interior = base_x >= 1
        && base_x + 2 < native_size[0] as i32
        && base_y >= 1
        && base_y + 2 < native_size[1] as i32;
    let mut sum = 0.0_f32;
    for kernel_y in 0..4_i32 {
        let native_y = (base_y + kernel_y - 1).clamp(0, native_size[1] as i32 - 1) as u32;
        let mut row_sum = 0.0_f32;
        for kernel_x in 0..4_i32 {
            let native_x = (base_x + kernel_x - 1).clamp(0, native_size[0] as i32 - 1) as u32;
            let (oriented_x, oriented_y) = orientation.native_index_to_oriented(
                native_x,
                native_y,
                native_size[0],
                native_size[1],
            );
            let index =
                (oriented_y as usize * oriented_width as usize + oriented_x as usize) * 3 + channel;
            let weighted =
                source[index] * (vertical[kernel_y as usize] * horizontal[kernel_x as usize]);
            if interior {
                row_sum += weighted;
            } else {
                sum += weighted;
            }
        }
        if interior {
            sum += row_sum;
        }
    }
    sum
}

fn fixed_map_coordinate(coordinate: f32) -> (i32, usize) {
    let scaled = coordinate * INTER_TAB_SIZE as f32;
    let rounded = round_ties_even_f32(scaled);
    (rounded >> INTER_BITS, (rounded & INTER_TAB_MASK) as usize)
}

fn round_ties_even_f32(value: f32) -> i32 {
    let floor = value.floor();
    let fraction = value - floor;
    let floor_integer = floor as i32;
    if fraction < 0.5 || (fraction == 0.5 && floor_integer & 1 == 0) {
        floor_integer
    } else {
        floor_integer + 1
    }
}

fn cubic_table() -> &'static [[f32; 4]; INTER_TAB_SIZE as usize] {
    static TABLE: OnceLock<[[f32; 4]; INTER_TAB_SIZE as usize]> = OnceLock::new();
    TABLE.get_or_init(|| {
        let mut table = [[0.0_f32; 4]; INTER_TAB_SIZE as usize];
        for (index, coefficients) in table.iter_mut().enumerate() {
            *coefficients = cubic_coefficients(index as f32 / INTER_TAB_SIZE as f32);
        }
        table
    })
}

fn cubic_coefficients(value: f32) -> [f32; 4] {
    let plus_one = value + 1.0;
    let inverse = 1.0 - value;
    let first = ((CUBIC_PARAMETER * plus_one - 5.0 * CUBIC_PARAMETER) * plus_one
        + 8.0 * CUBIC_PARAMETER)
        * plus_one
        - 4.0 * CUBIC_PARAMETER;
    let second = ((CUBIC_PARAMETER + 2.0) * value - (CUBIC_PARAMETER + 3.0)) * value * value + 1.0;
    let third =
        ((CUBIC_PARAMETER + 2.0) * inverse - (CUBIC_PARAMETER + 3.0)) * inverse * inverse + 1.0;
    [first, second, third, 1.0 - first - second - third]
}
