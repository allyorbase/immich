//! The only unsafe boundary in the native renderer.
//!
//! Safety model:
//! - the loaded library is pinned by architecture-specific SHA-256 and an
//!   exact LibRaw 0.21.2 runtime version check before contexts are created;
//! - all C layouts and offsets below are asserted against the public 0.21.2
//!   ABI in tests;
//! - every non-null LibRaw context and processed image has an RAII owner;
//! - C memory is validated and copied into an owned Rust `Vec<u16>` before
//!   either owner is released;
//! - no raw C pointer escapes this module.

#![allow(unsafe_code)]

use std::ffi::{CStr, CString};
use std::mem::size_of;
use std::os::raw::{c_char, c_int, c_uint, c_void};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::ptr::{self, NonNull};

use libloading::Library;

use super::geometry::{GeometryPlan, GeometrySource, XtransTable};
use super::{IdentifiedCamera, RawDecodeError};

const LIBRAW_DATA_OUTPUT_PARAMS_OFFSET: usize = 0x13a0;
const LIBRAW_DATA_COLOR_CBLACK_OFFSET: usize = 0x21_508;
const LIBRAW_DATA_COLOR_BLACK_OFFSET: usize = 0x25_528;
const LIBRAW_BITMAP_IMAGE: c_int = 2;

