use thiserror::Error;

use crate::pipeline::{OrderedOutputSink, PipelineIoError};

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum ImageError {
    #[error("RGB8 frame dimensions must be nonzero")]
    ZeroDimensions,
    #[error("RGB8 frame byte size overflows this platform")]
    SizeOverflow,
    #[error("could not allocate {bytes} bytes for an RGB8 frame")]
    Allocation { bytes: usize },
    #[error("RGB8 frame contains {actual} bytes; expected exactly {expected}")]
    InvalidBufferSize { actual: usize, expected: usize },
    #[error("output row width {actual} does not match frame width {expected}")]
    RowWidthMismatch { actual: u32, expected: u32 },
    #[error("output rows begin at {actual}; the next ordered row is {expected}")]
    UnorderedRows { actual: u32, expected: u32 },
    #[error("output row count must be nonzero")]
    ZeroRowCount,
    #[error("output row range {first_row}..{end_row} exceeds frame height {height}")]
    RowBounds {
        first_row: u32,
        end_row: u64,
        height: u32,
    },
    #[error("output tile contains {actual} bytes; expected exactly {expected}")]
    InvalidTileSize { actual: usize, expected: usize },
    #[error("output collector is poisoned by an earlier row error")]
    CollectorPoisoned,
    #[error("output collector received {actual} of {expected} rows")]
    IncompleteFrame { actual: u32, expected: u32 },
    #[error("invalid spatial edit: {0}")]
    InvalidSpatialEdit(String),
    #[error("image resize failed: {0}")]
    Resize(String),
    #[error("RGB8 comparison dimensions differ: {candidate:?} versus {reference:?}")]
    ComparisonDimensions {
        candidate: [u32; 2],
        reference: [u32; 2],
    },
}

pub(crate) fn rgb8_byte_len(width: u32, height: u32) -> Result<usize, ImageError> {
    if width == 0 || height == 0 {
        return Err(ImageError::ZeroDimensions);
    }
    (width as usize)
        .checked_mul(height as usize)
        .and_then(|pixels| pixels.checked_mul(3))
        .ok_or(ImageError::SizeOverflow)
}

fn allocate_zeroed(bytes: usize) -> Result<Vec<u8>, ImageError> {
    let mut pixels = Vec::new();
    pixels
        .try_reserve_exact(bytes)
        .map_err(|_| ImageError::Allocation { bytes })?;
    pixels.resize(bytes, 0);
    Ok(pixels)
}

/// An owned, tightly packed, row-major RGB8 image.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rgb8Frame {
    width: u32,
    height: u32,
    pixels: Vec<u8>,
}

impl Rgb8Frame {
    pub fn new(width: u32, height: u32) -> Result<Self, ImageError> {
        let byte_len = rgb8_byte_len(width, height)?;
        Ok(Self {
            width,
            height,
            pixels: allocate_zeroed(byte_len)?,
        })
    }

    pub fn from_pixels(width: u32, height: u32, pixels: Vec<u8>) -> Result<Self, ImageError> {
        let expected = rgb8_byte_len(width, height)?;
        if pixels.len() != expected {
            return Err(ImageError::InvalidBufferSize {
                actual: pixels.len(),
                expected,
            });
        }
        Ok(Self {
            width,
            height,
            pixels,
        })
    }

    pub const fn width(&self) -> u32 {
        self.width
    }

    pub const fn height(&self) -> u32 {
        self.height
    }

    pub const fn dimensions(&self) -> [u32; 2] {
        [self.width, self.height]
    }

    pub fn pixels(&self) -> &[u8] {
        &self.pixels
    }

    pub fn pixels_mut(&mut self) -> &mut [u8] {
        &mut self.pixels
    }

    /// Bytes reserved by the owned pixel vector (normally identical to len).
    pub fn allocated_bytes(&self) -> usize {
        self.pixels.capacity()
    }

    pub fn into_pixels(self) -> Vec<u8> {
        self.pixels
    }
}

/// Collects pipeline tiles into one complete RGB8 frame.
///
/// Tiles must be gap-free, non-overlapping, top-to-bottom, and exactly sized.
/// Any invalid write poisons the collector so it cannot later publish a
/// superficially complete frame.
#[derive(Debug)]
pub struct Rgb8FrameCollector {
    width: u32,
    height: u32,
    next_row: u32,
    pixels: Vec<u8>,
    poisoned: bool,
}

impl Rgb8FrameCollector {
    pub fn new(width: u32, height: u32) -> Result<Self, ImageError> {
        let byte_len = rgb8_byte_len(width, height)?;
        Ok(Self {
            width,
            height,
            next_row: 0,
            pixels: allocate_zeroed(byte_len)?,
            poisoned: false,
        })
    }

    pub const fn next_row(&self) -> u32 {
        self.next_row
    }

    pub const fn dimensions(&self) -> [u32; 2] {
        [self.width, self.height]
    }

