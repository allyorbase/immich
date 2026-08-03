//! Lightroom-compatible upper-range shaping for preserved RAW headroom.
//!
//! The content decision is image-wide but the selected transform is
//! pointwise. Callers can therefore count over-range pixels while streaming,
//! create one immutable plan, and apply it independently to bounded tiles.

use std::fmt;

pub const DEFAULT_KNEE: f32 = 0.375;
pub const DEFAULT_MINIMUM_OVERRANGE_FRACTION: f64 = 0.001;

const MRAW_HUE_BASE: f64 = 0.10;
const MRAW_HUE_SLOPE: f64 = 2.5;
const MRAW_HUE_MAXIMUM: f64 = 0.25;
const MRAW_CONTRAST_LOWER_BOUND: f64 = 0.35;
const MRAW_CONTRAST_STRENGTH: f64 = 0.10;
const MRAW_SEVERE_HEADROOM_START: f64 = 0.01;
const MRAW_SEVERE_HEADROOM_END: f64 = 0.03;
const MRAW_SATURATION_CONTRAST_START: f64 = 0.75;
const MRAW_SATURATION_CONTRAST_END: f64 = 0.85;
const MRAW_SATURATION_CONTRAST_MAXIMUM: f64 = 0.25;
const MRAW_FUSED_HEADROOM_START: f64 = 0.70;
const MRAW_FUSED_HEADROOM_END: f64 = 1.00;
const MRAW_FUSED_CONTRAST_MAXIMUM: f64 = 0.15;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HighlightOptions {
    pub requested: bool,
    pub knee: f32,
    pub minimum_overrange_fraction: f64,
    pub mraw_highlight_treatment: bool,
    pub fused_chromatic_refinement: bool,
    pub fused_chromatic_refinement_weight: f64,
    pub mraw_severe_headroom_fraction: Option<f64>,
}

impl Default for HighlightOptions {
    fn default() -> Self {
        Self {
            requested: true,
            knee: DEFAULT_KNEE,
            minimum_overrange_fraction: DEFAULT_MINIMUM_OVERRANGE_FRACTION,
            mraw_highlight_treatment: false,
            fused_chromatic_refinement: false,
            fused_chromatic_refinement_weight: 1.0,
            mraw_severe_headroom_fraction: None,
        }
    }
}