#[repr(C)]
#[derive(Clone, Copy)]
struct RawInsetCrop {
    left: u16,
    top: u16,
    width: u16,
    height: u16,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct ImageSizes {
    raw_height: u16,
    raw_width: u16,
    height: u16,
    width: u16,
    top_margin: u16,
    left_margin: u16,
    image_height: u16,
    image_width: u16,
    raw_pitch: c_uint,
    pixel_aspect: f64,
    flip: c_int,
    mask: [[c_int; 4]; 8],
    raw_aspect: u16,
    raw_inset_crops: [RawInsetCrop; 2],
}

#[repr(C)]
struct ImageParameters {
    guard: [c_char; 4],
    make: [c_char; 64],
    model: [c_char; 64],
    software: [c_char; 64],
    normalized_make: [c_char; 64],
    normalized_model: [c_char; 64],
    maker_index: c_uint,
    raw_count: c_uint,
    dng_version: c_uint,
    is_foveon: c_uint,
    colors: c_int,
    filters: c_uint,
    xtrans: XtransTable,
    xtrans_absolute: XtransTable,
    color_description: [c_char; 5],
    xmp_length: c_uint,
    xmp_data: *mut c_void,
}

#[repr(C)]
struct DataPrefix {
    image: *mut c_void,
    sizes: ImageSizes,
    image_parameters: ImageParameters,
}

#[repr(C)]
struct ProcessedImageHeader {
    image_type: c_int,
    height: u16,
    width: u16,
    colors: u16,
    bits: u16,
    data_size: c_uint,
    data: [u8; 1],
}

#[repr(C)]
struct OutputParametersPrefix {
    greybox: [c_uint; 4],
    cropbox: [c_uint; 4],
    aberration: [f64; 4],
    gamma: [f64; 6],
    user_multipliers: [f32; 4],
    brightness: f32,
    threshold: f32,
    half_size: c_int,
    four_color_rgb: c_int,
    highlight: c_int,
    use_auto_white_balance: c_int,
    use_camera_white_balance: c_int,
    use_camera_matrix: c_int,
    output_color: c_int,
    output_profile: *mut c_char,
    camera_profile: *mut c_char,
    bad_pixels: *mut c_char,
    dark_frame: *mut c_char,
    output_bits: c_int,
    output_tiff: c_int,
    output_flags: c_int,
    user_flip: c_int,
    user_quality: c_int,
    user_black: c_int,
    user_channel_black: [c_int; 4],
    user_saturation: c_int,
}

type Init = unsafe extern "C" fn(c_uint) -> *mut DataPrefix;
type OpenFile = unsafe extern "C" fn(*mut DataPrefix, *const c_char) -> c_int;
type ContextOperation = unsafe extern "C" fn(*mut DataPrefix) -> c_int;
type MakeMemoryImage =
    unsafe extern "C" fn(*mut DataPrefix, *mut c_int) -> *mut ProcessedImageHeader;
type GetCameraMultiplier = unsafe extern "C" fn(*mut DataPrefix, c_int) -> f32;
type GetPreMultiplier = unsafe extern "C" fn(*mut DataPrefix, c_int) -> f32;
type GetRgbCamera = unsafe extern "C" fn(*mut DataPrefix, c_int, c_int) -> f32;
type GetColorMaximum = unsafe extern "C" fn(*mut DataPrefix) -> c_int;
type ErrorString = unsafe extern "C" fn(c_int) -> *const c_char;
type Version = unsafe extern "C" fn() -> *const c_char;
type SetUserMultiplier = unsafe extern "C" fn(*mut DataPrefix, c_int, f32);
type SetInteger = unsafe extern "C" fn(*mut DataPrefix, c_int);
type SetGamma = unsafe extern "C" fn(*mut DataPrefix, c_int, f32);
type SetFloat = unsafe extern "C" fn(*mut DataPrefix, f32);
type Close = unsafe extern "C" fn(*mut DataPrefix);
type ClearMemory = unsafe extern "C" fn(*mut ProcessedImageHeader);

pub(crate) struct Api {
    _dependencies: Vec<Library>,
    _library: Library,
    init: Init,
    open_file: OpenFile,
    unpack: ContextOperation,
    process: ContextOperation,
    make_memory_image: MakeMemoryImage,
    get_camera_multiplier: GetCameraMultiplier,
    get_pre_multiplier: GetPreMultiplier,
    get_rgb_camera: GetRgbCamera,
    get_color_maximum: GetColorMaximum,
    error_string: ErrorString,
    version: Version,
    set_user_multiplier: SetUserMultiplier,
    set_output_color: SetInteger,
    set_output_bits: SetInteger,
    set_gamma: SetGamma,
    set_no_auto_bright: SetInteger,
    set_adjust_maximum_threshold: SetFloat,
    set_highlight: SetInteger,
    close: Close,
    clear_memory: ClearMemory,
}

impl Api {
    pub(crate) fn load(
        library_path: &Path,
        dependency_paths: &[PathBuf],
    ) -> Result<Self, RawDecodeError> {
        validate_platform()?;
        // SAFETY: paths are selected from the already-installed, hash-gated
        // rawpy wheel. Handles are retained for at least as long as all copied
        // symbols and every context created from them.
        unsafe {
            let dependencies = dependency_paths
                .iter()
                .map(|path| {
                    Library::new(path).map_err(|error| {
                        RawDecodeError::Installation(format!(
                            "cannot load dependency {}: {error}",
                            path.display()
                        ))
                    })
                })
                .collect::<Result<Vec<_>, _>>()?;
            let library = Library::new(library_path).map_err(|error| {
                RawDecodeError::Installation(format!(
                    "cannot load {}: {error}",
                    library_path.display()
                ))
            })?;
            Ok(Self {
                init: load_symbol(&library, b"libraw_init\0")?,
                open_file: load_symbol(&library, b"libraw_open_file\0")?,
                unpack: load_symbol(&library, b"libraw_unpack\0")?,
                process: load_symbol(&library, b"libraw_dcraw_process\0")?,
                make_memory_image: load_symbol(&library, b"libraw_dcraw_make_mem_image\0")?,
                get_camera_multiplier: load_symbol(&library, b"libraw_get_cam_mul\0")?,
                get_pre_multiplier: load_symbol(&library, b"libraw_get_pre_mul\0")?,
                get_rgb_camera: load_symbol(&library, b"libraw_get_rgb_cam\0")?,
                get_color_maximum: load_symbol(&library, b"libraw_get_color_maximum\0")?,
                error_string: load_symbol(&library, b"libraw_strerror\0")?,
                version: load_symbol(&library, b"libraw_version\0")?,
                set_user_multiplier: load_symbol(&library, b"libraw_set_user_mul\0")?,
                set_output_color: load_symbol(&library, b"libraw_set_output_color\0")?,
                set_output_bits: load_symbol(&library, b"libraw_set_output_bps\0")?,
                set_gamma: load_symbol(&library, b"libraw_set_gamma\0")?,
                set_no_auto_bright: load_symbol(&library, b"libraw_set_no_auto_bright\0")?,
                set_adjust_maximum_threshold: load_symbol(
                    &library,
                    b"libraw_set_adjust_maximum_thr\0",
                )?,
                set_highlight: load_symbol(&library, b"libraw_set_highlight\0")?,
                close: load_symbol(&library, b"libraw_close\0")?,
                clear_memory: load_symbol(&library, b"libraw_dcraw_clear_mem\0")?,
                _dependencies: dependencies,
                _library: library,
            })
        }
    }

