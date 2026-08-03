use std::path::Path;

use super::cache::{FloatFrameInfo, FloatFrameReader, FloatFrameWriter, FrameChannels};
use super::types::{HdrCancellation, HdrError, HdrResult, RadiometricFeatures};

pub const PROPHOTO_LUMINANCE: [f64; 3] = [0.288_040_2, 0.711_874_1, 0.000_085_7];
pub const REGISTRATION_LONG_EDGE: u32 = 900;
const RADIX_SIZE: usize = 1 << 16;
const SIGNAL_TILE_ROWS: u32 = 64;
const TILE_GRID: [usize; 2] = [12, 8];
const MINIMUM_TILE_PIXELS: usize = 300;
const MINIMUM_POPULATED_TILES: usize = 24;

/// Build Python-equivalent normalized log-luminance in a scalar f32 cache.
///
/// The 2nd/98th percentiles use exact four-pass radix selection over positive
/// f64 signal bits. Peak selection scratch is four 65,536-entry u64 histograms
/// (2 MiB) plus one RGB tile, independent of image dimensions.
pub fn registration_signal_cache<Cancellation: HdrCancellation>(
    source: &mut FloatFrameReader,
    scale_to_primary: f64,
    destination: &Path,
    cancellation: &Cancellation,
) -> HdrResult<(FloatFrameReader, usize)> {
    if source.info().channels != FrameChannels::Rgb
        || !scale_to_primary.is_finite()
        || scale_to_primary <= 0.0
    {
        return Err(HdrError::InvalidInput(
            "registration signal requires RGB and a positive finite scale".to_owned(),
        ));
    }
    let ranks = percentile_ranks(source.info().sample_count()? / 3, [0.02, 0.98]);
    let selected = select_signal_ranks(source, scale_to_primary, ranks, cancellation)?;
    let low = interpolate_percentile(selected[0], selected[1], ranks[0]);
    let high = interpolate_percentile(selected[2], selected[3], ranks[1]);
    let range = (high - low).max(1.0e-6);
    let info = FloatFrameInfo {
        width: source.info().width,
        height: source.info().height,
        channels: FrameChannels::Signal,
        frame_index: source.info().frame_index,
        exposure_ev: source.info().exposure_ev,
    };
    let mut writer = FloatFrameWriter::create(destination, info)?;
    let mut rgb = Vec::new();
    let mut signal = Vec::new();
    let mut first_row = 0_u32;
    while first_row < info.height {
        if cancellation.is_cancelled() {
            return Err(HdrError::Cancelled);
        }
        let rows = SIGNAL_TILE_ROWS.min(info.height - first_row);
        source.read_rows(first_row, rows, &mut rgb)?;
        signal.clear();
        signal.reserve((info.width as usize) * rows as usize);
        for pixel in rgb.chunks_exact(3) {
            let value = registration_signal_value(pixel, scale_to_primary);
            signal.push(((value - low) / range).clamp(0.0, 1.0) as f32);
        }
        writer.write_rows(&signal)?;
        first_row += rows;
    }
    let peak = 4_usize
        .checked_mul(RADIX_SIZE)
        .and_then(|value| value.checked_mul(std::mem::size_of::<u64>()))
        .and_then(|value| {
            value.checked_add(
                (info.width as usize)
                    .checked_mul(SIGNAL_TILE_ROWS as usize)?
                    .checked_mul(3)?
                    .checked_mul(std::mem::size_of::<f32>())?,
            )
        })
        .ok_or_else(|| HdrError::InvalidInput("signal scratch size overflows".to_owned()))?;
    Ok((writer.finish()?, peak))
}

