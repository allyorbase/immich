#![allow(unsafe_code)]

//! Audited unsafe boundary for the authored `fuji_opencv_bridge` C ABI.

use std::ffi::{c_char, c_int, c_uint, c_ulonglong, CStr, CString};
use std::path::Path;

use libloading::Library;

use crate::hdr::cache::FloatFrameReader;
use crate::hdr::registration::WarpBorder;

const ERROR_BYTES: usize = 1024;

type AbiVersion = unsafe extern "C" fn() -> c_uint;
type Runtime = unsafe extern "C" fn(
    *mut c_char,
    usize,
    *mut c_char,
    usize,
    *mut c_uint,
    *mut c_uint,
    *mut c_char,
    usize,
) -> c_int;
type ResizeArea = unsafe extern "C" fn(
    *const c_char,
    c_ulonglong,
    c_uint,
    c_uint,
    c_uint,
    c_uint,
    c_uint,
    *mut f32,
    usize,
    *mut c_char,
    usize,
) -> c_int;
type RegisterSmall = unsafe extern "C" fn(
    *const f32,
    *const f32,
    c_uint,
    c_uint,
    *mut RawSmallRegistration,
    *mut c_char,
    usize,
) -> c_int;
type WarpRows = unsafe extern "C" fn(
    *const c_char,
    c_ulonglong,
    c_uint,
    c_uint,
    c_uint,
    *const f32,
    c_uint,
    c_uint,
    c_uint,
    c_uint,
    *mut f32,
    usize,
    *mut c_char,
    usize,
) -> c_int;

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
struct RawSmallRegistration {
    method: c_uint,
    inverse_map: c_uint,
    ecc_present: c_uint,
    reserved: c_uint,
    phase_shift_x: f64,
    phase_shift_y: f64,
    phase_response: f64,
    selected_warp: [f32; 6],
    ecc_correlation: f64,
    gradient_rmse_before: f64,
    gradient_rmse_after: f64,
}

#[derive(Debug)]
pub(super) struct RuntimeInfo {
    pub version: String,
    pub parallel_framework: String,
    pub reported_threads: u32,
    pub opencl_enabled: bool,
}

#[derive(Debug, Clone, Copy)]
pub(super) struct RegistrationInfo {
    pub method: u32,
    pub inverse_map: bool,
    pub phase_shift: [f64; 2],
    pub phase_response: f64,
    pub selected_warp: [[f32; 3]; 2],
    pub ecc_correlation: Option<f64>,
    pub gradient_rmse_before: f64,
    pub gradient_rmse_after: f64,
}

pub(super) struct OpenCvApi {
    _library: Library,
    abi_version: AbiVersion,
    runtime: Runtime,
    resize_area: ResizeArea,
    register_small: RegisterSmall,
    warp_rows: WarpRows,
}

impl std::fmt::Debug for OpenCvApi {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("OpenCvApi").finish_non_exhaustive()
    }
}

impl OpenCvApi {
    pub(super) fn load(path: &Path) -> Result<Self, String> {
        // SAFETY: The deployment supplies an explicit, pre-hashed path. The
        // library is retained for at least as long as every copied symbol.
        let library = unsafe { Library::new(path) }.map_err(|error| error.to_string())?;
        // SAFETY: Signatures are defined by the adjacent authored C header;
        // missing symbols fail startup rather than being called.
        let abi_version = unsafe {
            *library
                .get::<AbiVersion>(b"fuji_cv_abi_version\0")
                .map_err(|error| error.to_string())?
        };
        let runtime = unsafe {
            *library
                .get::<Runtime>(b"fuji_cv_runtime\0")
                .map_err(|error| error.to_string())?
        };
        let resize_area = unsafe {
            *library
                .get::<ResizeArea>(b"fuji_cv_resize_area\0")
                .map_err(|error| error.to_string())?
        };
        let register_small = unsafe {
            *library
                .get::<RegisterSmall>(b"fuji_cv_register_small\0")
                .map_err(|error| error.to_string())?
        };
        let warp_rows = unsafe {
            *library
                .get::<WarpRows>(b"fuji_cv_warp_rows\0")
                .map_err(|error| error.to_string())?
        };
        Ok(Self {
            _library: library,
            abi_version,
            runtime,
            resize_area,
            register_small,
            warp_rows,
        })
    }

    pub(super) fn abi_version(&self) -> u32 {
        // SAFETY: The zero-argument bridge function has no preconditions.
        unsafe { (self.abi_version)() }
    }

    pub(super) fn runtime(&self) -> Result<RuntimeInfo, String> {
        let mut version = c_char_buffer::<128>();
        let mut framework = c_char_buffer::<128>();
        let mut reported_threads = 0_u32;
        let mut opencl = 0_u32;
        let mut error = c_char_buffer::<ERROR_BYTES>();
        // SAFETY: Every output points to writable storage of the supplied
        // length and the bridge guarantees NUL termination.
        let status = unsafe {
            (self.runtime)(
                version.as_mut_ptr(),
                version.len(),
                framework.as_mut_ptr(),
                framework.len(),
                &mut reported_threads,
                &mut opencl,
                error.as_mut_ptr(),
                error.len(),
            )
        };
        status_result(status, &error)?;
        Ok(RuntimeInfo {
            version: c_string(&version)?,
            parallel_framework: c_string(&framework)?,
            reported_threads,
            opencl_enabled: opencl != 0,
        })
    }