    pub(crate) fn version_text(&self) -> Result<String, RawDecodeError> {
        // SAFETY: version has no arguments and returns a static C string for
        // the lifetime of the retained library handle.
        let pointer = unsafe { (self.version)() };
        if pointer.is_null() {
            return Err(RawDecodeError::Null("LibRaw version string"));
        }
        // SAFETY: non-null return from the pinned LibRaw version function is
        // NUL terminated by its public contract.
        Ok(unsafe { CStr::from_ptr(pointer) }
            .to_string_lossy()
            .into_owned())
    }

    pub(crate) fn context(&self) -> Result<Context<'_>, RawDecodeError> {
        // SAFETY: the pinned function signature matches LibRaw 0.21.2.
        let pointer = unsafe { (self.init)(0) };
        let pointer = NonNull::new(pointer).ok_or(RawDecodeError::Null("decoder context"))?;
        Ok(Context { api: self, pointer })
    }

    fn check(&self, stage: &'static str, code: c_int) -> Result<(), RawDecodeError> {
        if code == 0 {
            return Ok(());
        }
        // SAFETY: the pinned error function accepts every LibRaw error code.
        let pointer = unsafe { (self.error_string)(code) };
        let message = if pointer.is_null() {
            "unknown LibRaw error".to_owned()
        } else {
            // SAFETY: LibRaw returns a static NUL-terminated error string.
            unsafe { CStr::from_ptr(pointer) }
                .to_string_lossy()
                .into_owned()
        };
        Err(RawDecodeError::LibRaw {
            stage,
            code,
            message,
        })
    }
}

pub(crate) struct Context<'api> {
    api: &'api Api,
    pointer: NonNull<DataPrefix>,
}

