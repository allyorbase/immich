#![allow(unsafe_code)]

//! Audited unsafe boundary for libwebp's public encoder API.
//!
//! Safety model:
//! - the deployment supplies a trusted absolute shared-library path;
//! - every symbol signature and C layout below mirrors `webp/encode.h` for
//!   encoder ABI 0x020e and initialization rejects an incompatible ABI;
//! - RGB dimensions and byte length are validated before crossing FFI;
//! - `WebPPicture` and `WebPMemoryWriter` allocations have RAII owners;
//! - no native pointer escapes this module, and output is only borrowed while
//!   the matching memory writer and library handle remain alive.

use std::ffi::{c_float, c_int, c_void};
use std::mem::MaybeUninit;
use std::path::Path;

use libloading::Library;

use super::{Rgb8Layout, WebPError, WebPOptions};

const WEBP_ENCODER_ABI_VERSION: c_int = 0x020e;
const WEBP_PRESET_DEFAULT: c_int = 0;
const WEBP_METHOD: c_int = 6;

type WriterFunction = Option<unsafe extern "C" fn(*const u8, usize, *const WebPPicture) -> c_int>;
type ProgressHook = Option<unsafe extern "C" fn(c_int, *const WebPPicture) -> c_int>;

#[repr(C)]
struct WebPConfig {
    lossless: c_int,
    quality: c_float,
    method: c_int,
    image_hint: c_int,
    target_size: c_int,
    target_psnr: c_float,
    segments: c_int,
    sns_strength: c_int,
    filter_strength: c_int,
    filter_sharpness: c_int,
    filter_type: c_int,
    autofilter: c_int,
    alpha_compression: c_int,
    alpha_filtering: c_int,
    alpha_quality: c_int,
    pass: c_int,
    show_compressed: c_int,
    preprocessing: c_int,
    partitions: c_int,
    partition_limit: c_int,
    emulate_jpeg_size: c_int,
    thread_level: c_int,
    low_memory: c_int,
    near_lossless: c_int,
    exact: c_int,
    use_delta_palette: c_int,
    use_sharp_yuv: c_int,
    pad: [u32; 2],
}

#[repr(C)]
struct WebPPicture {
    use_argb: c_int,
    colorspace: c_int,
    width: c_int,
    height: c_int,
    y: *mut u8,
    u: *mut u8,
    v: *mut u8,
    y_stride: c_int,
    uv_stride: c_int,
    a: *mut u8,
    a_stride: c_int,
    pad1: [u32; 2],
    argb: *mut u32,
    argb_stride: c_int,
    pad2: [u32; 3],
    writer: WriterFunction,
    custom_ptr: *mut c_void,
    extra_info_type: c_int,
    extra_info: *mut u8,
    stats: *mut c_void,
    error_code: c_int,
    progress_hook: ProgressHook,
    user_data: *mut c_void,
    pad3: [u32; 3],
    pad4: *mut u8,
    pad5: *mut u8,
    pad6: [u32; 8],
    memory: *mut c_void,
    memory_argb: *mut c_void,
    pad7: [*mut c_void; 2],
}

#[repr(C)]
struct WebPMemoryWriter {
    memory: *mut u8,
    size: usize,
    max_size: usize,
    pad: [u32; 1],
}

type ConfigInit = unsafe extern "C" fn(*mut WebPConfig, c_int, c_float, c_int) -> c_int;
type ValidateConfig = unsafe extern "C" fn(*const WebPConfig) -> c_int;
type PictureInit = unsafe extern "C" fn(*mut WebPPicture, c_int) -> c_int;
type PictureImportRgb = unsafe extern "C" fn(*mut WebPPicture, *const u8, c_int) -> c_int;
type MemoryWriterInit = unsafe extern "C" fn(*mut WebPMemoryWriter);
type MemoryWriterClear = unsafe extern "C" fn(*mut WebPMemoryWriter);
type PictureFree = unsafe extern "C" fn(*mut WebPPicture);
type Encode = unsafe extern "C" fn(*const WebPConfig, *mut WebPPicture) -> c_int;

pub(super) struct WebPApi {
    _library: Library,
    config_init: ConfigInit,
    validate_config: ValidateConfig,
    picture_init: PictureInit,
    picture_import_rgb: PictureImportRgb,
    memory_writer_init: MemoryWriterInit,
    memory_writer_clear: MemoryWriterClear,
    memory_write: unsafe extern "C" fn(*const u8, usize, *const WebPPicture) -> c_int,
    picture_free: PictureFree,
    encode: Encode,
}

