//! The only unsafe boundary for the authored OpenCV C++ bridge.
//!
//! Safety model:
//! - callers provide a regular, non-symlink bridge file and its expected
//!   SHA-256;
//! - ABI and compiled OpenCV versions are checked before any image call;
//! - all slices are length/stride checked in safe Rust;
//! - C++ catches every exception and never retains borrowed image pointers.

#![allow(unsafe_code)]

use std::ffi::CStr;
use std::fs::{self, File};
use std::io::{BufReader, Read};
use std::os::raw::{c_char, c_float, c_int};
use std::path::{Path, PathBuf};

use libloading::Library;
use sha2::{Digest, Sha256};

use super::NoiseError;

const BRIDGE_ABI_VERSION: u32 = 2;
const ERROR_CAPACITY: usize = 4096;
const MAX_OPENCV_THREAD_COUNT: usize = 64;

type AbiVersion = unsafe extern "C" fn() -> u32;
type OpenCvVersion = unsafe extern "C" fn() -> *const c_char;
type FastNlMeans = unsafe extern "C" fn(
    *const u8,
    i32,
    i32,
    isize,
    *mut u8,
    isize,
    c_float,
    c_float,
    i32,
    i32,
    i32,
    *mut c_char,
    usize,
) -> c_int;

pub(crate) struct OpenCvBridge {
    _library: Library,
    fast_nl_means: FastNlMeans,
    path: PathBuf,
    sha256: String,
    opencv_version: String,
    thread_count: i32,
}

impl OpenCvBridge {
    pub(crate) fn load(
        path: &Path,
        expected_sha256: &str,
        expected_opencv_version: &str,
    ) -> Result<Self, NoiseError> {
        validate_sha256(expected_sha256)?;
        let metadata = fs::symlink_metadata(path)?;
        if metadata.file_type().is_symlink() || !metadata.is_file() {
            return Err(NoiseError::BridgeInstallation(format!(
                "OpenCV bridge {} must be a regular non-symlink file",
                path.display()
            )));
        }
        let path = fs::canonicalize(path)?;
        let sha256 = sha256_file(&path)?;
        if sha256 != expected_sha256 {
            return Err(NoiseError::BridgeInstallation(format!(
                "OpenCV bridge {} has SHA-256 {sha256}, expected {expected_sha256}",
                path.display()
            )));
        }
        // SAFETY: the bridge was authored in this module, hash pinned above,
        // and every copied function pointer is validated before return.
        let (library, abi_version, version, fast_nl_means) = unsafe {
            let library = Library::new(&path).map_err(|error| {
                NoiseError::BridgeInstallation(format!(
                    "cannot load OpenCV bridge {}: {error}",
                    path.display()
                ))
            })?;
            let abi_version = *library
                .get::<AbiVersion>(b"fuji_opencv_bridge_abi_version\0")
                .map_err(|error| NoiseError::BridgeInstallation(error.to_string()))?;
            let version = *library
                .get::<OpenCvVersion>(b"fuji_opencv_bridge_opencv_version\0")
                .map_err(|error| NoiseError::BridgeInstallation(error.to_string()))?;
            let fast_nl_means = *library
                .get::<FastNlMeans>(b"fuji_opencv_fast_nl_means_colored_bgr8\0")
                .map_err(|error| NoiseError::BridgeInstallation(error.to_string()))?;
            (library, abi_version, version, fast_nl_means)
        };
        // SAFETY: the no-argument pinned bridge function is now loaded.
        if unsafe { abi_version() } != BRIDGE_ABI_VERSION {
            return Err(NoiseError::BridgeInstallation(
                "OpenCV bridge ABI version mismatch".to_owned(),
            ));
        }
        // SAFETY: the pinned bridge returns the static CV_VERSION string.
        let version_pointer = unsafe { version() };
        if version_pointer.is_null() {
            return Err(NoiseError::BridgeInstallation(
                "OpenCV bridge returned no version".to_owned(),
            ));
        }
        // SAFETY: non-null CV_VERSION is a static NUL-terminated string.
        let opencv_version = unsafe { CStr::from_ptr(version_pointer) }
            .to_string_lossy()
            .into_owned();
        if opencv_version != expected_opencv_version {
            return Err(NoiseError::BridgeInstallation(format!(
                "OpenCV bridge uses {opencv_version}, expected {expected_opencv_version}"
            )));
        }
        let thread_count = selected_opencv_thread_count();
        Ok(Self {
            _library: library,
            fast_nl_means,
            path,
            sha256,
            opencv_version,
            thread_count,
        })
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) fn sha256(&self) -> &str {
        &self.sha256
    }