impl Context<'_> {
    pub(crate) fn open(&mut self, path: &Path) -> Result<(), RawDecodeError> {
        let path = CString::new(path.as_os_str().as_bytes()).map_err(|_| {
            RawDecodeError::Installation("RAW path contains an interior NUL byte".to_owned())
        })?;
        // SAFETY: context is live and path is a NUL-terminated byte string.
        let code = unsafe { (self.api.open_file)(self.pointer.as_ptr(), path.as_ptr()) };
        self.api.check("open", code)
    }

    pub(crate) fn geometry_source(&self) -> GeometrySource {
        // SAFETY: the live, opened context starts with the asserted public
        // DataPrefix layout; copying scalar/array fields creates no aliases.
        let data = unsafe { self.pointer.as_ref() };
        GeometrySource {
            full_mosaic_size: [
                u32::from(data.sizes.raw_width),
                u32::from(data.sizes.raw_height),
            ],
            visible_origin: [
                u32::from(data.sizes.left_margin),
                u32::from(data.sizes.top_margin),
            ],
            visible_size: [u32::from(data.sizes.width), u32::from(data.sizes.height)],
            filters: data.image_parameters.filters,
            colors: data.image_parameters.colors,
            xtrans: data.image_parameters.xtrans,
            xtrans_absolute: data.image_parameters.xtrans_absolute,
        }
    }

    pub(crate) fn identified_camera(&self) -> IdentifiedCamera {
        // SAFETY: same asserted live DataPrefix as geometry_source.
        let parameters = unsafe { &self.pointer.as_ref().image_parameters };
        IdentifiedCamera {
            make: fixed_c_string(&parameters.make),
            model: fixed_c_string(&parameters.model),
            normalized_model: fixed_c_string(&parameters.normalized_model),
        }
    }

    pub(crate) fn flip(&self) -> c_int {
        // SAFETY: reading a scalar field from the live public prefix.
        unsafe { self.pointer.as_ref().sizes.flip }
    }

    pub(crate) fn apply_geometry(&mut self, plan: &GeometryPlan) -> Result<(), RawDecodeError> {
        let left = u16::try_from(plan.target_origin[0])
            .map_err(|_| RawDecodeError::Raf("active left exceeds u16".to_owned()))?;
        let top = u16::try_from(plan.target_origin[1])
            .map_err(|_| RawDecodeError::Raf("active top exceeds u16".to_owned()))?;
        let width = u16::try_from(plan.target_size[0])
            .map_err(|_| RawDecodeError::Raf("active width exceeds u16".to_owned()))?;
        let height = u16::try_from(plan.target_size[1])
            .map_err(|_| RawDecodeError::Raf("active height exceeds u16".to_owned()))?;
        // SAFETY: this is the sole intentional LibRaw geometry mutation. It
        // occurs after identification/open and before unpack, exactly as the
        // public 0.21.2 Python boundary. Values were bounds checked by plan.
        let data = unsafe { self.pointer.as_mut() };
        data.sizes.left_margin = left;
        data.sizes.top_margin = top;
        data.sizes.width = width;
        data.sizes.height = height;
        data.sizes.image_width = width;
        data.sizes.image_height = height;
        data.image_parameters.xtrans = plan.shifted_xtrans;
        data.image_parameters.xtrans_absolute = plan.shifted_xtrans_absolute;
        Ok(())
    }

    pub(crate) fn set_half_size(&mut self, enabled: bool) {
        self.output_parameters().half_size = i32::from(enabled);
    }

    pub(crate) fn set_user_saturation(&mut self, value: c_int) {
        self.output_parameters().user_saturation = value;
    }

    pub(crate) fn camera_multipliers(&self) -> [f32; 4] {
        std::array::from_fn(|index| {
            // SAFETY: context is live and the public getter clamps its index.
            unsafe { (self.api.get_camera_multiplier)(self.pointer.as_ptr(), index as c_int) }
        })
    }

    pub(crate) fn pre_multipliers(&self) -> [f32; 4] {
        std::array::from_fn(|index| {
            // SAFETY: context is live and the public getter clamps its index.
            unsafe { (self.api.get_pre_multiplier)(self.pointer.as_ptr(), index as c_int) }
        })
    }

    pub(crate) fn rgb_camera_matrix(&self) -> [[f32; 4]; 3] {
        std::array::from_fn(|row| {
            std::array::from_fn(|column| {
                // SAFETY: context is live. The pinned public getter clamps
                // both indices and copies one scalar from LibRaw color data.
                unsafe {
                    (self.api.get_rgb_camera)(self.pointer.as_ptr(), row as c_int, column as c_int)
                }
            })
        })
    }

    pub(crate) fn color_levels(&self) -> Result<([u32; 4], u32), RawDecodeError> {
        // SAFETY: the absolute offsets are part of the hash/version-gated
        // public libraw_data_t/libraw_colordata_t 0.21.2 ABI. Only bounded
        // scalar reads occur; no references to C memory escape.
        unsafe {
            let base = self.pointer.as_ptr().cast::<u8>();
            let channel_black = base.add(LIBRAW_DATA_COLOR_CBLACK_OFFSET).cast::<u32>();
            let rows = ptr::read(channel_black.add(4));
            let columns = ptr::read(channel_black.add(5));
            if rows != 6 || columns != 6 {
                return Err(RawDecodeError::Unsupported(format!(
                    "Fuji headroom decode requires a 6x6 black-level map, got {rows}x{columns}"
                )));
            }
            let first = ptr::read(channel_black.add(6));
            for index in 1..36 {
                if ptr::read(channel_black.add(6 + index)) != first {
                    return Err(RawDecodeError::Unsupported(
                        "Fuji headroom decode requires one shared black level".to_owned(),
                    ));
                }
            }
            let global_black = ptr::read(base.add(LIBRAW_DATA_COLOR_BLACK_OFFSET).cast::<u32>());
            let black = global_black.checked_add(first).ok_or_else(|| {
                RawDecodeError::Unsupported("LibRaw black level overflows u32".to_owned())
            })?;
            let maximum = (self.api.get_color_maximum)(self.pointer.as_ptr());
            let maximum = u32::try_from(maximum).map_err(|_| {
                RawDecodeError::Unsupported(format!(
                    "LibRaw returned invalid color maximum {maximum}"
                ))
            })?;
            Ok(([black; 4], maximum))
        }
    }

    pub(crate) fn configure_color(&mut self, multipliers: [f32; 4]) {
        for (index, multiplier) in multipliers.into_iter().enumerate() {
            // SAFETY: context is live; index is restricted to the four public
            // user multiplier slots and values were validated by the caller.
            unsafe {
                (self.api.set_user_multiplier)(self.pointer.as_ptr(), index as c_int, multiplier);
            }
        }
        // SAFETY: signatures are pinned and the context remains live.
        unsafe {
            (self.api.set_output_color)(self.pointer.as_ptr(), 4);
            (self.api.set_output_bits)(self.pointer.as_ptr(), 16);
            (self.api.set_gamma)(self.pointer.as_ptr(), 0, 1.0);
            (self.api.set_gamma)(self.pointer.as_ptr(), 1, 1.0);
            (self.api.set_no_auto_bright)(self.pointer.as_ptr(), 1);
            (self.api.set_adjust_maximum_threshold)(self.pointer.as_ptr(), 0.0);
            (self.api.set_highlight)(self.pointer.as_ptr(), 0);
        }
    }

    pub(crate) fn configure_camera_color(&mut self, multipliers: [f32; 4]) {
        for (index, multiplier) in multipliers.into_iter().enumerate() {
            // SAFETY: the context is live and all four public user multiplier
            // slots receive finite values validated by the caller.
            unsafe {
                (self.api.set_user_multiplier)(self.pointer.as_ptr(), index as c_int, multiplier);
            }
        }
        // `output_color=0` is LibRaw's documented raw-camera-color output. It
        // keeps the same scale/demosaic/memory-output path as normal decoding
        // while skipping only convert_to_rgb's camera-to-output transform.
        // SAFETY: signatures are pinned and the context remains live.
        unsafe {
            (self.api.set_output_color)(self.pointer.as_ptr(), 0);
            (self.api.set_output_bits)(self.pointer.as_ptr(), 16);
            (self.api.set_gamma)(self.pointer.as_ptr(), 0, 1.0);
            (self.api.set_gamma)(self.pointer.as_ptr(), 1, 1.0);
            (self.api.set_no_auto_bright)(self.pointer.as_ptr(), 1);
            (self.api.set_adjust_maximum_threshold)(self.pointer.as_ptr(), 0.0);
            (self.api.set_highlight)(self.pointer.as_ptr(), 0);
        }
    }

    pub(crate) fn process(&mut self) -> Result<ProcessedImage<'_>, RawDecodeError> {
        // SAFETY: context is configured and live; calls are made once in the
        // required LibRaw order.
        let unpack = unsafe { (self.api.unpack)(self.pointer.as_ptr()) };
        self.api.check("unpack", unpack)?;
        // SAFETY: successful unpack transitions the same context to process.
        let process = unsafe { (self.api.process)(self.pointer.as_ptr()) };
        self.api.check("process", process)?;
        let mut error = 0;
        // SAFETY: public memory-output API writes one error integer and returns
        // an independently releasable processed allocation.
        let pointer = unsafe { (self.api.make_memory_image)(self.pointer.as_ptr(), &mut error) };
        if error != 0 {
            // LibRaw normally returns null on error, but release a defensive
            // non-null allocation before propagating the error. This keeps the
            // ownership rule valid even on an unusual partial-success path.
            if let Some(allocation) = NonNull::new(pointer) {
                // SAFETY: a non-null return is owned by the caller regardless
                // of the accompanying status and uses the public clear API.
                unsafe { (self.api.clear_memory)(allocation.as_ptr()) };
            }
            return match self.api.check("memory output", error) {
                Err(failure) => Err(failure),
                Ok(()) => unreachable!("a nonzero LibRaw status cannot pass Api::check"),
            };
        }
        let pointer = NonNull::new(pointer).ok_or(RawDecodeError::Null("processed image"))?;
        Ok(ProcessedImage {
            api: self.api,
            pointer,
        })
    }

    fn output_parameters(&mut self) -> &mut OutputParametersPrefix {
        // SAFETY: offset and prefix layout are asserted for the pinned ABI;
        // the mutable borrow of Context serializes parameter writes.
        unsafe {
            &mut *self
                .pointer
                .as_ptr()
                .cast::<u8>()
                .add(LIBRAW_DATA_OUTPUT_PARAMS_OFFSET)
                .cast::<OutputParametersPrefix>()
        }
    }
}

