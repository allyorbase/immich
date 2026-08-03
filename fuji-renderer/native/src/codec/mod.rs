//! Thin safe wrappers around distribution-provided image codecs.
//!
//! The renderer owns neither a JPEG nor WebP implementation. Codec calls are
//! isolated behind reviewed FFI modules, and callers provide already-encoded
//! interleaved RGB8 pixels.

mod jpeg;
mod webp;

pub use jpeg::{JpegOptions, TurboJpeg, TurboJpegError};
pub use webp::{WebP, WebPError, WebPOptions};
