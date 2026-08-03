//! Bounded-memory Fujifilm three-frame M-RAW registration and fusion.
//!
//! Full-resolution linear-ProPhoto frames live in validated temporary f32
//! caches. Registration analysis retains only a 900-pixel-long-edge image,
//! registered auxiliaries are written in ordered stripes, and radiance fusion
//! retains three RGB tiles rather than three anonymous float frames.

mod cache;
mod gate;
mod merge;
mod opencv;
mod radiometry;
mod registration;
mod types;

pub use cache::{
    materialize_rgb_source, FloatFrameInfo, FloatFrameReader, FloatFrameWriter, FrameChannels,
};
pub use gate::{static_gate_decision, StaticGateThresholds};
pub use merge::{FusionMode, MrawFusionRowSource};
pub use opencv::OpenCvBridge;
pub use radiometry::{radiometric_features, registration_signal_cache};
pub use registration::{
    analyze_and_register_triplet, prepare_primary_fallback, MrawFusionRejection, RegisteredTriplet,
    RegistrationBackend, RegistrationScratchPaths, TripletRegistration,
};
pub use types::{
    AuxiliaryAnalysis, GateChecks, GateObserved, HdrCancellation, HdrError, HdrMemoryReport,
    HdrResult, MrawFusionAnalysis, NeverCancel, RadiometricFeatures, RegistrationMethod,
    RegistrationMetrics, RegistrationRuntime,
};

#[cfg(test)]
mod tests;
