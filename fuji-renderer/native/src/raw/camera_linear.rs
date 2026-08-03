//! Bounded camera-linear cache representation and deterministic tile transform.
//!
//! LibRaw calls `scale_colors` before X-Trans interpolation. Consequently a
//! neutral-WB, already-demosaiced cache cannot reproduce a differently
//! white-balanced decode exactly in clipped pixels or wherever the demosaic
//! algorithm responds non-linearly to channel gains. This module deliberately
//! preserves those semantics in its name and API: it is a fast preview cache,
//! not a substitute for the exact direct decode used for final output.

use thiserror::Error;

use super::DecodeMetadata;

/// LibRaw's effective three-channel camera RGB to linear ProPhoto-D65 transform.
pub type CameraToProPhotoMatrix = [[f32; 3]; 3];

// Exact constants used by LibRaw 0.21.2 (`LibRaw_constants::prophoto_rgb`).
// Despite LibRaw's historical display name, these are its output-color=4
// working-space coefficients and must not be replaced with a generic ICC
// matrix if code-level compatibility is desired.
const LIBRAW_PROPHOTO_FROM_SRGB: [[f64; 3]; 3] = [
    [0.529_317, 0.330_092, 0.140_588],
    [0.098_368, 0.873_465, 0.028_169],
    [0.016_879, 0.117_663, 0.865_457],
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CameraLinearOptions {
    pub half_size: bool,
    pub preserve_highlight_headroom: bool,
}

impl Default for CameraLinearOptions {
    fn default() -> Self {
        Self {
            half_size: true,
            preserve_highlight_headroom: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct CameraLinearRaw {
    pub width: u32,
    pub height: u32,
    /// Interleaved, neutral-multiplier, demosaiced LibRaw camera RGB.
    pub pixels: Vec<u16>,
    pub metadata: DecodeMetadata,
    pub camera_to_linear_prophoto: CameraToProPhotoMatrix,
}

impl CameraLinearRaw {
    pub fn pixel_count(&self) -> usize {
        self.width as usize * self.height as usize
    }

    pub fn expected_sample_count(&self) -> Option<usize> {
        self.pixel_count().checked_mul(3)
    }

    pub fn transform(
        &self,
        white_balance: [f32; 4],
    ) -> Result<CameraLinearTransform, CameraLinearError> {
        CameraLinearTransform::new(white_balance, self.camera_to_linear_prophoto)
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CameraLinearTransform {
    normalized_white_balance: [f32; 3],
    camera_to_linear_prophoto: CameraToProPhotoMatrix,
}

#[derive(Debug, Error, Clone, PartialEq)]
pub enum CameraLinearError {
    #[error("camera-linear input length {input} differs from output length {output}")]
    LengthMismatch { input: usize, output: usize },
    #[error("camera-linear tile length {0} is not divisible by three")]
    InvalidTileLength(usize),
    #[error("white-balance multipliers are invalid")]
    InvalidWhiteBalance,
    #[error("camera-to-ProPhoto matrix is invalid")]
    InvalidMatrix,
    #[error("linear output scale {0} is invalid")]
    InvalidOutputScale(f32),
}

impl CameraLinearTransform {
    pub fn new(
        white_balance: [f32; 4],
        camera_to_linear_prophoto: CameraToProPhotoMatrix,
    ) -> Result<Self, CameraLinearError> {
        let normalized_white_balance = normalized_libraw_white_balance(white_balance)?;
        if camera_to_linear_prophoto
            .iter()
            .flatten()
            .any(|value| !value.is_finite())
        {
            return Err(CameraLinearError::InvalidMatrix);
        }
        Ok(Self {
            normalized_white_balance,
            camera_to_linear_prophoto,
        })
    }

    pub fn normalized_white_balance(&self) -> [f32; 3] {
        self.normalized_white_balance
    }

    /// Convert one interleaved RGB16 tile to LibRaw-compatible ProPhoto codes.
    ///
    /// The output buffer is supplied by the caller, so memory remains bounded
    /// by the chosen tile size. Integer truncation and clipping mirror
    /// LibRaw's `scale_colors_loop` and `convert_to_rgb_loop` operations after
    /// the neutral demosaic. The unavoidable pre/post-demosaic ordering
    /// difference is measured by the real-RAF regression test.
    pub fn write_prophoto_u16(
        &self,
        camera_linear: &[u16],
        output: &mut [u16],
    ) -> Result<(), CameraLinearError> {
        validate_tile_buffers(camera_linear, output)?;
        for (source, destination) in camera_linear
            .chunks_exact(3)
            .zip(output.chunks_exact_mut(3))
        {
            let scaled = [
                clip_u16(f32::from(source[0]) * self.normalized_white_balance[0]),
                clip_u16(f32::from(source[1]) * self.normalized_white_balance[1]),
                clip_u16(f32::from(source[2]) * self.normalized_white_balance[2]),
            ];
            for (row, value) in destination.iter_mut().enumerate() {
                let matrix = self.camera_to_linear_prophoto[row];
                let transformed = matrix[0] * f32::from(scaled[0])
                    + matrix[1] * f32::from(scaled[1])
                    + matrix[2] * f32::from(scaled[2]);
                *value = clip_u16(transformed);
            }
        }
        Ok(())
    }

    /// Convert one RGB16 tile to scene-linear `f32` ProPhoto values.
    ///
    /// `code_scale` should be the decode metadata's
    /// `headroom.uint16_to_linear_scale`. The conversion intentionally passes
    /// through the exact RGB16 compatibility codes before scaling, matching
    /// the existing renderer's LibRaw boundary rather than inventing extra
    /// highlight information.
    pub fn write_prophoto_f32(
        &self,
        camera_linear: &[u16],
        output: &mut [f32],
        code_scale: f32,
    ) -> Result<(), CameraLinearError> {
        if camera_linear.len() != output.len() {
            return Err(CameraLinearError::LengthMismatch {
                input: camera_linear.len(),
                output: output.len(),
            });
        }
        if camera_linear.len() % 3 != 0 {
            return Err(CameraLinearError::InvalidTileLength(camera_linear.len()));
        }
        if !code_scale.is_finite() || code_scale <= 0.0 {
            return Err(CameraLinearError::InvalidOutputScale(code_scale));
        }
        for (source, destination) in camera_linear
            .chunks_exact(3)
            .zip(output.chunks_exact_mut(3))
        {
            let scaled = [
                clip_u16(f32::from(source[0]) * self.normalized_white_balance[0]),
                clip_u16(f32::from(source[1]) * self.normalized_white_balance[1]),
                clip_u16(f32::from(source[2]) * self.normalized_white_balance[2]),
            ];
            for (row, value) in destination.iter_mut().enumerate() {
                let matrix = self.camera_to_linear_prophoto[row];
                let transformed = matrix[0] * f32::from(scaled[0])
                    + matrix[1] * f32::from(scaled[1])
                    + matrix[2] * f32::from(scaled[2]);
                *value = f32::from(clip_u16(transformed)) * code_scale;
            }
        }
        Ok(())
    }
}

pub(crate) fn camera_to_linear_prophoto_matrix(
    rgb_camera: [[f32; 4]; 3],
) -> Result<CameraToProPhotoMatrix, CameraLinearError> {
    if rgb_camera.iter().flatten().any(|value| !value.is_finite()) {
        return Err(CameraLinearError::InvalidMatrix);
    }
    const IDENTITY_RGB_CAMERA: [[f32; 4]; 3] = [
        [1.0, 0.0, 0.0, 0.0],
        [0.0, 1.0, 0.0, 0.0],
        [0.0, 0.0, 1.0, 0.0],
    ];
    if rgb_camera == IDENTITY_RGB_CAMERA {
        // Pinned LibRaw 0.21.2 has no camera color coefficients for X-T5 or
        // X100VI. It marks that identity fallback as `raw_color`, causing
        // convert_to_rgb to bypass even a requested output-color matrix. This
        // identity is therefore the *effective* transform and is proven
        // against a same-WB output_color=0/4 real-RAF oracle in decoder tests.
        return Ok([[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]]);
    }
    let mut output = [[0.0_f32; 3]; 3];
    for (row, output_row) in output.iter_mut().enumerate() {
        for (column, output_value) in output_row.iter_mut().enumerate() {
            // This apparently fussy f64 accumulation followed by an f32 cast
            // on every term mirrors C++ compound assignment to LibRaw's
            // `float out_cam[3][4]` from a double constant table.
            for (intermediate, coefficient) in
                LIBRAW_PROPHOTO_FROM_SRGB[row].iter().copied().enumerate()
            {
                *output_value = (f64::from(*output_value)
                    + coefficient * f64::from(rgb_camera[intermediate][column]))
                    as f32;
            }
        }
    }
    if output.iter().flatten().any(|value| !value.is_finite()) {
        return Err(CameraLinearError::InvalidMatrix);
    }
    Ok(output)
}

fn normalized_libraw_white_balance(
    mut white_balance: [f32; 4],
) -> Result<[f32; 3], CameraLinearError> {
    if white_balance.iter().any(|value| !value.is_finite())
        || white_balance[..3].iter().any(|value| *value <= 0.0)
        || white_balance[3] < 0.0
    {
        return Err(CameraLinearError::InvalidWhiteBalance);
    }
    if white_balance[1] == 0.0 {
        white_balance[1] = 1.0;
    }
    if white_balance[3] == 0.0 {
        // Both supported Fuji cameras are three-color X-Trans sources.
        // LibRaw fills its otherwise-unused fourth gain with green before finding
        // the shared normalization minimum.
        white_balance[3] = white_balance[1];
    }
    let minimum = white_balance.iter().copied().fold(f32::INFINITY, f32::min);
    if !minimum.is_finite() || minimum <= 0.0 {
        return Err(CameraLinearError::InvalidWhiteBalance);
    }
    let normalized = [
        white_balance[0] / minimum,
        white_balance[1] / minimum,
        white_balance[2] / minimum,
    ];
    if normalized
        .iter()
        .any(|value| !value.is_finite() || *value <= 0.0)
    {
        return Err(CameraLinearError::InvalidWhiteBalance);
    }
    Ok(normalized)
}

fn validate_tile_buffers(input: &[u16], output: &[u16]) -> Result<(), CameraLinearError> {
    if input.len() != output.len() {
        return Err(CameraLinearError::LengthMismatch {
            input: input.len(),
            output: output.len(),
        });
    }
    if input.len() % 3 != 0 {
        return Err(CameraLinearError::InvalidTileLength(input.len()));
    }
    Ok(())
}

fn clip_u16(value: f32) -> u16 {
    // Rust's float-to-integer conversion truncates toward zero and saturates,
    // matching LibRaw's positive-domain `(int)` plus `CLIP` sequence.
    value as u16
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn white_balance_matches_libraw_minimum_normalization() {
        let transform = CameraLinearTransform::new(
            [531.0, 302.0, 775.0, 0.0],
            [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]],
        )
        .expect("valid transform");
        assert_eq!(
            transform.normalized_white_balance(),
            [531.0 / 302.0, 1.0, 775.0 / 302.0]
        );
    }

    #[test]
    fn tile_conversion_is_bounded_and_deterministic() {
        let transform = CameraLinearTransform::new(
            [2.0, 1.0, 4.0, 0.0],
            [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]],
        )
        .expect("valid transform");
        let input = [10_000, 20_000, 30_000, 40_000, 50_000, 60_000];
        let mut codes = [0_u16; 6];
        transform
            .write_prophoto_u16(&input, &mut codes)
            .expect("convert codes");
        assert_eq!(codes, [20_000, 20_000, 65_535, 65_535, 50_000, 65_535]);

        let mut floats = [0.0_f32; 6];
        transform
            .write_prophoto_f32(&input, &mut floats, 1.0 / 65_535.0)
            .expect("convert floats");
        for (actual, expected) in floats.iter().zip(codes) {
            assert_eq!(*actual, f32::from(expected) / 65_535.0);
        }
    }

    #[test]
    fn libraw_raw_color_identity_is_the_effective_transform() {
        let matrix = camera_to_linear_prophoto_matrix([
            [1.0, 0.0, 0.0, 0.0],
            [0.0, 1.0, 0.0, 0.0],
            [0.0, 0.0, 1.0, 0.0],
        ])
        .expect("compose identity camera matrix");
        assert_eq!(matrix, [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0],]);
    }

    #[test]
    fn non_identity_libraw_matrix_composition_rounds_to_f32() {
        let rgb_camera = [
            [0.9, 0.1, 0.0, 0.0],
            [0.0, 1.0, 0.0, 0.0],
            [0.0, 0.2, 0.8, 0.0],
        ];
        let matrix = camera_to_linear_prophoto_matrix(rgb_camera)
            .expect("compose non-identity camera matrix");
        let mut expected = [[0.0_f32; 3]; 3];
        for (row, expected_row) in expected.iter_mut().enumerate() {
            for (column, expected_value) in expected_row.iter_mut().enumerate() {
                for (intermediate, coefficient) in
                    LIBRAW_PROPHOTO_FROM_SRGB[row].iter().copied().enumerate()
                {
                    *expected_value = (f64::from(*expected_value)
                        + coefficient * f64::from(rgb_camera[intermediate][column]))
                        as f32;
                }
            }
        }
        assert_eq!(matrix, expected);
    }

    #[test]
    fn rejects_invalid_buffers_and_controls() {
        let identity = [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]];
        assert_eq!(
            CameraLinearTransform::new([1.0, 0.0, 1.0, 0.0], identity),
            Err(CameraLinearError::InvalidWhiteBalance)
        );
        assert_eq!(
            CameraLinearTransform::new([f32::MAX, f32::MIN_POSITIVE, 1.0, 0.0], identity),
            Err(CameraLinearError::InvalidWhiteBalance)
        );
        let transform = CameraLinearTransform::new([1.0; 4], identity).unwrap();
        assert_eq!(
            transform.write_prophoto_u16(&[1, 2, 3], &mut [0; 2]),
            Err(CameraLinearError::LengthMismatch {
                input: 3,
                output: 2
            })
        );
    }
}