    pub(super) fn resize_area(
        &self,
        source: &FloatFrameReader,
        destination_size: [u32; 2],
        destination: &mut [f32],
    ) -> Result<(), String> {
        let path = path_string(source.path())?;
        let mut error = c_char_buffer::<ERROR_BYTES>();
        let info = source.info();
        // SAFETY: Rust validates source metadata and destination length. The
        // C bridge independently revalidates the file and all buffer bounds.
        let status = unsafe {
            (self.resize_area)(
                path.as_ptr(),
                source.payload_offset(),
                info.width,
                info.height,
                info.channels.count() as u32,
                destination_size[0],
                destination_size[1],
                destination.as_mut_ptr(),
                destination.len(),
                error.as_mut_ptr(),
                error.len(),
            )
        };
        status_result(status, &error)
    }

    pub(super) fn register_small(
        &self,
        template: &[f32],
        moving: &[f32],
        dimensions: [u32; 2],
    ) -> Result<RegistrationInfo, String> {
        let mut output = RawSmallRegistration::default();
        let mut error = c_char_buffer::<ERROR_BYTES>();
        // SAFETY: Both images have width*height initialized samples and output
        // points to its exact C-compatible representation.
        let status = unsafe {
            (self.register_small)(
                template.as_ptr(),
                moving.as_ptr(),
                dimensions[0],
                dimensions[1],
                &mut output,
                error.as_mut_ptr(),
                error.len(),
            )
        };
        status_result(status, &error)?;
        Ok(RegistrationInfo {
            method: output.method,
            inverse_map: output.inverse_map != 0,
            phase_shift: [output.phase_shift_x, output.phase_shift_y],
            phase_response: output.phase_response,
            selected_warp: [
                [
                    output.selected_warp[0],
                    output.selected_warp[1],
                    output.selected_warp[2],
                ],
                [
                    output.selected_warp[3],
                    output.selected_warp[4],
                    output.selected_warp[5],
                ],
            ],
            ecc_correlation: (output.ecc_present != 0).then_some(output.ecc_correlation),
            gradient_rmse_before: output.gradient_rmse_before,
            gradient_rmse_after: output.gradient_rmse_after,
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn warp_rows(
        &self,
        source: &FloatFrameReader,
        affine: [[f32; 3]; 2],
        inverse_map: bool,
        border: WarpBorder,
        first_row: u32,
        row_count: u32,
        destination: &mut [f32],
    ) -> Result<(), String> {
        let path = path_string(source.path())?;
        let matrix = [
            affine[0][0],
            affine[0][1],
            affine[0][2],
            affine[1][0],
            affine[1][1],
            affine[1][2],
        ];
        let mut error = c_char_buffer::<ERROR_BYTES>();
        let info = source.info();
        // SAFETY: The bridge receives exact buffer lengths and independently
        // checks file size, row range, channel count, and output capacity.
        let status = unsafe {
            (self.warp_rows)(
                path.as_ptr(),
                source.payload_offset(),
                info.width,
                info.height,
                info.channels.count() as u32,
                matrix.as_ptr(),
                u32::from(inverse_map),
                match border {
                    WarpBorder::Reflect => 0,
                    WarpBorder::ConstantZero => 1,
                },
                first_row,
                row_count,
                destination.as_mut_ptr(),
                destination.len(),
                error.as_mut_ptr(),
                error.len(),
            )
        };
        status_result(status, &error)
    }
}

fn c_char_buffer<const N: usize>() -> [c_char; N] {
    [0 as c_char; N]
}

fn path_string(path: &Path) -> Result<CString, String> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        CString::new(path.as_os_str().as_bytes())
            .map_err(|_| "OpenCV cache path contains a NUL byte".to_owned())
    }
    #[cfg(not(unix))]
    {
        CString::new(path.to_string_lossy().as_bytes())
            .map_err(|_| "OpenCV cache path contains a NUL byte".to_owned())
    }
}

fn status_result(status: c_int, error: &[c_char]) -> Result<(), String> {
    if status == 0 {
        Ok(())
    } else {
        c_string(error).and_then(|message| {
            if message.is_empty() {
                Err(format!("OpenCV bridge failed with status {status}"))
            } else {
                Err(message)
            }
        })
    }
}

fn c_string(buffer: &[c_char]) -> Result<String, String> {
    if buffer.is_empty() || !buffer.contains(&0) {
        return Err("OpenCV bridge returned a non-terminated string".to_owned());
    }
    // SAFETY: Presence of a NUL was checked within the allocation.
    Ok(unsafe { CStr::from_ptr(buffer.as_ptr()) }
        .to_string_lossy()
        .into_owned())
}

#[cfg(test)]
mod tests {
    use super::{c_char, c_char_buffer, c_string};

    #[test]
    fn bridge_string_buffers_use_the_platform_c_char_type() {
        let mut buffer = c_char_buffer::<3>();
        buffer[0] = b'o' as c_char;
        buffer[1] = b'k' as c_char;
        assert_eq!(c_string(&buffer).expect("terminated C string"), "ok");
    }
}
