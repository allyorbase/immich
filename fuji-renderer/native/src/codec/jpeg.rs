//! Safe, bounded-memory TurboJPEG compression.

use std::fmt;
use std::io::{self, Write};
use std::path::Path;
use std::sync::Arc;

use self::ffi::TurboJpegApi;
use crate::image::{ImageError, Rgb8Frame};

mod ffi;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JpegOptions {
    pub quality: u8,
    pub progressive: bool,
}

impl JpegOptions {
    pub fn validate(self) -> Result<(), TurboJpegError> {
        if !(1..=100).contains(&self.quality) {
            return Err(TurboJpegError::InvalidInput(
                "JPEG quality must be between 1 and 100".to_owned(),
            ));
        }
        Ok(())
    }
}

#[derive(Debug)]
pub enum TurboJpegError {
    InvalidInput(String),
    Library(libloading::Error),
    Codec(String),
    Image(ImageError),
    Io(io::Error),
}

impl fmt::Display for TurboJpegError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidInput(message) => formatter.write_str(message),
            Self::Library(error) => write!(formatter, "TurboJPEG library error: {error}"),
            Self::Codec(message) => write!(formatter, "TurboJPEG codec failed: {message}"),
            Self::Image(error) => write!(formatter, "cannot allocate decoded JPEG: {error}"),
            Self::Io(error) => write!(formatter, "cannot write JPEG output: {error}"),
        }
    }
}

impl std::error::Error for TurboJpegError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Library(error) => Some(error),
            Self::Image(error) => Some(error),
            Self::Io(error) => Some(error),
            Self::InvalidInput(_) | Self::Codec(_) => None,
        }
    }
}

impl From<libloading::Error> for TurboJpegError {
    fn from(error: libloading::Error) -> Self {
        Self::Library(error)
    }
}

impl From<io::Error> for TurboJpegError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<ImageError> for TurboJpegError {
    fn from(error: ImageError) -> Self {
        Self::Image(error)
    }
}

/// A loaded TurboJPEG API. Each compression creates its own native handle, so
/// one instance can be shared safely by the fixed worker pool.
#[derive(Clone)]
pub struct TurboJpeg {
    api: Arc<TurboJpegApi>,
}

impl fmt::Debug for TurboJpeg {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_struct("TurboJpeg").finish_non_exhaustive()
    }
}

impl TurboJpeg {
    /// Load a trusted, distribution-provided TurboJPEG shared library.
    pub fn load(path: &Path) -> Result<Self, TurboJpegError> {
        if !path.is_absolute() {
            return Err(TurboJpegError::InvalidInput(
                "TurboJPEG library path must be absolute".to_owned(),
            ));
        }
        Ok(Self {
            api: Arc::new(TurboJpegApi::load(path)?),
        })
    }

    /// Compress an exact RGB8 frame and stream the encoded bytes to `output`.
    ///
    /// TurboJPEG owns the compressed allocation only until this method
    /// returns. Writing directly from that allocation avoids a second JPEG
    /// sized heap copy.
    pub fn compress_rgb8(
        &self,
        rgb: &[u8],
        width: u32,
        height: u32,
        options: JpegOptions,
        output: &mut dyn Write,
    ) -> Result<u64, TurboJpegError> {
        options.validate()?;
        let layout = Rgb8Layout::new(rgb, width, height)?;
        let encoded = self.api.compress(rgb, layout, options)?;
        output.write_all(encoded.as_bytes())?;
        Ok(encoded.len() as u64)
    }

    /// Decompress one complete JPEG into Pillow-compatible interleaved RGB8.
    ///
    /// Pillow 10.2.0 also asks libjpeg-turbo for RGB output with its default
    /// fancy chroma upsampling and accurate integer IDCT. This path makes the
    /// staged full-size JPEG, rather than the pre-encoding frame, the source
    /// for preview and thumbnail generation.
    pub fn decompress_rgb8(&self, encoded: &[u8]) -> Result<Rgb8Frame, TurboJpegError> {
        let dimensions = self.api.decompressed_dimensions(encoded)?;
        let mut frame = Rgb8Frame::new(dimensions[0], dimensions[1])?;
        let layout = Rgb8Layout::new(frame.pixels(), dimensions[0], dimensions[1])?;
        self.api.decompress(encoded, frame.pixels_mut(), layout)?;
        Ok(frame)
    }
}

