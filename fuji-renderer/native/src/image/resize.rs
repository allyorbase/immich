use std::time::Instant;

use super::{ImageError, Rgb8Frame};

// Pillow 10.2.0's 8-bit resampler reserves 22 bits for fixed-point Lanczos
// coefficients. Keeping the same precision and two-pass clipping is required
// for exact derivative pixels; a mathematically equivalent Lanczos3 kernel can
// differ by one encoded code value after each pass.
const PILLOW_PRECISION_BITS: u32 = 22;
const PILLOW_ROUNDING_BIAS: i32 = 1 << (PILLOW_PRECISION_BITS - 1);

#[derive(Debug, Clone, PartialEq)]
pub struct ResizeReport {
    pub source_dimensions: [u32; 2],
    pub destination_dimensions: [u32; 2],
    pub copied_without_resampling: bool,
    pub cpu_extensions: String,
    pub internal_buffer_bytes: usize,
    /// Conservative payload bound for Lanczos weights, bounds, and views.
    pub coefficient_buffer_upper_bound: usize,
    /// Source, destination, resize scratch, and coefficient payloads. Allocator
    /// bookkeeping and the process binary are intentionally not included.
    pub peak_owned_bytes_upper_bound: usize,
    pub elapsed_micros: u128,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ResizeAccuracy {
    pub total_channel_codes: usize,
    pub differing_channel_codes: usize,
    pub within_one_code_fraction: f64,
    pub max_absolute_code_difference: u8,
    pub mean_absolute_code_difference: f64,
    pub root_mean_square_code_difference: f64,
    /// Candidate minus reference, in encoded 8-bit code values.
    pub signed_mean_code_difference: f64,
}

/// Pillow-compatible long-edge dimensions, including Python's ties-to-even
/// `round()` behavior.
pub fn long_edge_dimensions(
    width: u32,
    height: u32,
    maximum_long_edge: u32,
) -> Result<[u32; 2], ImageError> {
    if width == 0 || height == 0 {
        return Err(ImageError::ZeroDimensions);
    }
    if maximum_long_edge == 0 {
        return Err(ImageError::Resize(
            "maximum long edge must be nonzero".to_owned(),
        ));
    }
    let longest = width.max(height);
    if longest <= maximum_long_edge {
        return Ok([width, height]);
    }
    let scale = f64::from(maximum_long_edge) / f64::from(longest);
    Ok([
        python_round_nonnegative(f64::from(width) * scale).max(1),
        python_round_nonnegative(f64::from(height) * scale).max(1),
    ])
}

fn python_round_nonnegative(value: f64) -> u32 {
    debug_assert!(value.is_finite() && value >= 0.0 && value <= f64::from(u32::MAX));
    let floor = value.floor();
    let fraction = value - floor;
    let floor_integer = floor as u32;
    if fraction < 0.5 || (fraction == 0.5 && floor_integer % 2 == 0) {
        floor_integer
    } else {
        floor_integer + 1
    }
}

pub fn resize_long_edge(
    source: &Rgb8Frame,
    maximum_long_edge: u32,
) -> Result<Rgb8Frame, ImageError> {
    resize_long_edge_with_report(source, maximum_long_edge).map(|(frame, _)| frame)
}

/// Resize to exact dimensions with Pillow 10.2.0's encoded-RGB Lanczos3
/// implementation.
pub fn resize_exact(source: &Rgb8Frame, dimensions: [u32; 2]) -> Result<Rgb8Frame, ImageError> {
    resize_exact_with_report(source, dimensions).map(|(frame, _)| frame)
}

/// Resize encoded RGB8 using Pillow 10.2.0's Lanczos3 coefficient generation,
/// fixed-point normalization, pass order, and per-pass clipping.
///
/// This intentionally does not linearize sRGB: Pillow's `Image.resize` also
/// filters the encoded RGB codes directly, and Pillow is the compatibility
/// oracle for existing derivatives.
pub fn resize_long_edge_with_report(
    source: &Rgb8Frame,
    maximum_long_edge: u32,
) -> Result<(Rgb8Frame, ResizeReport), ImageError> {
    let source_dimensions = source.dimensions();
    let destination_dimensions = long_edge_dimensions(
        source_dimensions[0],
        source_dimensions[1],
        maximum_long_edge,
    )?;
    resize_exact_with_report(source, destination_dimensions)
}

fn resize_exact_with_report(
    source: &Rgb8Frame,
    destination_dimensions: [u32; 2],
) -> Result<(Rgb8Frame, ResizeReport), ImageError> {
    let started = Instant::now();
    let source_dimensions = source.dimensions();
    if destination_dimensions.contains(&0) {
        return Err(ImageError::Resize(
            "resize dimensions must be nonzero".to_owned(),
        ));
    }
    if destination_dimensions == source_dimensions {
        let mut destination = Rgb8Frame::new(source_dimensions[0], source_dimensions[1])?;
        destination.pixels_mut().copy_from_slice(source.pixels());
        let peak_owned_bytes_upper_bound = source
            .allocated_bytes()
            .checked_add(destination.allocated_bytes())
            .ok_or(ImageError::SizeOverflow)?;
        return Ok((
            destination,
            ResizeReport {
                source_dimensions,
                destination_dimensions,
                copied_without_resampling: true,
                cpu_extensions: "copy".to_owned(),
                internal_buffer_bytes: 0,
                coefficient_buffer_upper_bound: 0,
                peak_owned_bytes_upper_bound,
                elapsed_micros: started.elapsed().as_micros(),
            },
        ));
    }

    let horizontal_coefficients =
        pillow_lanczos_coefficients(source_dimensions[0], destination_dimensions[0])?;
    let mut vertical_coefficients =
        pillow_lanczos_coefficients(source_dimensions[1], destination_dimensions[1])?;
    let need_horizontal = source_dimensions[0] != destination_dimensions[0];
    let need_vertical = source_dimensions[1] != destination_dimensions[1];

    // Pillow limits the horizontal intermediate to the source rows that the
    // vertical pass can actually reach, then rebases the vertical bounds.
    let first_source_row = vertical_coefficients
        .bounds
        .first()
        .map_or(0, |bounds| bounds.start);
    let last_source_row = vertical_coefficients
        .bounds
        .last()
        .map_or(source_dimensions[1] as usize, |bounds| {
            bounds.start + bounds.count
        });

    let (destination, internal_buffer_bytes) = match (need_horizontal, need_vertical) {
        (true, true) => {
            let horizontal = pillow_resample_horizontal(
                source,
                destination_dimensions[0],
                first_source_row,
                last_source_row - first_source_row,
                &horizontal_coefficients,
            )?;
            for bounds in &mut vertical_coefficients.bounds {
                bounds.start -= first_source_row;
            }
            let scratch_bytes = horizontal.allocated_bytes();
            let destination = pillow_resample_vertical(
                &horizontal,
                destination_dimensions[1],
                &vertical_coefficients,
            )?;
            (destination, scratch_bytes)
        }
        (true, false) => (
            pillow_resample_horizontal(
                source,
                destination_dimensions[0],
                0,
                source_dimensions[1] as usize,
                &horizontal_coefficients,
            )?,
            0,
        ),
        (false, true) => (
            pillow_resample_vertical(source, destination_dimensions[1], &vertical_coefficients)?,
            0,
        ),
        (false, false) => unreachable!("identical dimensions returned above"),
    };
    let cpu_extensions = "scalar-pillow-10.2".to_owned();
    let coefficient_buffer_upper_bound =
        coefficient_buffer_upper_bound(source_dimensions, destination_dimensions)?;
    let peak_owned_bytes_upper_bound = source
        .allocated_bytes()
        .checked_add(destination.allocated_bytes())
        .and_then(|value| value.checked_add(internal_buffer_bytes))
        .and_then(|value| value.checked_add(coefficient_buffer_upper_bound))
        .ok_or(ImageError::SizeOverflow)?;
    Ok((
        destination,
        ResizeReport {
            source_dimensions,
            destination_dimensions,
            copied_without_resampling: false,
            cpu_extensions,
            internal_buffer_bytes,
            coefficient_buffer_upper_bound,
            peak_owned_bytes_upper_bound,
            elapsed_micros: started.elapsed().as_micros(),
        },
    ))
}

#[derive(Debug, Clone, Copy)]
struct PillowBounds {
    start: usize,
    count: usize,
}

#[derive(Debug)]
struct PillowCoefficients {
    bounds: Vec<PillowBounds>,
    weights: Vec<i32>,
    kernel_size: usize,
}

fn pillow_lanczos_coefficients(
    source_size: u32,
    destination_size: u32,
) -> Result<PillowCoefficients, ImageError> {
    let scale = f64::from(source_size) / f64::from(destination_size);
    let filter_scale = scale.max(1.0);
    let support = 3.0 * filter_scale;
    let kernel_size = (support.ceil() as usize)
        .checked_mul(2)
        .and_then(|value| value.checked_add(1))
        .ok_or(ImageError::SizeOverflow)?;
    let destination_size = destination_size as usize;
    let weight_count = destination_size
        .checked_mul(kernel_size)
        .ok_or(ImageError::SizeOverflow)?;
    let weight_bytes = weight_count
        .checked_mul(std::mem::size_of::<i32>())
        .ok_or(ImageError::SizeOverflow)?;
    let bounds_bytes = destination_size
        .checked_mul(std::mem::size_of::<PillowBounds>())
        .ok_or(ImageError::SizeOverflow)?;

    let mut weights = Vec::new();
    weights
        .try_reserve_exact(weight_count)
        .map_err(|_| ImageError::Allocation {
            bytes: weight_bytes,
        })?;
    weights.resize(weight_count, 0_i32);
    let mut bounds = Vec::new();
    bounds
        .try_reserve_exact(destination_size)
        .map_err(|_| ImageError::Allocation {
            bytes: bounds_bytes,
        })?;
    let mut raw_weights = Vec::new();
    raw_weights
        .try_reserve_exact(kernel_size)
        .map_err(|_| ImageError::Allocation {
            bytes: kernel_size * std::mem::size_of::<f64>(),
        })?;
    raw_weights.resize(kernel_size, 0.0_f64);

    let inverse_filter_scale = 1.0 / filter_scale;
    let source_size_i64 = i64::from(source_size);
    for output in 0..destination_size {
        let center = (output as f64 + 0.5) * scale;
        // C's cast from double to int truncates toward zero. These formulae
        // deliberately mirror Pillow's precompute_coeffs rather than floor().
        let start = ((center - support + 0.5) as i64).clamp(0, source_size_i64);
        let end = ((center + support + 0.5) as i64).clamp(0, source_size_i64);
        let count = usize::try_from(end - start).map_err(|_| ImageError::SizeOverflow)?;
        let start = usize::try_from(start).map_err(|_| ImageError::SizeOverflow)?;
        let mut sum = 0.0_f64;
        for (tap, raw_weight) in raw_weights.iter_mut().take(count).enumerate() {
            let distance = (tap as f64 + start as f64 - center + 0.5) * inverse_filter_scale;
            let weight = pillow_lanczos_filter(distance);
            *raw_weight = weight;
            sum += weight;
        }
        let output_weights = &mut weights[output * kernel_size..][..kernel_size];
        for (destination, &weight) in output_weights.iter_mut().zip(&raw_weights).take(count) {
            let normalized = if sum == 0.0 { weight } else { weight / sum };
            let scaled = normalized * f64::from(1 << PILLOW_PRECISION_BITS);
            // Pillow adds +/- 0.5 and truncates, i.e. rounds halves away from
            // zero when converting its normalized doubles to fixed point.
            *destination = if normalized < 0.0 {
                (scaled - 0.5) as i32
            } else {
                (scaled + 0.5) as i32
            };
        }
        bounds.push(PillowBounds { start, count });
    }
    Ok(PillowCoefficients {
        bounds,
        weights,
        kernel_size,
    })
}

fn pillow_lanczos_filter(value: f64) -> f64 {
    if !(-3.0..3.0).contains(&value) {
        return 0.0;
    }
    pillow_sinc(value) * pillow_sinc(value / 3.0)
}

fn pillow_sinc(value: f64) -> f64 {
    if value == 0.0 {
        1.0
    } else {
        let angle = value * std::f64::consts::PI;
        angle.sin() / angle
    }
}

fn pillow_resample_horizontal(
    source: &Rgb8Frame,
    destination_width: u32,
    source_row_start: usize,
    source_row_count: usize,
    coefficients: &PillowCoefficients,
) -> Result<Rgb8Frame, ImageError> {
    let destination_height =
        u32::try_from(source_row_count).map_err(|_| ImageError::SizeOverflow)?;
    let mut destination = Rgb8Frame::new(destination_width, destination_height)?;
    let source_width = source.width() as usize;
    let destination_width = destination_width as usize;
    for row in 0..source_row_count {
        let source_row =
            &source.pixels()[(source_row_start + row) * source_width * 3..][..source_width * 3];
        let destination_row =
            &mut destination.pixels_mut()[row * destination_width * 3..][..destination_width * 3];
        for (output_x, bounds) in coefficients.bounds.iter().enumerate() {
            let weights =
                &coefficients.weights[output_x * coefficients.kernel_size..][..bounds.count];
            let mut sums = [PILLOW_ROUNDING_BIAS; 3];
            for (tap, &weight) in weights.iter().enumerate() {
                let input = (bounds.start + tap) * 3;
                sums[0] += i32::from(source_row[input]) * weight;
                sums[1] += i32::from(source_row[input + 1]) * weight;
                sums[2] += i32::from(source_row[input + 2]) * weight;
            }
            let output = output_x * 3;
            destination_row[output] = pillow_clip_fixed(sums[0]);
            destination_row[output + 1] = pillow_clip_fixed(sums[1]);
            destination_row[output + 2] = pillow_clip_fixed(sums[2]);
        }
    }
    Ok(destination)
}

fn pillow_resample_vertical(
    source: &Rgb8Frame,
    destination_height: u32,
    coefficients: &PillowCoefficients,
) -> Result<Rgb8Frame, ImageError> {
    let width = source.width() as usize;
    let mut destination = Rgb8Frame::new(source.width(), destination_height)?;
    for (output_y, bounds) in coefficients.bounds.iter().enumerate() {
        let weights = &coefficients.weights[output_y * coefficients.kernel_size..][..bounds.count];
        let destination_row = &mut destination.pixels_mut()[output_y * width * 3..][..width * 3];
        for output_x in 0..width {
            let mut sums = [PILLOW_ROUNDING_BIAS; 3];
            for (tap, &weight) in weights.iter().enumerate() {
                let input = ((bounds.start + tap) * width + output_x) * 3;
                sums[0] += i32::from(source.pixels()[input]) * weight;
                sums[1] += i32::from(source.pixels()[input + 1]) * weight;
                sums[2] += i32::from(source.pixels()[input + 2]) * weight;
            }
            let output = output_x * 3;
            destination_row[output] = pillow_clip_fixed(sums[0]);
            destination_row[output + 1] = pillow_clip_fixed(sums[1]);
            destination_row[output + 2] = pillow_clip_fixed(sums[2]);
        }
    }
    Ok(destination)
}

fn pillow_clip_fixed(value: i32) -> u8 {
    (value >> PILLOW_PRECISION_BITS).clamp(0, 255) as u8
}

/// Exact scaled dimensions using Python/Pillow ties-to-even rounding.
pub fn scaled_dimensions(full_dimensions: [u32; 2], scale: f32) -> Result<[u32; 2], ImageError> {
    if full_dimensions.contains(&0) {
        return Err(ImageError::ZeroDimensions);
    }
    if !scale.is_finite() || scale <= 0.0 || scale > 1.0 {
        return Err(ImageError::Resize(
            "render scale must be finite, greater than 0, and at most 1".to_owned(),
        ));
    }
    Ok(full_dimensions
        .map(|dimension| python_round_nonnegative(f64::from(dimension) * f64::from(scale)).max(1)))
}

fn coefficient_buffer_upper_bound(
    source: [u32; 2],
    destination: [u32; 2],
) -> Result<usize, ImageError> {
    let mut total = 0_usize;
    let mut largest_temporary = 0_usize;
    for (source_axis, destination_axis) in source.into_iter().zip(destination) {
        let scale = f64::from(source_axis) / f64::from(destination_axis);
        let kernel_size = ((3.0 * scale.max(1.0)).ceil() as usize)
            .checked_mul(2)
            .and_then(|value| value.checked_add(1))
            .ok_or(ImageError::SizeOverflow)?;
        let outputs = destination_axis as usize;
        let coefficient_bytes = kernel_size
            .checked_mul(outputs)
            .and_then(|value| value.checked_mul(std::mem::size_of::<i32>()))
            .ok_or(ImageError::SizeOverflow)?;
        let bounds_bytes = outputs
            .checked_mul(std::mem::size_of::<PillowBounds>())
            .ok_or(ImageError::SizeOverflow)?;
        total = total
            .checked_add(coefficient_bytes)
            .and_then(|value| value.checked_add(bounds_bytes))
            .ok_or(ImageError::SizeOverflow)?;
        largest_temporary = largest_temporary.max(
            kernel_size
                .checked_mul(std::mem::size_of::<f64>())
                .ok_or(ImageError::SizeOverflow)?,
        );
    }
    total
        .checked_add(largest_temporary)
        .ok_or(ImageError::SizeOverflow)
}

pub fn compare_rgb8(
    candidate: &Rgb8Frame,
    reference: &Rgb8Frame,
) -> Result<ResizeAccuracy, ImageError> {
    if candidate.dimensions() != reference.dimensions() {
        return Err(ImageError::ComparisonDimensions {
            candidate: candidate.dimensions(),
            reference: reference.dimensions(),
        });
    }
    let mut differing = 0_usize;
    let mut within_one = 0_usize;
    let mut maximum = 0_u8;
    let mut absolute_sum = 0_u64;
    let mut square_sum = 0_u64;
    let mut signed_sum = 0_i64;
    for (&candidate_code, &reference_code) in candidate.pixels().iter().zip(reference.pixels()) {
        let signed = i16::from(candidate_code) - i16::from(reference_code);
        let absolute = signed.unsigned_abs() as u8;
        differing += usize::from(absolute != 0);
        within_one += usize::from(absolute <= 1);
        maximum = maximum.max(absolute);
        absolute_sum += u64::from(absolute);
        square_sum += u64::from(absolute) * u64::from(absolute);
        signed_sum += i64::from(signed);
    }
    let total = candidate.pixels().len();
    let denominator = total as f64;
    Ok(ResizeAccuracy {
        total_channel_codes: total,
        differing_channel_codes: differing,
        within_one_code_fraction: within_one as f64 / denominator,
        max_absolute_code_difference: maximum,
        mean_absolute_code_difference: absolute_sum as f64 / denominator,
        root_mean_square_code_difference: (square_sum as f64 / denominator).sqrt(),
        signed_mean_code_difference: signed_sum as f64 / denominator,
    })
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;
    use std::time::Instant;

    use super::{
        compare_rgb8, long_edge_dimensions, resize_exact, resize_long_edge,
        resize_long_edge_with_report, scaled_dimensions,
    };
    use crate::codec::{JpegOptions, TurboJpeg, WebP, WebPOptions};
    use crate::image::Rgb8Frame;

    fn fixture(width: u32, height: u32) -> Rgb8Frame {
        let pixels = (0..height)
            .flat_map(|y| {
                (0..width).flat_map(move |x| {
                    (0..3).map(move |channel| {
                        ((x * 17 + y * 29 + channel * 71 + x * y * 3) % 256) as u8
                    })
                })
            })
            .collect();
        Rgb8Frame::from_pixels(width, height, pixels).expect("fixture")
    }

    #[test]
    fn dimensions_match_python_round_ties_to_even() {
        assert_eq!(long_edge_dimensions(600, 400, 300), Ok([300, 200]));
        assert_eq!(long_edge_dimensions(8, 4, 5), Ok([5, 2]));
        assert_eq!(long_edge_dimensions(8, 4, 7), Ok([7, 4]));
        assert_eq!(long_edge_dimensions(4, 8, 5), Ok([2, 5]));
        assert_eq!(long_edge_dimensions(20, 10, 30), Ok([20, 10]));
    }

    #[test]
    fn fractional_render_scale_uses_ties_to_even_dimensions() {
        assert_eq!(scaled_dimensions([7_728, 5_152], 0.5), Ok([3_864, 2_576]));
        assert_eq!(scaled_dimensions([5, 3], 0.5), Ok([2, 2]));
        assert_eq!(scaled_dimensions([8, 5], 0.5), Ok([4, 2]));
        assert!(scaled_dimensions([8, 5], 0.0).is_err());
        assert!(scaled_dimensions([8, 5], 1.01).is_err());
    }

    #[test]
    fn exact_resize_honors_both_dimensions() {
        let source = fixture(13, 9);
        let resized = resize_exact(&source, [8, 6]).expect("exact resize");
        assert_eq!(resized.dimensions(), [8, 6]);
    }

    #[test]
    fn no_upscale_returns_an_independent_copy() {
        let source = fixture(5, 3);
        let (mut resized, report) = resize_long_edge_with_report(&source, 10).expect("copy resize");
        assert!(report.copied_without_resampling);
        resized.pixels_mut()[0] ^= 0xff;
        assert_ne!(resized.pixels()[0], source.pixels()[0]);
    }

    #[test]
    fn resize_reports_bounded_owned_storage() {
        let source = fixture(97, 61);
        let (resized, report) = resize_long_edge_with_report(&source, 31).expect("Lanczos resize");
        assert_eq!(resized.dimensions(), [31, 19]);
        assert!(!report.copied_without_resampling);
        assert!(report.cpu_extensions != "copy");
        assert_eq!(
            report.peak_owned_bytes_upper_bound,
            source.allocated_bytes()
                + resized.allocated_bytes()
                + report.internal_buffer_bytes
                + report.coefficient_buffer_upper_bound
        );
    }

    #[test]
    fn lanczos_pixels_match_pillow_10_2_exactly() {
        // Generated by Pillow 10.2.0 from `fixture(13, 9)` with:
        // `image.resize((7, 5), Image.Resampling.LANCZOS).tobytes()`.
        const PILLOW_LANCZOS: &[u8] = &[
            20, 91, 158, 53, 120, 211, 84, 172, 201, 124, 207, 105, 170, 147, 33, 200, 116, 76,
            161, 37, 127, 74, 141, 237, 112, 199, 139, 174, 171, 51, 201, 87, 70, 137, 49, 146, 68,
            96, 181, 92, 165, 138, 123, 225, 70, 203, 154, 59, 155, 28, 114, 57, 90, 209, 63, 181,
            176, 155, 201, 64, 175, 128, 66, 202, 152, 57, 170, 50, 136, 43, 128, 204, 114, 204,
            124, 209, 129, 76, 133, 77, 134, 80, 118, 195, 171, 42, 124, 48, 122, 207, 133, 216,
            121, 180, 142, 56, 114, 60, 170, 80, 173, 165, 160, 174, 100,
        ];
        let source = fixture(13, 9);
        let (candidate, _) = resize_long_edge_with_report(&source, 7).expect("native Lanczos");
        let reference = Rgb8Frame::from_pixels(7, 5, PILLOW_LANCZOS.to_vec())
            .expect("Pillow fixture dimensions");
        let accuracy = compare_rgb8(&candidate, &reference).expect("accuracy report");
        assert_eq!(accuracy.total_channel_codes, 105);
        assert_eq!(accuracy.differing_channel_codes, 0);
        assert_eq!(accuracy.within_one_code_fraction, 1.0);
        assert_eq!(accuracy.max_absolute_code_difference, 0);
        assert_eq!(accuracy.mean_absolute_code_difference, 0.0);
        assert_eq!(accuracy.signed_mean_code_difference, 0.0);
    }

    #[test]
    fn accuracy_report_counts_encoded_code_differences() {
        let reference =
            Rgb8Frame::from_pixels(2, 1, vec![0, 10, 20, 30, 40, 50]).expect("reference");
        let candidate =
            Rgb8Frame::from_pixels(2, 1, vec![0, 11, 18, 34, 40, 49]).expect("candidate");
        let report = compare_rgb8(&candidate, &reference).expect("comparison");
        assert_eq!(report.total_channel_codes, 6);
        assert_eq!(report.differing_channel_codes, 4);
        assert_eq!(report.max_absolute_code_difference, 4);
        assert_eq!(report.within_one_code_fraction, 4.0 / 6.0);
        assert_eq!(report.signed_mean_code_difference, 2.0 / 6.0);
    }

    #[test]
    #[ignore = "requires a Python-produced full JPEG and derivative oracle"]
    fn real_staged_jpeg_derivatives_match_python_oracle() {
        let request_path = PathBuf::from(
            std::env::var_os("FUJI_TEST_DERIVATIVE_ORACLE_REQUEST")
                .expect("set FUJI_TEST_DERIVATIVE_ORACLE_REQUEST to the Python request JSON"),
        );
        let turbojpeg_path = PathBuf::from(
            std::env::var_os("FUJI_TEST_TURBOJPEG")
                .expect("set FUJI_TEST_TURBOJPEG to the configured TurboJPEG library"),
        );
        let webp_path = PathBuf::from(
            std::env::var_os("FUJI_TEST_WEBP")
                .expect("set FUJI_TEST_WEBP to the configured libwebp library"),
        );
        let request: serde_json::Value = serde_json::from_slice(
            &fs::read(request_path).expect("read Python derivative-oracle request"),
        )
        .expect("parse Python derivative-oracle request");
        let output_path = |name: &str| {
            PathBuf::from(
                request["outputs"][name]
                    .as_str()
                    .unwrap_or_else(|| panic!("request is missing outputs.{name}")),
            )
        };
        let derivative_setting = |name: &str, setting: &str| {
            request["image"][name][setting]
                .as_u64()
                .unwrap_or_else(|| panic!("request is missing image.{name}.{setting}"))
        };

        let jpeg = TurboJpeg::load(&turbojpeg_path).expect("load configured TurboJPEG");
        let webp = WebP::load(&webp_path).expect("load configured libwebp");
        let full_size_path = output_path("fullSizePath");
        let full_size = fs::read(full_size_path).expect("read staged full-size JPEG oracle");
        let source = jpeg
            .decompress_rgb8(&full_size)
            .expect("decode staged full-size JPEG oracle");
        assert_optional_rgb_oracle("full-size decode", &source, "FUJI_TEST_FULL_SIZE_RGB");

        let preview = resize_long_edge(
            &source,
            u32::try_from(derivative_setting("preview", "size")).expect("preview size fits u32"),
        )
        .expect("resize preview with Pillow-compatible Lanczos");
        assert_optional_rgb_oracle("preview resize", &preview, "FUJI_TEST_PREVIEW_RGB");
        let mut encoded_preview = Vec::new();
        jpeg.compress_rgb8(
            preview.pixels(),
            preview.width(),
            preview.height(),
            JpegOptions {
                quality: u8::try_from(derivative_setting("preview", "quality"))
                    .expect("preview quality fits u8"),
                progressive: request["image"]["preview"]["progressive"]
                    .as_bool()
                    .expect("request is missing image.preview.progressive"),
            },
            &mut encoded_preview,
        )
        .expect("encode preview oracle candidate");
        assert_jpeg_compatible(
            &jpeg,
            "preview",
            &encoded_preview,
            &fs::read(output_path("previewPath")).expect("read Python preview oracle"),
        );

        let thumbnail = resize_long_edge(
            &source,
            u32::try_from(derivative_setting("thumbnail", "size"))
                .expect("thumbnail size fits u32"),
        )
        .expect("resize thumbnail with Pillow-compatible Lanczos");
        assert_optional_rgb_oracle("thumbnail resize", &thumbnail, "FUJI_TEST_THUMBNAIL_RGB");
        let mut encoded_thumbnail = Vec::new();
        webp.compress_rgb8(
            thumbnail.pixels(),
            thumbnail.width(),
            thumbnail.height(),
            WebPOptions {
                quality: u8::try_from(derivative_setting("thumbnail", "quality"))
                    .expect("thumbnail quality fits u8"),
            },
            &mut encoded_thumbnail,
        )
        .expect("encode thumbnail oracle candidate");
        assert_encoded_exact(
            "thumbnail",
            &encoded_thumbnail,
            &fs::read(output_path("thumbnailPath")).expect("read Python thumbnail oracle"),
        );
    }

    fn assert_encoded_exact(name: &str, candidate: &[u8], reference: &[u8]) {
        assert_eq!(
            candidate.len(),
            reference.len(),
            "{name} encoded length differs"
        );
        if let Some((offset, (&candidate_byte, &reference_byte))) = candidate
            .iter()
            .zip(reference)
            .enumerate()
            .find(|(_, (candidate_byte, reference_byte))| candidate_byte != reference_byte)
        {
            panic!(
                "{name} differs at encoded byte {offset}: candidate {candidate_byte}, reference {reference_byte}"
            );
        }
    }

    fn assert_jpeg_compatible(jpeg: &TurboJpeg, name: &str, candidate: &[u8], reference: &[u8]) {
        if candidate == reference {
            return;
        }
        // Pillow 10.2 wheels use libjpeg-turbo 3.0.1 while the trusted Debian
        // runtime supplies TurboJPEG 2.x. Exact pre-encode RGB is the hard
        // compatibility boundary; version-dependent entropy output and tiny
        // decoded rounding differences are evaluated with the normal encoded
        // image gate instead of requiring identical JPEG bytes.
        let candidate = jpeg
            .decompress_rgb8(candidate)
            .unwrap_or_else(|error| panic!("decode {name} candidate: {error}"));
        let reference = jpeg
            .decompress_rgb8(reference)
            .unwrap_or_else(|error| panic!("decode {name} reference: {error}"));
        let accuracy = compare_rgb8(&candidate, &reference)
            .unwrap_or_else(|error| panic!("compare decoded {name}: {error}"));
        assert!(
            accuracy.within_one_code_fraction >= 0.999_99,
            "decoded {name} has too many channel-code differences: {accuracy:?}"
        );
        assert!(
            accuracy.max_absolute_code_difference <= 2,
            "decoded {name} exceeds the two-code compatibility gate: {accuracy:?}"
        );
    }

    fn assert_optional_rgb_oracle(name: &str, candidate: &Rgb8Frame, variable: &str) {
        let Some(path) = std::env::var_os(variable) else {
            return;
        };
        let reference = Rgb8Frame::from_pixels(
            candidate.width(),
            candidate.height(),
            fs::read(path).unwrap_or_else(|error| panic!("read {name} RGB oracle: {error}")),
        )
        .unwrap_or_else(|error| panic!("validate {name} RGB oracle: {error}"));
        let accuracy = compare_rgb8(candidate, &reference)
            .unwrap_or_else(|error| panic!("compare {name} RGB oracle: {error}"));
        assert_eq!(
            accuracy.differing_channel_codes, 0,
            "{name} differs from Pillow RGB oracle: {accuracy:?}"
        );
    }

    #[test]
    #[ignore = "explicit component benchmark; run in --release with --ignored"]
    fn benchmark_rgb8_lanczos_derivative() {
        let source = fixture(3_000, 2_000);
        let started = Instant::now();
        let mut samples = Vec::with_capacity(5);
        let mut bounded_bytes = 0_usize;
        for _ in 0..5 {
            let (destination, report) =
                resize_long_edge_with_report(&source, 1_440).expect("benchmark resize");
            assert_eq!(destination.dimensions(), [1_440, 960]);
            samples.push(report.elapsed_micros);
            bounded_bytes = report.peak_owned_bytes_upper_bound;
        }
        samples.sort_unstable();
        eprintln!(
            "RGB8 Lanczos {}x{} -> 1440x960: {:?} us, {} us median, {} bytes bounded working set, {:?} total",
            source.width(),
            source.height(),
            samples,
            samples[2],
            bounded_bytes,
            started.elapsed()
        );
    }
}
