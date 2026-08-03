#![allow(unsafe_code)]

//! Audited unsafe boundary for TurboJPEG 2.x's stable C API.

use std::ffi::{c_char, c_int, c_ulong, c_void, CStr};
use std::path::Path;
use std::ptr;

use libloading::Library;

use super::{JpegOptions, Rgb8Layout, TurboJpegError};

const TJPF_RGB: c_int = 0;
const TJSAMP_444: c_int = 0;
const TJSAMP_420: c_int = 2;
const TJFLAG_ACCURATEDCT: c_int = 4_096;
const TJFLAG_PROGRESSIVE: c_int = 16_384;

type InitCompress = unsafe extern "C" fn() -> *mut c_void;
type InitDecompress = unsafe extern "C" fn() -> *mut c_void;
type Compress2 = unsafe extern "C" fn(
    *mut c_void,
    *const u8,
    c_int,
    c_int,
    c_int,
    c_int,
    *mut *mut u8,
    *mut c_ulong,
    c_int,
    c_int,
    c_int,
) -> c_int;
type DecompressHeader3 = unsafe extern "C" fn(
    *mut c_void,
    *const u8,
    c_ulong,
    *mut c_int,
    *mut c_int,
    *mut c_int,
    *mut c_int,
) -> c_int;
type Decompress2 = unsafe extern "C" fn(
    *mut c_void,
    *const u8,
    c_ulong,
    *mut u8,
    c_int,
    c_int,
    c_int,
    c_int,
    c_int,
) -> c_int;
type Destroy = unsafe extern "C" fn(*mut c_void) -> c_int;
type Free = unsafe extern "C" fn(*mut u8);
type ErrorString = unsafe extern "C" fn(*mut c_void) -> *const c_char;

pub(super) struct TurboJpegApi {
    _library: Library,
    init_compress: InitCompress,
    init_decompress: InitDecompress,
    compress_2: Compress2,
    decompress_header_3: DecompressHeader3,
    decompress_2: Decompress2,
    destroy: Destroy,
    free: Free,
    error_string: ErrorString,
}

impl std::fmt::Debug for TurboJpegApi {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("TurboJpegApi")
            .finish_non_exhaustive()
    }
}

impl TurboJpegApi {
    pub(super) fn load(path: &Path) -> Result<Self, TurboJpegError> {
        // SAFETY: The path is explicitly supplied by the deployment config.
        // Symbols are copied while `library` remains stored in this object,
        // so no function pointer can outlive its loaded image.
        let library = unsafe { Library::new(path) }?;
        // SAFETY: Names and signatures come directly from TurboJPEG 2.x's
        // public `turbojpeg.h`; startup fails if any required symbol is absent.
        let init_compress = unsafe { *library.get::<InitCompress>(b"tjInitCompress\0")? };
        let init_decompress = unsafe { *library.get::<InitDecompress>(b"tjInitDecompress\0")? };
        let compress_2 = unsafe { *library.get::<Compress2>(b"tjCompress2\0")? };
        let decompress_header_3 =
            unsafe { *library.get::<DecompressHeader3>(b"tjDecompressHeader3\0")? };
        let decompress_2 = unsafe { *library.get::<Decompress2>(b"tjDecompress2\0")? };
        let destroy = unsafe { *library.get::<Destroy>(b"tjDestroy\0")? };
        let free = unsafe { *library.get::<Free>(b"tjFree\0")? };
        let error_string = unsafe { *library.get::<ErrorString>(b"tjGetErrorStr2\0")? };
        Ok(Self {
            _library: library,
            init_compress,
            init_decompress,
            compress_2,
            decompress_header_3,
            decompress_2,
            destroy,
            free,
            error_string,
        })
    }