impl Drop for Context<'_> {
    fn drop(&mut self) {
        // SAFETY: Context uniquely owns this non-null LibRaw allocation and
        // Drop runs exactly once, including on every early error path.
        unsafe { (self.api.close)(self.pointer.as_ptr()) };
    }
}

pub(crate) struct ProcessedImage<'api> {
    api: &'api Api,
    pointer: NonNull<ProcessedImageHeader>,
}

impl ProcessedImage<'_> {
    pub(crate) fn dimensions(&self) -> Result<[u32; 2], RawDecodeError> {
        let header = self.header();
        if header.image_type != LIBRAW_BITMAP_IMAGE || header.colors != 3 || header.bits != 16 {
            return Err(RawDecodeError::Unsupported(format!(
                "unexpected output header: type={}, colors={}, bits={}",
                header.image_type, header.colors, header.bits
            )));
        }
        Ok([u32::from(header.width), u32::from(header.height)])
    }

    pub(crate) fn copy_pixels(&self) -> Result<Vec<u16>, RawDecodeError> {
        let [width, height] = self.dimensions()?;
        let sample_count = usize::try_from(width)
            .ok()
            .and_then(|value| value.checked_mul(height as usize))
            .and_then(|value| value.checked_mul(3))
            .ok_or(RawDecodeError::ImageTooLarge)?;
        let byte_count = sample_count
            .checked_mul(size_of::<u16>())
            .ok_or(RawDecodeError::ImageTooLarge)?;
        if self.header().data_size as usize != byte_count {
            return Err(RawDecodeError::Unsupported(
                "LibRaw output length does not match its dimensions".to_owned(),
            ));
        }
        let mut output = vec![0u16; sample_count];
        // SAFETY: the validated header promises byte_count initialized bytes
        // immediately after its 16-byte prefix. Output owns equal-sized,
        // properly aligned storage. Regions cannot overlap.
        unsafe {
            let source = self.pointer.as_ptr().cast::<u8>().add(16);
            ptr::copy_nonoverlapping(source, output.as_mut_ptr().cast::<u8>(), byte_count);
        }
        Ok(output)
    }

    fn header(&self) -> &ProcessedImageHeader {
        // SAFETY: ProcessedImage owns a live non-null allocation until Drop.
        unsafe { self.pointer.as_ref() }
    }
}

