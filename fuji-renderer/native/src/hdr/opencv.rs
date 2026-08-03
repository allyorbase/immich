mod ffi;

use std::fs::File;
use std::io::Read;
use std::path::Path;

use sha2::{Digest, Sha256};

use super::cache::FloatFrameReader;
use super::registration::{RegistrationBackend, SmallRegistration, WarpBorder};
use super::types::{HdrError, HdrResult, RegistrationMethod, RegistrationRuntime};

const BRIDGE_ABI_VERSION: u32 = 1;

/// A hash-pinned, authored C++ bridge to the distribution OpenCV libraries.
///
/// The bridge contains only C ABI validation and orchestration. Established
/// OpenCV implementations still provide INTER_AREA, Sobel/Gaussian gradient
/// analysis, phase correlation, ECC, affine inversion, and affine warping.
pub struct OpenCvBridge {
    api: ffi::OpenCvApi,
    runtime: RegistrationRuntime,
}

impl std::fmt::Debug for OpenCvBridge {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("OpenCvBridge")
            .field("runtime", &self.runtime)
            .finish_non_exhaustive()
    }
}

impl OpenCvBridge {
    pub fn load(path: &Path, expected_sha256: &str) -> HdrResult<Self> {
        validate_library(path, expected_sha256)?;
        let api = ffi::OpenCvApi::load(path).map_err(HdrError::RegistrationUnavailable)?;
        if api.abi_version() != BRIDGE_ABI_VERSION {
            return Err(HdrError::RegistrationUnavailable(format!(
                "OpenCV bridge ABI is {}; expected {BRIDGE_ABI_VERSION}",
                api.abi_version()
            )));
        }
        let raw_runtime = api.runtime().map_err(HdrError::RegistrationUnavailable)?;
        let gcd = raw_runtime.parallel_framework.eq_ignore_ascii_case("gcd");
        if raw_runtime.reported_threads != 1 && !gcd {
            return Err(HdrError::RegistrationUnavailable(format!(
                "OpenCV reported {} threads after requesting one",
                raw_runtime.reported_threads
            )));
        }
        if raw_runtime.opencl_enabled {
            return Err(HdrError::RegistrationUnavailable(
                "OpenCV bridge did not disable OpenCL".to_owned(),
            ));
        }
        Ok(Self {
            api,
            runtime: RegistrationRuntime {
                library: "opencv".to_owned(),
                version: raw_runtime.version,
                requested_threads: 1,
                reported_threads: raw_runtime.reported_threads,
                thread_limit_enforced: raw_runtime.reported_threads == 1,
                parallel_framework: raw_runtime.parallel_framework,
                opencl_enabled: raw_runtime.opencl_enabled,
            },
        })
    }
}

impl RegistrationBackend for OpenCvBridge {
    fn runtime(&self) -> RegistrationRuntime {
        self.runtime.clone()
    }

    fn resize_area(
        &self,
        source: &FloatFrameReader,
        destination_size: [u32; 2],
    ) -> HdrResult<Vec<f32>> {
        if destination_size.contains(&0) {
            return Err(HdrError::InvalidInput(
                "OpenCV resize dimensions must be nonzero".to_owned(),
            ));
        }
        let samples = (destination_size[0] as usize)
            .checked_mul(destination_size[1] as usize)
            .and_then(|pixels| pixels.checked_mul(source.info().channels.count()))
            .ok_or_else(|| HdrError::InvalidInput("OpenCV resize size overflows".to_owned()))?;
        let mut destination = vec![0.0_f32; samples];
        self.api
            .resize_area(source, destination_size, &mut destination)
            .map_err(HdrError::RegistrationFailed)?;
        validate_output(&destination, "INTER_AREA resize")?;
        Ok(destination)
    }