    pub(crate) fn opencv_version(&self) -> &str {
        &self.opencv_version
    }

    pub(crate) fn thread_count(&self) -> u32 {
        self.thread_count as u32
    }

    pub(crate) fn denoise_bgr8(
        &self,
        source: &[u8],
        destination: &mut [u8],
        width: usize,
        height: usize,
        chroma_strength: f32,
    ) -> Result<(), NoiseError> {
        let stride = width.checked_mul(3).ok_or(NoiseError::ImageTooLarge)?;
        let length = stride
            .checked_mul(height)
            .ok_or(NoiseError::ImageTooLarge)?;
        if source.len() != length || destination.len() != length {
            return Err(NoiseError::InvalidBufferLength {
                expected: length,
                source_length: source.len(),
                destination_length: destination.len(),
            });
        }
        let width = i32::try_from(width).map_err(|_| NoiseError::ImageTooLarge)?;
        let height = i32::try_from(height).map_err(|_| NoiseError::ImageTooLarge)?;
        let stride = isize::try_from(stride).map_err(|_| NoiseError::ImageTooLarge)?;
        let mut error = [0 as c_char; ERROR_CAPACITY];
        // SAFETY: all pointers cover exactly length bytes, dimensions/strides
        // were checked, buffers do not alias under Rust borrowing, and the
        // bridge neither retains pointers nor throws across the C ABI.
        let status = unsafe {
            (self.fast_nl_means)(
                source.as_ptr(),
                width,
                height,
                stride,
                destination.as_mut_ptr(),
                stride,
                0.0,
                chroma_strength,
                7,
                21,
                self.thread_count,
                error.as_mut_ptr(),
                error.len(),
            )
        };
        if status == 0 {
            return Ok(());
        }
        // SAFETY: the bridge always NUL-terminates this initialized buffer.
        let message = unsafe { CStr::from_ptr(error.as_ptr()) }
            .to_string_lossy()
            .into_owned();
        Err(NoiseError::OpenCv { status, message })
    }
}

fn selected_opencv_thread_count() -> i32 {
    let available = std::thread::available_parallelism().map_or(1, usize::from);
    bounded_opencv_thread_count(available)
}

fn bounded_opencv_thread_count(available: usize) -> i32 {
    available.clamp(1, MAX_OPENCV_THREAD_COUNT) as i32
}

fn validate_sha256(value: &str) -> Result<(), NoiseError> {
    if value.len() != 64 || !value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(NoiseError::BridgeInstallation(
            "expected bridge SHA-256 must contain 64 hexadecimal digits".to_owned(),
        ));
    }
    Ok(())
}

fn sha256_file(path: &Path) -> Result<String, NoiseError> {
    let mut source = BufReader::new(File::open(path)?);
    let mut digest = Sha256::new();
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        let count = source.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        digest.update(&buffer[..count]);
    }
    Ok(format!("{:x}", digest.finalize()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opencv_thread_count_uses_available_parallelism_with_a_safety_cap() {
        assert_eq!(bounded_opencv_thread_count(0), 1);
        assert_eq!(bounded_opencv_thread_count(1), 1);
        assert_eq!(bounded_opencv_thread_count(20), 20);
        assert_eq!(bounded_opencv_thread_count(64), 64);
        assert_eq!(bounded_opencv_thread_count(usize::MAX), 64);
    }
}
