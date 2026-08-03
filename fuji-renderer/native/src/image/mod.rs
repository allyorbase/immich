//! Owned RGB8 frames, exact request geometry, and fast derivatives.
//!
//! The develop pipeline emits rows rather than retaining a second float image.
//! [`Rgb8FrameCollector`] is the bounded handoff into the byte-oriented spatial
//! and codec stages. Geometry deliberately follows the current Python/Pillow
//! renderer, including its historical mirror-axis naming.

mod frame;
mod resize;
mod spatial;

pub use frame::{ImageError, Rgb8Frame, Rgb8FrameCollector};
pub use resize::{
    compare_rgb8, long_edge_dimensions, resize_exact, resize_long_edge,
    resize_long_edge_with_report, scaled_dimensions, ResizeAccuracy, ResizeReport,
};
pub use spatial::{
    apply_spatial_operations, CropRect, MirrorDirection, RightAngle, SpatialOperation,
};

#[allow(unused_imports)]
pub(crate) use spatial::apply_request_spatial_edits;