/// Measure the registered midtone exposure consistency on OpenCV INTER_AREA
/// RGB analysis images. The inputs are interleaved f32 but all luminance and
/// percentile calculations intentionally use f64 like NumPy.
pub fn radiometric_features(
    primary: &[f32],
    auxiliary: &[f32],
    dimensions: [u32; 2],
    tag_scale_to_primary: f64,
) -> HdrResult<RadiometricFeatures> {
    let pixel_count = (dimensions[0] as usize)
        .checked_mul(dimensions[1] as usize)
        .ok_or_else(|| HdrError::InvalidInput("radiometric image size overflows".to_owned()))?;
    let expected = pixel_count
        .checked_mul(3)
        .ok_or_else(|| HdrError::InvalidInput("radiometric RGB size overflows".to_owned()))?;
    if dimensions.contains(&0)
        || primary.len() != expected
        || auxiliary.len() != expected
        || primary
            .iter()
            .chain(auxiliary)
            .any(|value| !value.is_finite())
        || !tag_scale_to_primary.is_finite()
        || tag_scale_to_primary <= 0.0
    {
        return Err(HdrError::InvalidInput(
            "radiometric analysis requires equal finite RGB images and a positive scale".to_owned(),
        ));
    }
    let width = dimensions[0] as usize;
    let height = dimensions[1] as usize;
    let border = 8_usize.min(width.min(height) / 8);
    let mut residual_image = vec![0.0_f64; pixel_count];
    let mut valid = vec![false; pixel_count];
    let mut residual = Vec::new();
    for index in 0..pixel_count {
        let offset = index * 3;
        let primary_y = luminance(&primary[offset..offset + 3]);
        let auxiliary_y = luminance(&auxiliary[offset..offset + 3]);
        let normalized_y = auxiliary_y * tag_scale_to_primary;
        let value = (primary_y.max(1.0e-8) / normalized_y.max(1.0e-8)).log2();
        residual_image[index] = value;
        let x = index % width;
        let y = index / width;
        let inside_border = border == 0
            || (x >= border && x < width - border && y >= border && y < height - border);
        let accepted = inside_border
            && (0.01..=0.70).contains(&primary_y)
            && (0.003..=0.70).contains(&auxiliary_y);
        valid[index] = accepted;
        if accepted {
            residual.push(value);
        }
    }
    let minimum_samples = 10_000_usize.min(256_usize.max(pixel_count / 100));
    if residual.len() < minimum_samples {
        return Ok(RadiometricFeatures::Invalid {
            reason: "too_few_unclipped_pixels".to_owned(),
            sample_pixels: residual.len(),
            minimum_sample_pixels: Some(minimum_samples),
            analysis_size: dimensions,
            populated_tiles: None,
            minimum_populated_tiles: None,
        });
    }
    residual.sort_by(f64::total_cmp);
    let median = sorted_percentile(&residual, 0.5);
    let mut centered = residual
        .iter()
        .map(|value| *value - median)
        .collect::<Vec<_>>();
    let p10 = sorted_percentile(&centered, 0.1);
    let p90 = sorted_percentile(&centered, 0.9);
    let within = centered.iter().filter(|value| value.abs() <= 0.35).count();
    let mut absolute = centered.iter().map(|value| value.abs()).collect::<Vec<_>>();
    absolute.sort_by(f64::total_cmp);
    let median_absolute_deviation = sorted_percentile(&absolute, 0.5);
    for value in &mut residual_image {
        *value -= median;
    }

    let mut tile_fractions = Vec::new();
    let mut tile_spans = Vec::new();
    for tile_y in 0..TILE_GRID[1] {
        let top = tile_y * height / TILE_GRID[1];
        let bottom = (tile_y + 1) * height / TILE_GRID[1];
        for tile_x in 0..TILE_GRID[0] {
            let left = tile_x * width / TILE_GRID[0];
            let right = (tile_x + 1) * width / TILE_GRID[0];
            let mut tile = Vec::new();
            for y in top..bottom {
                for x in left..right {
                    let index = y * width + x;
                    if valid[index] {
                        tile.push(residual_image[index]);
                    }
                }
            }
            if tile.len() < MINIMUM_TILE_PIXELS {
                continue;
            }
            let tile_within = tile.iter().filter(|value| value.abs() <= 0.35).count();
            tile_fractions.push(tile_within as f64 / tile.len() as f64);
            tile.sort_by(f64::total_cmp);
            tile_spans.push(sorted_percentile(&tile, 0.9) - sorted_percentile(&tile, 0.1));
        }
    }
    if tile_fractions.len() < MINIMUM_POPULATED_TILES {
        return Ok(RadiometricFeatures::Invalid {
            reason: "too_few_populated_radiometric_tiles".to_owned(),
            sample_pixels: residual.len(),
            minimum_sample_pixels: None,
            analysis_size: dimensions,
            populated_tiles: Some(tile_fractions.len()),
            minimum_populated_tiles: Some(MINIMUM_POPULATED_TILES),
        });
    }
    centered.clear();
    Ok(RadiometricFeatures::Valid {
        sample_pixels: residual.len(),
        analysis_size: dimensions,
        median_ev_error_after_tag_normalization: median,
        central_80_percent_span_ev: p90 - p10,
        median_absolute_deviation_ev: median_absolute_deviation,
        fraction_within_0_35_ev: within as f64 / residual.len() as f64,
        populated_tiles: tile_fractions.len(),
        minimum_tile_fraction_within_0_35_ev: tile_fractions
            .into_iter()
            .fold(f64::INFINITY, f64::min),
        maximum_tile_central_80_percent_span_ev: tile_spans
            .into_iter()
            .fold(f64::NEG_INFINITY, f64::max),
        fitted_scale_to_primary: tag_scale_to_primary * 2.0_f64.powf(median),
    })
}

