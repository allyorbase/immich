//! Safe, bounded-copy WebP compression.

use std::fmt;
use std::io::{self, Write};
use std::path::Path;
use std::sync::Arc;

use self::ffi::WebPApi;

mod ffi;

/// Pillow-compatible settings for an RGB8 lossy WebP derivative.
///
/// The Python renderer always uses libwebp method 6. Keeping that setting out
/// of the public options prevents callers from accidentally producing a
/// derivative with different encoder semantics.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WebPOptions {
    pub quality: u8,
}

impl WebPOptions {
    pub fn validate(self) -> Result<(), WebPError> {
        if !(1..=100).contains(&self.quality) {
            return Err(WebPError::InvalidInput(
                "WebP quality must be between 1 and 100".to_owned(),
            ));
        }
        Ok(())
    }
}

#[derive(Debug)]
pub enum WebPError {
    InvalidInput(String),
    Library(libloading::Error),
    Codec(String),
    Io(io::Error),
}

impl fmt::Display for WebPError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidInput(message) => formatter.write_str(message),
            Self::Library(error) => write!(formatter, "libwebp library error: {error}"),
            Self::Codec(message) => write!(formatter, "WebP compression failed: {message}"),
            Self::Io(error) => write!(formatter, "cannot write WebP output: {error}"),
        }
    }
}

impl std::error::Error for WebPError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Library(error) => Some(error),
            Self::Io(error) => Some(error),
            Self::InvalidInput(_) | Self::Codec(_) => None,
        }
    }
}

impl From<libloading::Error> for WebPError {
    fn from(error: libloading::Error) -> Self {
        Self::Library(error)
    }
}

impl From<io::Error> for WebPError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

/// A loaded libwebp encoder API.
///
/// Every compression owns its libwebp picture and output writer. A loaded API
/// can therefore be shared by the renderer's fixed worker pool.
#[derive(Clone)]
pub struct WebP {
    api: Arc<WebPApi>,
}

impl fmt::Debug for WebP {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_struct("WebP").finish_non_exhaustive()
    }
}

impl WebP {
    /// Load a trusted, distribution-provided libwebp shared library.
    pub fn load(path: &Path) -> Result<Self, WebPError> {
        if !path.is_absolute() {
            return Err(WebPError::InvalidInput(
                "libwebp library path must be absolute".to_owned(),
            ));
        }
        Ok(Self {
            api: Arc::new(WebPApi::load(path)?),
        })
    }

    /// Compress an exact RGB8 frame and stream the encoded bytes to `output`.
    ///
    /// libwebp converts the supplied frame into its owned YUV planes and owns
    /// the compressed allocation until this method returns. Writing directly
    /// from that allocation avoids a second WebP-sized Rust heap copy.
    pub fn compress_rgb8(
        &self,
        rgb: &[u8],
        width: u32,
        height: u32,
        options: WebPOptions,
        output: &mut dyn Write,
    ) -> Result<u64, WebPError> {
        options.validate()?;
        let layout = Rgb8Layout::new(rgb, width, height)?;
        let encoded = self.api.compress(rgb, layout, options)?;
        output.write_all(encoded.as_bytes())?;
        Ok(encoded.len() as u64)
    }
}

#[derive(Debug, Clone, Copy)]
struct Rgb8Layout {
    width: i32,
    height: i32,
    stride: i32,
}

impl Rgb8Layout {
    const MAX_DIMENSION: u32 = 16_383;

    fn new(rgb: &[u8], width: u32, height: u32) -> Result<Self, WebPError> {
        if width == 0 || height == 0 {
            return Err(WebPError::InvalidInput(
                "WebP width and height must be nonzero".to_owned(),
            ));
        }
        if width > Self::MAX_DIMENSION || height > Self::MAX_DIMENSION {
            return Err(WebPError::InvalidInput(format!(
                "WebP dimensions must not exceed {} pixels",
                Self::MAX_DIMENSION
            )));
        }
        let stride = width
            .checked_mul(3)
            .ok_or_else(|| WebPError::InvalidInput("WebP row size overflows".to_owned()))?;
        let expected = u64::from(stride)
            .checked_mul(u64::from(height))
            .and_then(|value| usize::try_from(value).ok())
            .ok_or_else(|| WebPError::InvalidInput("WebP image size overflows".to_owned()))?;
        if rgb.len() != expected {
            return Err(WebPError::InvalidInput(format!(
                "RGB8 buffer has {} bytes; expected {expected}",
                rgb.len()
            )));
        }
        let width = i32::try_from(width)
            .map_err(|_| WebPError::InvalidInput("WebP width exceeds i32".to_owned()))?;
        let height = i32::try_from(height)
            .map_err(|_| WebPError::InvalidInput("WebP height exceeds i32".to_owned()))?;
        let stride = i32::try_from(stride)
            .map_err(|_| WebPError::InvalidInput("WebP stride exceeds i32".to_owned()))?;
        Ok(Self {
            width,
            height,
            stride,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rgb_layout_rejects_dimension_and_length_errors() {
        assert!(Rgb8Layout::new(&[], 0, 1).is_err());
        assert!(Rgb8Layout::new(&[], 16_384, 1).is_err());
        assert!(Rgb8Layout::new(&[0; 5], 2, 1).is_err());
        let layout = Rgb8Layout::new(&[0; 18], 3, 2).expect("valid RGB8 frame");
        assert_eq!((layout.width, layout.height, layout.stride), (3, 2, 9));
    }

    #[test]
    fn options_reject_invalid_quality() {
        assert!(WebPOptions { quality: 0 }.validate().is_err());
        assert!(WebPOptions { quality: 100 }.validate().is_ok());
    }

    #[test]
    fn library_path_must_be_absolute() {
        assert!(matches!(
            WebP::load(Path::new("libwebp.so")),
            Err(WebPError::InvalidInput(_))
        ));
    }

    #[test]
    fn optionally_encodes_with_installed_libwebp() {
        let Some(path) = std::env::var_os("FUJI_TEST_WEBP") else {
            return;
        };
        let codec = WebP::load(Path::new(&path)).expect("load test libwebp");
        let pixels = [
            255, 0, 0, 0, 255, 0, 0, 0, 255, 255, 255, 255, 12, 34, 56, 210, 180, 90,
        ];
        let mut encoded = Vec::new();
        codec
            .compress_rgb8(&pixels, 3, 2, WebPOptions { quality: 95 }, &mut encoded)
            .expect("compress fixture");
        assert!(encoded.starts_with(b"RIFF"));
        assert_eq!(encoded.get(8..12), Some(b"WEBP".as_slice()));
        assert!(encoded.len() >= 20);
    }
}