    fn register_small(
        &self,
        template: &[f32],
        moving: &[f32],
        dimensions: [u32; 2],
    ) -> HdrResult<SmallRegistration> {
        let expected = (dimensions[0] as usize)
            .checked_mul(dimensions[1] as usize)
            .ok_or_else(|| HdrError::InvalidInput("registration size overflows".to_owned()))?;
        if dimensions.contains(&0)
            || template.len() != expected
            || moving.len() != expected
            || template
                .iter()
                .chain(moving)
                .any(|value| !value.is_finite())
        {
            return Err(HdrError::InvalidInput(
                "small registration requires equal finite scalar images".to_owned(),
            ));
        }
        let raw = self
            .api
            .register_small(template, moving, dimensions)
            .map_err(HdrError::RegistrationFailed)?;
        let method = match raw.method {
            0 => RegistrationMethod::PhaseCorrelationTranslation,
            1 => RegistrationMethod::PhaseCorrelationThenGradientEccAffine,
            2 => RegistrationMethod::PhaseCorrelationTranslationEccFailed,
            value => {
                return Err(HdrError::RegistrationFailed(format!(
                    "OpenCV bridge returned unknown registration method {value}"
                )))
            }
        };
        let values = raw
            .selected_warp
            .iter()
            .flat_map(|row| row.iter().map(|value| f64::from(*value)))
            .chain(raw.phase_shift)
            .chain([
                raw.phase_response,
                raw.gradient_rmse_before,
                raw.gradient_rmse_after,
            ]);
        if values.into_iter().any(|value| !value.is_finite())
            || raw.ecc_correlation.is_some_and(|value| !value.is_finite())
        {
            return Err(HdrError::RegistrationFailed(
                "OpenCV bridge returned non-finite registration metrics".to_owned(),
            ));
        }
        Ok(SmallRegistration {
            method,
            phase_shift: raw.phase_shift,
            phase_response: raw.phase_response,
            selected_warp: raw.selected_warp,
            inverse_map: raw.inverse_map,
            ecc_correlation: raw.ecc_correlation,
            gradient_rmse_before: raw.gradient_rmse_before,
            gradient_rmse_after: raw.gradient_rmse_after,
        })
    }

    fn warp_rows(
        &self,
        source: &FloatFrameReader,
        affine: [[f32; 3]; 2],
        inverse_map: bool,
        border: WarpBorder,
        first_row: u32,
        row_count: u32,
        destination: &mut Vec<f32>,
    ) -> HdrResult<()> {
        if row_count == 0
            || first_row >= source.info().height
            || row_count > source.info().height - first_row
            || affine.iter().flatten().any(|value| !value.is_finite())
        {
            return Err(HdrError::InvalidInput(
                "invalid OpenCV warp stripe".to_owned(),
            ));
        }
        let samples = (source.info().width as usize)
            .checked_mul(row_count as usize)
            .and_then(|pixels| pixels.checked_mul(source.info().channels.count()))
            .ok_or_else(|| HdrError::InvalidInput("OpenCV warp size overflows".to_owned()))?;
        destination.resize(samples, 0.0);
        self.api
            .warp_rows(
                source,
                affine,
                inverse_map,
                border,
                first_row,
                row_count,
                destination,
            )
            .map_err(HdrError::RegistrationFailed)?;
        validate_output(destination, "affine warp")
    }
}

fn validate_library(path: &Path, expected_sha256: &str) -> HdrResult<()> {
    if expected_sha256.len() != 64
        || expected_sha256
            .bytes()
            .any(|byte| !byte.is_ascii_digit() && !(b'a'..=b'f').contains(&byte))
    {
        return Err(HdrError::RegistrationUnavailable(
            "OpenCV bridge SHA-256 must be 64 lowercase hexadecimal characters".to_owned(),
        ));
    }
    let metadata = std::fs::symlink_metadata(path).map_err(|error| {
        HdrError::RegistrationUnavailable(format!("cannot inspect bridge: {error}"))
    })?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(HdrError::RegistrationUnavailable(
            "OpenCV bridge must be a regular non-symlink file".to_owned(),
        ));
    }
    let mut file = File::open(path).map_err(|error| {
        HdrError::RegistrationUnavailable(format!("cannot read bridge: {error}"))
    })?;
    let mut digest = Sha256::new();
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        let bytes = file.read(&mut buffer).map_err(|error| {
            HdrError::RegistrationUnavailable(format!("cannot hash bridge: {error}"))
        })?;
        if bytes == 0 {
            break;
        }
        digest.update(&buffer[..bytes]);
    }
    let actual = format!("{:x}", digest.finalize());
    if actual != expected_sha256 {
        return Err(HdrError::RegistrationUnavailable(format!(
            "OpenCV bridge SHA-256 mismatch: expected {expected_sha256}, got {actual}"
        )));
    }
    Ok(())
}

fn validate_output(values: &[f32], operation: &str) -> HdrResult<()> {
    if values.iter().any(|value| !value.is_finite()) {
        return Err(HdrError::RegistrationFailed(format!(
            "OpenCV {operation} returned non-finite samples"
        )));
    }
    Ok(())
}