impl std::fmt::Debug for WebPApi {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("WebPApi").finish_non_exhaustive()
    }
}

impl WebPApi {
    pub(super) fn load(path: &Path) -> Result<Self, WebPError> {
        // SAFETY: The path is explicitly supplied by deployment config. The
        // handle remains stored in this object for every copied symbol's life.
        let library = unsafe { Library::new(path) }?;
        // SAFETY: Names and signatures are taken from libwebp's public
        // `webp/encode.h`; load fails when a required symbol is absent.
        let config_init = unsafe { *library.get::<ConfigInit>(b"WebPConfigInitInternal\0")? };
        let validate_config = unsafe { *library.get::<ValidateConfig>(b"WebPValidateConfig\0")? };
        let picture_init = unsafe { *library.get::<PictureInit>(b"WebPPictureInitInternal\0")? };
        let picture_import_rgb =
            unsafe { *library.get::<PictureImportRgb>(b"WebPPictureImportRGB\0")? };
        let memory_writer_init =
            unsafe { *library.get::<MemoryWriterInit>(b"WebPMemoryWriterInit\0")? };
        let memory_writer_clear =
            unsafe { *library.get::<MemoryWriterClear>(b"WebPMemoryWriterClear\0")? };
        let memory_write = unsafe {
            *library.get::<unsafe extern "C" fn(*const u8, usize, *const WebPPicture) -> c_int>(
                b"WebPMemoryWrite\0",
            )?
        };
        let picture_free = unsafe { *library.get::<PictureFree>(b"WebPPictureFree\0")? };
        let encode = unsafe { *library.get::<Encode>(b"WebPEncode\0")? };
        Ok(Self {
            _library: library,
            config_init,
            validate_config,
            picture_init,
            picture_import_rgb,
            memory_writer_init,
            memory_writer_clear,
            memory_write,
            picture_free,
            encode,
        })
    }

    pub(super) fn compress<'api>(
        &'api self,
        rgb: &[u8],
        layout: Rgb8Layout,
        options: WebPOptions,
    ) -> Result<EncodedWebP<'api>, WebPError> {
        let mut config = MaybeUninit::<WebPConfig>::uninit();
        // SAFETY: The destination is valid for a `WebPConfig`; the ABI-tagged
        // initializer fully initializes it on a nonzero return.
        let initialized = unsafe {
            (self.config_init)(
                config.as_mut_ptr(),
                WEBP_PRESET_DEFAULT,
                c_float::from(options.quality),
                WEBP_ENCODER_ABI_VERSION,
            )
        };
        if initialized == 0 {
            return Err(WebPError::Codec(
                "libwebp encoder ABI is incompatible with 0x020e".to_owned(),
            ));
        }
        // SAFETY: A nonzero initializer return guarantees full initialization.
        let mut config = unsafe { config.assume_init() };
        config.lossless = 0;
        config.quality = c_float::from(options.quality);
        config.method = WEBP_METHOD;
        // SAFETY: `config` was initialized by the same loaded ABI and remains
        // alive for the duration of validation.
        if unsafe { (self.validate_config)(&config) } == 0 {
            return Err(WebPError::Codec(
                "libwebp rejected the lossy method-6 configuration".to_owned(),
            ));
        }

        let mut raw_picture = MaybeUninit::<WebPPicture>::uninit();
        // SAFETY: The destination is valid for a `WebPPicture`; the ABI-tagged
        // initializer fully initializes it on a nonzero return.
        if unsafe { (self.picture_init)(raw_picture.as_mut_ptr(), WEBP_ENCODER_ABI_VERSION) } == 0 {
            return Err(WebPError::Codec(
                "libwebp picture ABI is incompatible with 0x020e".to_owned(),
            ));
        }
        // SAFETY: A nonzero initializer return guarantees full initialization.
        let mut picture = Picture {
            api: self,
            raw: unsafe { raw_picture.assume_init() },
        };
        picture.raw.width = layout.width;
        picture.raw.height = layout.height;

        // SAFETY: The safe caller checked `rgb` for exactly `stride * height`
        // bytes, and the initialized picture carries matching dimensions.
        if unsafe { (self.picture_import_rgb)(&mut picture.raw, rgb.as_ptr(), layout.stride) } == 0
        {
            return Err(WebPError::Codec(encoding_error(
                picture.raw.error_code,
                "cannot import RGB8 pixels",
            )));
        }

        let mut raw_writer = MaybeUninit::<WebPMemoryWriter>::uninit();
        // SAFETY: libwebp's initializer accepts valid uninitialized storage and
        // initializes every field. It has no failure mode in the public API.
        unsafe { (self.memory_writer_init)(raw_writer.as_mut_ptr()) };
        let mut writer = MemoryWriter {
            api: self,
            // SAFETY: `WebPMemoryWriterInit` fully initializes this structure.
            raw: unsafe { raw_writer.assume_init() },
        };
        picture.raw.writer = Some(self.memory_write);
        picture.raw.custom_ptr = (&mut writer.raw as *mut WebPMemoryWriter).cast::<c_void>();

        // SAFETY: Config, picture, imported planes, callback, and callback
        // context all remain valid until this synchronous call returns.
        if unsafe { (self.encode)(&config, &mut picture.raw) } == 0 {
            return Err(WebPError::Codec(encoding_error(
                picture.raw.error_code,
                "encoder returned failure",
            )));
        }
        if writer.raw.memory.is_null() || writer.raw.size == 0 {
            return Err(WebPError::Codec(
                "encoder returned an empty output buffer".to_owned(),
            ));
        }
        if writer.raw.size > writer.raw.max_size {
            return Err(WebPError::Codec(
                "encoder returned an invalid output buffer length".to_owned(),
            ));
        }
        // The synchronous encoder is finished. Clear the now-unused callback
        // context before the writer owner is moved into the return value.
        picture.raw.writer = None;
        picture.raw.custom_ptr = std::ptr::null_mut();
        Ok(EncodedWebP { writer })
    }
}