#[derive(Debug, Clone, Copy)]
struct Rgb8Layout {
    width: i32,
    height: i32,
    pitch: i32,
}

impl Rgb8Layout {
    fn new(rgb: &[u8], width: u32, height: u32) -> Result<Self, TurboJpegError> {
        if width == 0 || height == 0 {
            return Err(TurboJpegError::InvalidInput(
                "JPEG width and height must be nonzero".to_owned(),
            ));
        }
        let pitch = width
            .checked_mul(3)
            .ok_or_else(|| TurboJpegError::InvalidInput("JPEG row size overflows".to_owned()))?;
        let expected = u64::from(pitch)
            .checked_mul(u64::from(height))
            .and_then(|value| usize::try_from(value).ok())
            .ok_or_else(|| TurboJpegError::InvalidInput("JPEG image size overflows".to_owned()))?;
        if rgb.len() != expected {
            return Err(TurboJpegError::InvalidInput(format!(
                "RGB8 buffer has {} bytes; expected {expected}",
                rgb.len()
            )));
        }
        let width = i32::try_from(width)
            .map_err(|_| TurboJpegError::InvalidInput("JPEG width exceeds i32".to_owned()))?;
        let height = i32::try_from(height)
            .map_err(|_| TurboJpegError::InvalidInput("JPEG height exceeds i32".to_owned()))?;
        let pitch = i32::try_from(pitch)
            .map_err(|_| TurboJpegError::InvalidInput("JPEG pitch exceeds i32".to_owned()))?;
        Ok(Self {
            width,
            height,
            pitch,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rgb_layout_rejects_dimension_and_length_errors() {
        assert!(Rgb8Layout::new(&[], 0, 1).is_err());
        assert!(Rgb8Layout::new(&[0; 5], 2, 1).is_err());
        let layout = Rgb8Layout::new(&[0; 18], 3, 2).expect("valid RGB8 frame");
        assert_eq!((layout.width, layout.height, layout.pitch), (3, 2, 9));
    }

    #[test]
    fn options_reject_invalid_quality() {
        assert!(JpegOptions {
            quality: 0,
            progressive: false
        }
        .validate()
        .is_err());
        assert!(JpegOptions {
            quality: 100,
            progressive: true
        }
        .validate()
        .is_ok());
    }

    #[test]
    fn optionally_encodes_with_installed_turbojpeg() {
        let Some(path) = std::env::var_os("FUJI_TEST_TURBOJPEG") else {
            return;
        };
        let codec = TurboJpeg::load(Path::new(&path)).expect("load test TurboJPEG");
        let pixels = [
            255, 0, 0, 0, 255, 0, 0, 0, 255, 255, 255, 255, 12, 34, 56, 210, 180, 90,
        ];
        let mut encoded = Vec::new();
        codec
            .compress_rgb8(
                &pixels,
                3,
                2,
                JpegOptions {
                    quality: 95,
                    progressive: false,
                },
                &mut encoded,
            )
            .expect("compress fixture");
        assert!(encoded.starts_with(&[0xff, 0xd8]));
        assert!(encoded.ends_with(&[0xff, 0xd9]));
        let decoded = codec.decompress_rgb8(&encoded).expect("decompress fixture");
        assert_eq!(decoded.dimensions(), [3, 2]);
        // Pillow 10.2.0's `Image.open(...).convert("RGB").tobytes()` for the
        // exact encoded fixture above.
        assert_eq!(
            decoded.pixels(),
            &[255, 0, 8, 0, 255, 0, 0, 0, 253, 255, 255, 251, 15, 35, 59, 204, 178, 85]
        );
    }
}