impl Drop for ProcessedImage<'_> {
    fn drop(&mut self) {
        // SAFETY: this owner releases the processed allocation exactly once.
        unsafe { (self.api.clear_memory)(self.pointer.as_ptr()) };
    }
}

unsafe fn load_symbol<T: Copy>(library: &Library, name: &[u8]) -> Result<T, RawDecodeError> {
    // SAFETY: the caller provides the exact public symbol type for the
    // hash/version-pinned LibRaw 0.21.2 C API.
    unsafe {
        library
            .get::<T>(name)
            .map(|symbol| *symbol)
            .map_err(|error| {
                RawDecodeError::Installation(format!(
                    "missing symbol {}: {error}",
                    String::from_utf8_lossy(name).trim_end_matches('\0')
                ))
            })
    }
}

fn fixed_c_string<const SIZE: usize>(value: &[c_char; SIZE]) -> String {
    let length = value.iter().position(|byte| *byte == 0).unwrap_or(SIZE);
    let bytes: Vec<_> = value[..length].iter().map(|byte| *byte as u8).collect();
    String::from_utf8_lossy(&bytes).into_owned()
}

fn validate_platform() -> Result<(), RawDecodeError> {
    if !cfg!(target_os = "linux")
        || !cfg!(target_pointer_width = "64")
        || !cfg!(target_endian = "little")
    {
        return Err(RawDecodeError::Unsupported(
            "LibRaw boundary supports only little-endian 64-bit Linux".to_owned(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::mem::{align_of, MaybeUninit};

    use super::*;

    macro_rules! offset_of {
        ($type:ty, $field:ident) => {{
            let uninitialized = MaybeUninit::<$type>::uninit();
            let base = uninitialized.as_ptr();
            // SAFETY: addr_of does not dereference/read uninitialized memory;
            // it only forms the field address used for an offset calculation.
            let field = unsafe { ptr::addr_of!((*base).$field) };
            field as usize - base as usize
        }};
    }

    #[test]
    fn public_prefix_layout_matches_libraw_0212() {
        assert_eq!(size_of::<ImageSizes>(), 184);
        assert_eq!(align_of::<ImageSizes>(), 8);
        assert_eq!(offset_of!(DataPrefix, sizes), 8);
        assert_eq!(offset_of!(DataPrefix, image_parameters), 192);
        assert_eq!(size_of::<ImageParameters>(), 440);
        assert_eq!(offset_of!(ProcessedImageHeader, data), 16);
        assert_eq!(offset_of!(OutputParametersPrefix, half_size), 136);
        assert_eq!(offset_of!(OutputParametersPrefix, user_saturation), 240);
        assert_eq!(LIBRAW_DATA_OUTPUT_PARAMS_OFFSET + 136, 0x1428);
        assert_eq!(LIBRAW_DATA_OUTPUT_PARAMS_OFFSET + 240, 0x1490);
        assert_eq!(LIBRAW_DATA_COLOR_CBLACK_OFFSET, 0x21_508);
        assert_eq!(LIBRAW_DATA_COLOR_BLACK_OFFSET, 0x25_528);
    }
}