fn encoding_error(code: c_int, context: &str) -> String {
    let message = match code {
        0 => "no detailed encoder error",
        1 => "out of memory",
        2 => "bitstream output allocation failed",
        3 => "null parameter",
        4 => "invalid configuration",
        5 => "bad image dimensions",
        6 => "partition 0 overflow",
        7 => "partition overflow",
        8 => "writer callback failed",
        9 => "encoded file exceeds 4 GiB",
        10 => "user abort",
        _ => "unknown encoder error",
    };
    format!("{context}: {message} (code {code})")
}

struct Picture<'api> {
    api: &'api WebPApi,
    raw: WebPPicture,
}

impl Drop for Picture<'_> {
    fn drop(&mut self) {
        // SAFETY: The picture was initialized by `WebPPictureInitInternal` and
        // is cleared exactly once, including on every early-return path.
        unsafe { (self.api.picture_free)(&mut self.raw) };
    }
}

struct MemoryWriter<'api> {
    api: &'api WebPApi,
    raw: WebPMemoryWriter,
}

impl Drop for MemoryWriter<'_> {
    fn drop(&mut self) {
        // SAFETY: The writer was initialized by `WebPMemoryWriterInit`; clear
        // releases its allocation once and accepts an empty writer.
        unsafe { (self.api.memory_writer_clear)(&mut self.raw) };
    }
}

pub(super) struct EncodedWebP<'api> {
    writer: MemoryWriter<'api>,
}

impl EncodedWebP<'_> {
    pub(super) fn as_bytes(&self) -> &[u8] {
        // SAFETY: Successful encoding yielded a non-null allocation with at
        // least `size` initialized bytes, retained by `self.writer`.
        unsafe { std::slice::from_raw_parts(self.writer.raw.memory, self.writer.raw.size) }
    }

    pub(super) const fn len(&self) -> usize {
        self.writer.raw.size
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::mem::{align_of, size_of};

    #[test]
    fn public_abi_layouts_match_64_bit_encode_header() {
        if cfg!(target_pointer_width = "64") {
            assert_eq!(size_of::<WebPConfig>(), 116);
            assert_eq!(align_of::<WebPConfig>(), 4);
            assert_eq!(size_of::<WebPMemoryWriter>(), 32);
            assert_eq!(align_of::<WebPMemoryWriter>(), 8);
            assert_eq!(size_of::<WebPPicture>(), 256);
            assert_eq!(align_of::<WebPPicture>(), 8);
        }
    }
}