fn luminance(pixel: &[f32]) -> f64 {
    f64::from(pixel[0]) * PROPHOTO_LUMINANCE[0]
        + f64::from(pixel[1]) * PROPHOTO_LUMINANCE[1]
        + f64::from(pixel[2]) * PROPHOTO_LUMINANCE[2]
}

fn registration_signal_value(pixel: &[f32], scale: f64) -> f64 {
    ((luminance(pixel) * scale).max(0.0) * 20.0).ln_1p()
}

#[derive(Debug, Clone, Copy)]
struct PercentileRank {
    low: u64,
    high: u64,
    fraction: f64,
}

fn percentile_ranks(count: u64, quantiles: [f64; 2]) -> [PercentileRank; 2] {
    quantiles.map(|quantile| {
        let position = (count - 1) as f64 * quantile;
        PercentileRank {
            low: position.floor() as u64,
            high: position.ceil() as u64,
            fraction: position.fract(),
        }
    })
}

fn interpolate_percentile(low: f64, high: f64, rank: PercentileRank) -> f64 {
    low + (high - low) * rank.fraction
}

#[derive(Debug, Clone, Copy)]
struct Selection {
    rank: u64,
    prefix: u64,
}

fn select_signal_ranks<Cancellation: HdrCancellation>(
    source: &mut FloatFrameReader,
    scale: f64,
    ranks: [PercentileRank; 2],
    cancellation: &Cancellation,
) -> HdrResult<[f64; 4]> {
    let mut selections = [
        Selection {
            rank: ranks[0].low,
            prefix: 0,
        },
        Selection {
            rank: ranks[0].high,
            prefix: 0,
        },
        Selection {
            rank: ranks[1].low,
            prefix: 0,
        },
        Selection {
            rank: ranks[1].high,
            prefix: 0,
        },
    ];
    let mut counts = vec![0_u64; selections.len() * RADIX_SIZE];
    let mut rgb = Vec::new();
    for level in 0..4_usize {
        counts.fill(0);
        let shift = 48 - level * 16;
        let mut first_row = 0_u32;
        while first_row < source.info().height {
            if cancellation.is_cancelled() {
                return Err(HdrError::Cancelled);
            }
            let rows = SIGNAL_TILE_ROWS.min(source.info().height - first_row);
            source.read_rows(first_row, rows, &mut rgb)?;
            for pixel in rgb.chunks_exact(3) {
                let bits = registration_signal_value(pixel, scale).to_bits();
                for (index, selection) in selections.iter().enumerate() {
                    let prefix_matches =
                        level == 0 || bits >> (64 - level * 16) == selection.prefix;
                    if prefix_matches {
                        let bucket = ((bits >> shift) & 0xffff) as usize;
                        counts[index * RADIX_SIZE + bucket] += 1;
                    }
                }
            }
            first_row += rows;
        }
        for (index, selection) in selections.iter_mut().enumerate() {
            let histogram = &counts[index * RADIX_SIZE..(index + 1) * RADIX_SIZE];
            let bucket = select_bucket(histogram, &mut selection.rank).ok_or_else(|| {
                HdrError::InvalidInput("signal percentile rank has no radix bucket".to_owned())
            })?;
            selection.prefix = (selection.prefix << 16) | bucket as u64;
        }
    }
    Ok(selections.map(|selection| f64::from_bits(selection.prefix)))
}

fn select_bucket(counts: &[u64], rank: &mut u64) -> Option<usize> {
    for (index, count) in counts.iter().copied().enumerate() {
        if *rank < count {
            return Some(index);
        }
        *rank -= count;
    }
    None
}

fn sorted_percentile(sorted: &[f64], quantile: f64) -> f64 {
    let position = (sorted.len() - 1) as f64 * quantile;
    let lower = position.floor() as usize;
    let upper = position.ceil() as usize;
    sorted[lower] + (sorted[upper] - sorted[lower]) * position.fract()
}