    pub fn write_rows_checked(
        &mut self,
        first_row: u32,
        row_count: u32,
        width: u32,
        rgb8: &[u8],
    ) -> Result<(), ImageError> {
        let result = self.check_and_copy_rows(first_row, row_count, width, rgb8);
        if result.is_err() {
            self.poisoned = true;
        }
        result
    }

    fn check_and_copy_rows(
        &mut self,
        first_row: u32,
        row_count: u32,
        width: u32,
        rgb8: &[u8],
    ) -> Result<(), ImageError> {
        if self.poisoned {
            return Err(ImageError::CollectorPoisoned);
        }
        if width != self.width {
            return Err(ImageError::RowWidthMismatch {
                actual: width,
                expected: self.width,
            });
        }
        if first_row != self.next_row {
            return Err(ImageError::UnorderedRows {
                actual: first_row,
                expected: self.next_row,
            });
        }
        if row_count == 0 {
            return Err(ImageError::ZeroRowCount);
        }
        let end_row = u64::from(first_row) + u64::from(row_count);
        if end_row > u64::from(self.height) {
            return Err(ImageError::RowBounds {
                first_row,
                end_row,
                height: self.height,
            });
        }
        let row_bytes = (self.width as usize)
            .checked_mul(3)
            .ok_or(ImageError::SizeOverflow)?;
        let expected = row_bytes
            .checked_mul(row_count as usize)
            .ok_or(ImageError::SizeOverflow)?;
        if rgb8.len() != expected {
            return Err(ImageError::InvalidTileSize {
                actual: rgb8.len(),
                expected,
            });
        }
        let start = (first_row as usize)
            .checked_mul(row_bytes)
            .ok_or(ImageError::SizeOverflow)?;
        let end = start
            .checked_add(expected)
            .ok_or(ImageError::SizeOverflow)?;
        self.pixels[start..end].copy_from_slice(rgb8);
        self.next_row = u32::try_from(end_row).map_err(|_| ImageError::SizeOverflow)?;
        Ok(())
    }

    pub fn finish(self) -> Result<Rgb8Frame, ImageError> {
        if self.poisoned {
            return Err(ImageError::CollectorPoisoned);
        }
        if self.next_row != self.height {
            return Err(ImageError::IncompleteFrame {
                actual: self.next_row,
                expected: self.height,
            });
        }
        Rgb8Frame::from_pixels(self.width, self.height, self.pixels)
    }
}

impl OrderedOutputSink for Rgb8FrameCollector {
    fn write_rows(
        &mut self,
        first_row: u32,
        row_count: u32,
        width: u32,
        rgb8: &[u8],
    ) -> Result<(), PipelineIoError> {
        self.write_rows_checked(first_row, row_count, width, rgb8)
            .map_err(|error| PipelineIoError::new(error.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::{ImageError, Rgb8Frame, Rgb8FrameCollector};
    use crate::pipeline::OrderedOutputSink;

    #[test]
    fn frame_requires_exact_storage() {
        assert!(matches!(
            Rgb8Frame::from_pixels(2, 1, vec![0; 5]),
            Err(ImageError::InvalidBufferSize {
                actual: 5,
                expected: 6
            })
        ));
        assert!(matches!(
            Rgb8Frame::new(0, 1),
            Err(ImageError::ZeroDimensions)
        ));
    }

    #[test]
    fn collector_accepts_ordered_complete_tiles() {
        let mut collector = Rgb8FrameCollector::new(2, 3).expect("collector");
        collector.write_rows(0, 2, 2, &[1; 12]).expect("first tile");
        collector.write_rows(2, 1, 2, &[2; 6]).expect("second tile");
        let frame = collector.finish().expect("complete frame");
        assert_eq!(frame.dimensions(), [2, 3]);
        assert_eq!(&frame.pixels()[..12], &[1; 12]);
        assert_eq!(&frame.pixels()[12..], &[2; 6]);
    }

    #[test]
    fn collector_rejects_gap_overlap_width_bounds_and_length() {
        let cases = [
            (1, 1, 2, vec![0; 6]),
            (0, 1, 3, vec![0; 9]),
            (0, 3, 2, vec![0; 18]),
            (0, 1, 2, vec![0; 5]),
            (0, 0, 2, Vec::new()),
        ];
        for (first, rows, width, data) in cases {
            let mut collector = Rgb8FrameCollector::new(2, 2).expect("collector");
            assert!(collector.write_rows(first, rows, width, &data).is_err());
            assert_eq!(collector.finish(), Err(ImageError::CollectorPoisoned));
        }
    }

    #[test]
    fn collector_does_not_publish_incomplete_storage() {
        let mut collector = Rgb8FrameCollector::new(1, 2).expect("collector");
        collector.write_rows(0, 1, 1, &[7; 3]).expect("row");
        assert_eq!(
            collector.finish(),
            Err(ImageError::IncompleteFrame {
                actual: 1,
                expected: 2
            })
        );
    }
}