    pub(super) fn compress<'api>(
        &'api self,
        rgb: &[u8],
        layout: Rgb8Layout,
        options: JpegOptions,
    ) -> Result<EncodedJpeg<'api>, TurboJpegError> {
        // SAFETY: `tjInitCompress` takes no inputs and returns an opaque handle.
        let handle = unsafe { (self.init_compress)() };
        if handle.is_null() {
            return Err(TurboJpegError::Codec(self.last_error(ptr::null_mut())));
        }
        let handle = CodecHandle { api: self, handle };
        let mut destination = ptr::null_mut();
        let mut destination_length: c_ulong = 0;
        let subsampling = if options.quality >= 80 {
            TJSAMP_444
        } else {
            TJSAMP_420
        };
        // Pillow's JPEG encoder uses libjpeg's accurate integer DCT.  The
        // TurboJPEG API otherwise selects its implementation-specific fast
        // compression DCT, which leaves a visible 8x8 residual even when the
        // input RGB8 pixels are identical.
        let flags = TJFLAG_ACCURATEDCT
            | if options.progressive {
                TJFLAG_PROGRESSIVE
            } else {
                0
            };
        // SAFETY: `rgb` was length-checked for the exact pitch and height.
        // TurboJPEG allocates `destination`; EncodedJpeg frees it with the
        // matching `tjFree` and keeps both the API and compressor alive.
        let result = unsafe {
            (self.compress_2)(
                handle.handle,
                rgb.as_ptr(),
                layout.width,
                layout.pitch,
                layout.height,
                TJPF_RGB,
                &mut destination,
                &mut destination_length,
                subsampling,
                c_int::from(options.quality),
                flags,
            )
        };
        if result != 0 || destination.is_null() {
            if !destination.is_null() {
                // SAFETY: TurboJPEG returned this allocation.
                unsafe { (self.free)(destination) };
            }
            return Err(TurboJpegError::Codec(self.last_error(handle.handle)));
        }
        let length = usize::try_from(destination_length).map_err(|_| {
            // SAFETY: TurboJPEG returned this allocation.
            unsafe { (self.free)(destination) };
            TurboJpegError::Codec("encoded JPEG length exceeds usize".to_owned())
        })?;
        Ok(EncodedJpeg {
            api: self,
            _handle: handle,
            data: destination,
            length,
        })
    }

    pub(super) fn decompressed_dimensions(
        &self,
        encoded: &[u8],
    ) -> Result<[u32; 2], TurboJpegError> {
        let encoded_length = encoded_length(encoded)?;
        // SAFETY: `tjInitDecompress` takes no inputs and returns an opaque
        // handle consumed by `CodecHandle`.
        let handle = unsafe { (self.init_decompress)() };
        if handle.is_null() {
            return Err(TurboJpegError::Codec(self.last_error(ptr::null_mut())));
        }
        let handle = CodecHandle { api: self, handle };
        let mut width = 0;
        let mut height = 0;
        let mut subsampling = 0;
        let mut color_space = 0;
        // SAFETY: `encoded` remains valid for its checked C length; all four
        // output pointers refer to initialized writable integers.
        let result = unsafe {
            (self.decompress_header_3)(
                handle.handle,
                encoded.as_ptr(),
                encoded_length,
                &mut width,
                &mut height,
                &mut subsampling,
                &mut color_space,
            )
        };
        if result != 0 {
            return Err(TurboJpegError::Codec(self.last_error(handle.handle)));
        }
        if width <= 0 || height <= 0 {
            return Err(TurboJpegError::Codec(format!(
                "decoder returned invalid dimensions {width}x{height}"
            )));
        }
        Ok([width as u32, height as u32])
    }

    pub(super) fn decompress(
        &self,
        encoded: &[u8],
        destination: &mut [u8],
        layout: Rgb8Layout,
    ) -> Result<(), TurboJpegError> {
        let encoded_length = encoded_length(encoded)?;
        // SAFETY: `tjInitDecompress` takes no inputs and returns an opaque
        // handle consumed by `CodecHandle`.
        let handle = unsafe { (self.init_decompress)() };
        if handle.is_null() {
            return Err(TurboJpegError::Codec(self.last_error(ptr::null_mut())));
        }
        let handle = CodecHandle { api: self, handle };
        // SAFETY: The safe layer validated `destination` for exactly
        // `layout.pitch * layout.height` bytes. The immutable JPEG buffer and
        // mutable RGB buffer do not overlap and remain alive through the call.
        let result = unsafe {
            (self.decompress_2)(
                handle.handle,
                encoded.as_ptr(),
                encoded_length,
                destination.as_mut_ptr(),
                layout.width,
                layout.pitch,
                layout.height,
                TJPF_RGB,
                TJFLAG_ACCURATEDCT,
            )
        };
        if result != 0 {
            return Err(TurboJpegError::Codec(self.last_error(handle.handle)));
        }
        Ok(())
    }

    fn last_error(&self, handle: *mut c_void) -> String {
        // SAFETY: The function accepts a compressor handle or NULL and returns
        // a library-owned NUL-terminated message valid through this call.
        let message = unsafe { (self.error_string)(handle) };
        if message.is_null() {
            return "unknown TurboJPEG error".to_owned();
        }
        // SAFETY: `tjGetErrorStr2` promises a NUL-terminated C string.
        unsafe { CStr::from_ptr(message) }
            .to_string_lossy()
            .into_owned()
    }
}

fn encoded_length(encoded: &[u8]) -> Result<c_ulong, TurboJpegError> {
    if encoded.is_empty() {
        return Err(TurboJpegError::InvalidInput(
            "JPEG input must not be empty".to_owned(),
        ));
    }
    c_ulong::try_from(encoded.len())
        .map_err(|_| TurboJpegError::InvalidInput("JPEG input length exceeds c_ulong".to_owned()))
}

struct CodecHandle<'api> {
    api: &'api TurboJpegApi,
    handle: *mut c_void,
}

impl Drop for CodecHandle<'_> {
    fn drop(&mut self) {
        // SAFETY: This handle came from `tjInitCompress` and is destroyed once.
        unsafe {
            (self.api.destroy)(self.handle);
        }
    }
}

pub(super) struct EncodedJpeg<'api> {
    api: &'api TurboJpegApi,
    _handle: CodecHandle<'api>,
    data: *mut u8,
    length: usize,
}

impl EncodedJpeg<'_> {
    pub(super) fn as_bytes(&self) -> &[u8] {
        // SAFETY: The allocation has `length` initialized bytes and remains
        // owned by this object for the returned borrow.
        unsafe { std::slice::from_raw_parts(self.data, self.length) }
    }

    pub(super) const fn len(&self) -> usize {
        self.length
    }
}

impl Drop for EncodedJpeg<'_> {
    fn drop(&mut self) {
        // SAFETY: TurboJPEG allocated this buffer and it is freed exactly once.
        unsafe {
            (self.api.free)(self.data);
        }
    }
}