impl HighlightOptions {
    fn validate(self) -> Result<(), HighlightError> {
        if !self.knee.is_finite() || !(0.0..1.0).contains(&self.knee) {
            return Err(HighlightError::InvalidConfiguration(
                "highlight knee must be finite and between zero and one".to_owned(),
            ));
        }
        for (name, value) in [
            (
                "minimum over-range fraction",
                self.minimum_overrange_fraction,
            ),
            (
                "fused chromatic-refinement weight",
                self.fused_chromatic_refinement_weight,
            ),
        ] {
            if !value.is_finite() || !(0.0..=1.0).contains(&value) {
                return Err(HighlightError::InvalidConfiguration(format!(
                    "{name} must be finite and between zero and one"
                )));
            }
        }
        if self.fused_chromatic_refinement && !self.mraw_highlight_treatment {
            return Err(HighlightError::InvalidConfiguration(
                "fused refinement requires M-RAW highlight treatment".to_owned(),
            ));
        }
        if let Some(value) = self.mraw_severe_headroom_fraction {
            if !value.is_finite() || !(0.0..=1.0).contains(&value) {
                return Err(HighlightError::InvalidConfiguration(
                    "M-RAW severe-headroom fraction must be between zero and one".to_owned(),
                ));
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HighlightPlan {
    pub requested: bool,
    pub enabled: bool,
    pub overrange_pixel_fraction: f64,
    pub knee: f32,
    pub hue_preservation_amount: f64,
    pub highlight_contrast_amount: f64,
    pub severe_headroom_scene_weight: f64,
    pub fused_chromatic_refinement_weight: f64,
    fused_chromatic_refinement_enabled: bool,
}

impl HighlightPlan {
    pub fn from_counts(
        overrange_pixels: u64,
        total_pixels: u64,
        options: HighlightOptions,
    ) -> Result<Self, HighlightError> {
        options.validate()?;
        if total_pixels == 0 || overrange_pixels > total_pixels {
            return Err(HighlightError::InvalidCounts {
                overrange_pixels,
                total_pixels,
            });
        }
        let fraction = overrange_pixels as f64 / total_pixels as f64;
        let enabled = options.requested && fraction >= options.minimum_overrange_fraction;
        let fused_weight = if options.fused_chromatic_refinement {
            options.fused_chromatic_refinement_weight
        } else {
            0.0
        };
        let fused_enabled = enabled && fused_weight > 0.0;
        let hue_preservation_amount = if enabled && options.mraw_highlight_treatment {
            (MRAW_HUE_BASE + MRAW_HUE_SLOPE * fraction).min(MRAW_HUE_MAXIMUM)
        } else {
            0.0
        };
        let highlight_contrast_amount = if enabled && options.mraw_highlight_treatment {
            MRAW_CONTRAST_STRENGTH
        } else {
            0.0
        };
        let severe_fraction = options.mraw_severe_headroom_fraction.unwrap_or(0.0);
        Ok(Self {
            requested: options.requested,
            enabled,
            overrange_pixel_fraction: fraction,
            knee: options.knee,
            hue_preservation_amount,
            highlight_contrast_amount,
            severe_headroom_scene_weight: smoothstep(
                severe_fraction,
                MRAW_SEVERE_HEADROOM_START,
                MRAW_SEVERE_HEADROOM_END,
            ),
            fused_chromatic_refinement_weight: fused_weight,
            fused_chromatic_refinement_enabled: fused_enabled,
        })
    }

    pub fn analyze(rgb: &[f32], options: HighlightOptions) -> Result<Self, HighlightError> {
        validate_rgb(rgb)?;
        let overrange = rgb
            .chunks_exact(3)
            .filter(|pixel| pixel.iter().any(|value| *value > 1.0))
            .count() as u64;
        Self::from_counts(overrange, (rgb.len() / 3) as u64, options)
    }

    pub fn apply_in_place(self, rgb: &mut [f32]) -> Result<(), HighlightError> {
        validate_rgb(rgb)?;
        for pixel in rgb.chunks_exact_mut(3) {
            let source = [pixel[0], pixel[1], pixel[2]];
            pixel.copy_from_slice(&self.apply_pixel(source));
        }
        Ok(())
    }

    fn apply_pixel(self, source: [f32; 3]) -> [f32; 3] {
        if !self.enabled {
            return source.map(|value| value.clamp(0.0, 1.0));
        }
        let per_channel = source.map(|value| shoulder(value, self.knee));
        if self.hue_preservation_amount == 0.0 {
            return per_channel.map(|value| value.clamp(0.0, 1.0));
        }

        // These first calculations intentionally remain f32. NumPy selects
        // its float32 loops for the corresponding source/max/where stages.
        let source_maximum = source[0].max(source[1]).max(source[2]);
        let source_minimum = source[0].min(source[1]).min(source[2]);
        let mapped_maximum = shoulder(source_maximum, self.knee);
        let maximum_scale = if source_maximum > 1.0e-12 {
            mapped_maximum / source_maximum
        } else {
            1.0
        };
        let hue_preserving = source.map(|value| (value * maximum_scale).clamp(0.0, 1.0));

        let fused_headroom_gate = if self.fused_chromatic_refinement_enabled {
            smoothstep(
                f64::from(source_maximum),
                MRAW_FUSED_HEADROOM_START,
                MRAW_FUSED_HEADROOM_END,
            ) * self.fused_chromatic_refinement_weight
        } else {
            0.0
        };
        let hue_amount = self.hue_preservation_amount
            + fused_headroom_gate * (MRAW_HUE_MAXIMUM - self.hue_preservation_amount);
        let mut result = [0.0_f64; 3];
        for channel in 0..3 {
            result[channel] = f64::from(per_channel[channel])
                + hue_amount * f64::from(hue_preserving[channel] - per_channel[channel]);
        }

        if self.highlight_contrast_amount > 0.0 {
            // NumPy performs the float32 division before storing it in the
            // float64 saturation array.
            let source_saturation = if source_maximum > 1.0e-12 {
                f64::from((source_maximum - source_minimum) / source_maximum)
            } else {
                0.0
            };
            let saturation_gate = smoothstep(
                source_saturation.clamp(0.0, 1.0),
                MRAW_SATURATION_CONTRAST_START,
                MRAW_SATURATION_CONTRAST_END,
            );
            let scene_gate = self.severe_headroom_scene_weight;
            let amount = if scene_gate == 0.0 && !self.fused_chromatic_refinement_enabled {
                self.highlight_contrast_amount
            } else {
                let saturation_adaptive = (1.0 - scene_gate) * self.highlight_contrast_amount
                    + scene_gate * MRAW_SATURATION_CONTRAST_MAXIMUM * saturation_gate;
                if self.fused_chromatic_refinement_enabled {
                    let fused_adaptive = self.highlight_contrast_amount
                        + (1.0 - scene_gate)
                            * fused_headroom_gate
                            * (MRAW_FUSED_CONTRAST_MAXIMUM - self.highlight_contrast_amount);
                    saturation_adaptive.max(fused_adaptive)
                } else {
                    saturation_adaptive
                }
            };
            result = apply_highlight_contrast(result, amount);
        }
        result.map(|value| value.clamp(0.0, 1.0) as f32)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum HighlightError {
    InvalidBufferLength(usize),
    NonFiniteInput {
        pixel: usize,
        channel: usize,
    },
    InvalidCounts {
        overrange_pixels: u64,
        total_pixels: u64,
    },
    InvalidConfiguration(String),
}

impl fmt::Display for HighlightError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidBufferLength(length) => write!(
                formatter,
                "highlight RGB buffer length {length} is not a nonempty multiple of three"
            ),
            Self::NonFiniteInput { pixel, channel } => {
                write!(
                    formatter,
                    "highlight pixel {pixel}, channel {channel} is not finite"
                )
            }
            Self::InvalidCounts {
                overrange_pixels,
                total_pixels,
            } => write!(
                formatter,
                "invalid highlight counts {overrange_pixels}/{total_pixels}"
            ),
            Self::InvalidConfiguration(message) => formatter.write_str(message),
        }
    }
}

impl std::error::Error for HighlightError {}

fn validate_rgb(rgb: &[f32]) -> Result<(), HighlightError> {
    if rgb.is_empty() || rgb.len() % 3 != 0 {
        return Err(HighlightError::InvalidBufferLength(rgb.len()));
    }
    for (pixel, channels) in rgb.chunks_exact(3).enumerate() {
        for (channel, value) in channels.iter().enumerate() {
            if !value.is_finite() {
                return Err(HighlightError::NonFiniteInput { pixel, channel });
            }
        }
    }
    Ok(())
}

fn shoulder(value: f32, knee: f32) -> f32 {
    if value <= knee {
        return value;
    }
    let headroom = 1.0_f32 - knee;
    let delta = (value - knee).max(0.0);
    knee + headroom * delta / (delta + headroom)
}

fn smoothstep(value: f64, low: f64, high: f64) -> f64 {
    let position = ((value - low) / (high - low)).clamp(0.0, 1.0);
    position * position * (3.0 - 2.0 * position)
}

fn apply_highlight_contrast(source: [f64; 3], amount: f64) -> [f64; 3] {
    let maximum = source[0].max(source[1]).max(source[2]);
    let position =
        ((maximum - MRAW_CONTRAST_LOWER_BOUND) / (1.0 - MRAW_CONTRAST_LOWER_BOUND)).clamp(0.0, 1.0);
    let sine = (std::f64::consts::PI * position).sin();
    let reduction = amount * (1.0 - MRAW_CONTRAST_LOWER_BOUND) * sine * sine;
    let mapped_maximum = maximum - reduction;
    let scale = if maximum > 1.0e-12 {
        mapped_maximum / maximum
    } else {
        1.0
    };
    source.map(|value| (value * scale).clamp(0.0, 1.0))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn samples() -> Vec<f32> {
        vec![
            -0.2, 0.0, 0.2, 0.374, 0.375, 0.376, 0.4, 0.7, 1.0, 1.01, 1.4, 2.5, 0.9, 0.7, 1.4, 1.7,
            0.4, 0.2, 0.12, 0.13, 0.14,
        ]
    }

    #[test]
    fn ordinary_shoulder_matches_python_float32_bits() {
        let mut rgb = samples();
        let plan = HighlightPlan::analyze(&rgb, HighlightOptions::default()).expect("plan");
        assert!(plan.enabled);
        plan.apply_in_place(&mut rgb).expect("highlight transform");
        let expected = [
            0x0000_0000,
            0x0000_0000,
            0x3e4c_cccd,
            0x3ebf_7cee,
            0x3ec0_0000,
            0x3ec0_82dc,
            0x3ecc_4ec5,
            0x3f16_bca2,
            0x3f30_0000,
            0x3f30_a28a,
            0x3f43_64da,
            0x3f5b_a2e8,
            0x3f29_0b22,
            0x3f16_bca2,
            0x3f43_64da,
            0x3f4c_b7cc,
            0x3ecc_4ec5,
            0x3e4c_cccd,
            0x3df5_c28f,
            0x3e05_1eb8,
            0x3e0f_5c29,
        ];
        assert_eq!(
            rgb.iter().map(|value| value.to_bits()).collect::<Vec<_>>(),
            expected
        );
    }

    #[test]
    fn content_gate_and_disabled_path_are_explicit() {
        let options = HighlightOptions {
            minimum_overrange_fraction: 0.51,
            ..HighlightOptions::default()
        };
        let mut rgb = [0.2, 0.4, 1.2, -0.5, 0.3, 0.8];
        let plan = HighlightPlan::analyze(&rgb, options).expect("plan");
        assert!(!plan.enabled);
        plan.apply_in_place(&mut rgb).expect("hard clip");
        assert_eq!(rgb, [0.2, 0.4, 1.0, 0.0, 0.3, 0.8]);
    }

    #[test]
    fn mraw_refinement_matches_python_float32_oracle() {
        let mut rgb = samples();
        let options = HighlightOptions {
            mraw_highlight_treatment: true,
            fused_chromatic_refinement: true,
            fused_chromatic_refinement_weight: 0.63,
            mraw_severe_headroom_fraction: Some(0.021),
            ..HighlightOptions::default()
        };
        let plan = HighlightPlan::analyze(&rgb, options).expect("M-RAW plan");
        plan.apply_in_place(&mut rgb).expect("M-RAW transform");
        let expected = [
            0x0000_0000,
            0x0000_0000,
            0x3e4c_cccd,
            0x3ebe_f7c6,
            0x3ebf_7a7d,
            0x3ebf_fd0c,
            0x3ea8_4d7f,
            0x3f00_7c84,
            0x3f1d_3326,
            0x3f15_5231,
            0x3f2b_2cc3,
            0x3f54_0e1d,
            0x3f11_8644,
            0x3efc_f279,
            0x3f33_c14f,
            0x3f37_afb6,
            0x3e9f_194f,
            0x3e1f_6e1f,
            0x3df5_c28f,
            0x3e05_1eb8,
            0x3e0f_5c29,
        ];
        assert_eq!(
            rgb.iter().map(|value| value.to_bits()).collect::<Vec<_>>(),
            expected
        );
    }

    #[test]
    fn invalid_tiles_are_transactional() {
        let original = [0.2, 0.3, 0.4, f32::NAN, 0.2, 0.1];
        let mut rgb = original;
        let plan = HighlightPlan::from_counts(0, 2, HighlightOptions::default()).expect("plan");
        assert!(plan.apply_in_place(&mut rgb).is_err());
        assert_eq!(rgb[0..3], original[0..3]);
        assert!(rgb[3].is_nan());
    }
}
