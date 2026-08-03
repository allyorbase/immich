//! Streaming, bounds-checked Fujifilm RAF metadata parsing.
//!
//! The parser reads the fixed RAF header and the compact metadata directory;
//! it never loads the embedded JPEG or compressed sensor payload into memory.

mod mraw;

#[cfg(test)]
mod tests;

use std::fmt;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;

pub use mraw::{
    parse_raf_multi_raw, parse_raf_multi_raw_from, CopyRange, CopyRangeKind, MaterializationPlan,
    MultiRawContainer, MultiRawFrame, MultiRawFrameFingerprint,
};

pub const RAF_SIGNATURE: &[u8; 16] = b"FUJIFILMCCD-RAW ";
pub const RAF_HEADER_SIZE: u64 = 108;
pub const MAX_RAF_METADATA_BYTES: u64 = 16 * 1024 * 1024;

pub const TAG_RAW_IMAGE_FULL_SIZE: u16 = 0x0100;
pub const TAG_RAW_IMAGE_CROP_TOP_LEFT: u16 = 0x0110;
pub const TAG_RAW_IMAGE_CROPPED_SIZE: u16 = 0x0111;
pub const TAG_RAW_IMAGE_CROP_SIZE_ADOBE_XT5: u16 = 0x0112;
pub const TAG_RAW_IMAGE_ALTERNATE_SIZE: u16 = 0x0113;
pub const TAG_RAW_IMAGE_ASPECT_RATIO: u16 = 0x0115;
pub const TAG_RAW_ZOOM_ACTIVE: u16 = 0x0117;
pub const TAG_RAW_ZOOM_TOP_LEFT: u16 = 0x0118;
pub const TAG_RAW_ZOOM_SIZE: u16 = 0x0119;
pub const TAG_SENSOR_LEVEL_PAYLOAD: u16 = 0x0130;
pub const TAG_WHITE_BALANCE_PAYLOAD: u16 = 0x0131;
pub const TAG_RAW_BIT_DEPTH: u16 = 0x0141;
pub const TAG_RAW_EXPOSURE_BIAS: u16 = 0x9650;
pub const TAG_RAW_EXPOSURE_AUXILIARY: u16 = 0x9651;
pub const TAG_RAW_PARAMETERS_PAYLOAD: u16 = 0xc000;
pub const TAG_CAMERA_INFO_PAYLOAD: u16 = 0xca00;

pub const FUJI_XT5_DR100_RAW_EXPOSURE_BIAS_EV: f64 = -0.72;
pub const CAMERA_RAW_FUJI_EXPOSURE_CONSTANT_EV: f64 = -0.5;

#[derive(Debug)]
pub enum RafError {
    Io(io::Error),
    Format(String),
}

impl RafError {
    pub(crate) fn format(message: impl Into<String>) -> Self {
        Self::Format(message.into())
    }
}

impl fmt::Display for RafError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(formatter, "RAF I/O error: {error}"),
            Self::Format(message) => formatter.write_str(message),
        }
    }
}

impl std::error::Error for RafError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::Format(_) => None,
        }
    }
}

impl From<io::Error> for RafError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

pub type RafResult<T> = Result<T, RafError>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Region {
    pub offset: u64,
    pub length: u64,
}

impl Region {
    pub fn end(self) -> RafResult<u64> {
        self.offset
            .checked_add(self.length)
            .ok_or_else(|| RafError::format("RAF region end overflows"))
    }

    pub const fn is_empty(self) -> bool {
        self.length == 0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ImageSize {
    pub width: u32,
    pub height: u32,
}

impl ImageSize {
    const fn new(width: u16, height: u16) -> Self {
        Self {
            width: width as u32,
            height: height as u32,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ActiveOrigin {
    pub left: u32,
    pub top: u32,
}

impl ActiveOrigin {
    const fn new(left: u16, top: u16) -> Self {
        Self {
            left: left as u32,
            top: top as u32,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecodeGeometryOrientation {
    MetadataNative,
    Rotated90Or270,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CropBorders {
    pub left: u32,
    pub top: u32,
    pub right: u32,
    pub bottom: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ActiveCropPlan {
    pub orientation: DecodeGeometryOrientation,
    pub source_size: ImageSize,
    pub target_size: ImageSize,
    pub borders: CropBorders,
}

impl ActiveCropPlan {
    pub const fn is_identity(self) -> bool {
        self.borders.left == 0
            && self.borders.top == 0
            && self.borders.right == 0
            && self.borders.bottom == 0
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RafTag {
    pub tag: u16,
    pub data: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RafMetadata {
    /// Length of this RAF block, not necessarily the complete M-RAW file.
    pub file_size: u64,
    pub format_version: String,
    pub camera_id: String,
    pub camera_model: String,
    pub directory_version: String,
    pub jpeg: Region,
    pub metadata: Region,
    pub raw: Region,
    pub entries: Vec<RafTag>,
    pub raw_image_full_size: Option<ImageSize>,
    pub raw_image_crop_top_left: Option<ActiveOrigin>,
    pub raw_image_size_tag_0x0111: Option<ImageSize>,
    pub raw_image_size_tag_0x0112: Option<ImageSize>,
    pub raw_image_size_tag_0x0113: Option<ImageSize>,
    pub raw_image_aspect_ratio: Option<ImageSize>,
    pub raw_zoom_active: Option<bool>,
    pub raw_zoom_top_left: Option<ActiveOrigin>,
    pub raw_zoom_size: Option<ImageSize>,
    pub raw_bit_depth: Option<u16>,
    pub raw_exposure_bias_ev: Option<f64>,
    pub raw_exposure_auxiliary_ev: Option<f64>,
}

impl RafMetadata {
    pub fn tag_data(&self, tag: u16) -> Option<&[u8]> {
        self.entries
            .iter()
            .find(|entry| entry.tag == tag)
            .map(|entry| entry.data.as_slice())
    }

    pub fn raw_image_cropped_size(&self) -> Option<ImageSize> {
        self.raw_image_size_tag_0x0112
            .or(self.raw_image_size_tag_0x0111)
    }

    pub fn cropped_size_source_tag(&self) -> Option<u16> {
        if self.raw_image_size_tag_0x0112.is_some() {
            Some(TAG_RAW_IMAGE_CROP_SIZE_ADOBE_XT5)
        } else if self.raw_image_size_tag_0x0111.is_some() {
            Some(TAG_RAW_IMAGE_CROPPED_SIZE)
        } else {
            None
        }
    }

    pub fn sensor_level_payload(&self) -> Option<&[u8]> {
        self.tag_data(TAG_SENSOR_LEVEL_PAYLOAD)
    }

    pub fn white_balance_payload(&self) -> Option<&[u8]> {
        self.tag_data(TAG_WHITE_BALANCE_PAYLOAD)
    }

    /// Opaque Fuji payload containing sensor/lens records parsed downstream.
    pub fn raw_parameters_payload(&self) -> Option<&[u8]> {
        self.tag_data(TAG_RAW_PARAMETERS_PAYLOAD)
    }

    pub fn camera_info_payload(&self) -> Option<&[u8]> {
        self.tag_data(TAG_CAMERA_INFO_PAYLOAD)
    }

    pub fn raw_exposure_correction_ev(&self) -> RafResult<f64> {
        raw_exposure_correction_ev(self.raw_exposure_bias_ev)
    }

    /// Determine the bounded center crop needed after a scaled LibRaw decode.
    pub fn active_crop_plan(
        &self,
        decoded_size: ImageSize,
        decode_scale: u32,
    ) -> RafResult<Option<ActiveCropPlan>> {
        if decode_scale == 0 {
            return Err(RafError::format(
                "RAF active-crop decode scale must be positive",
            ));
        }
        if decoded_size.width == 0 || decoded_size.height == 0 {
            return Err(RafError::format(
                "decoded image dimensions must be positive",
            ));
        }
        let Some(active) = self.raw_image_cropped_size() else {
            return Ok(None);
        };
        let full = self.raw_image_full_size.ok_or_else(|| {
            RafError::format("RawImageFullSize is required to validate the RAF active crop")
        })?;
        let active_scaled = scale_dimensions(active, decode_scale, "RawImageCroppedSize")?;
        let full_scaled = scale_dimensions(full, decode_scale, "RawImageFullSize")?;

        let candidates = [
            (
                DecodeGeometryOrientation::MetadataNative,
                active_scaled,
                full_scaled,
            ),
            (
                DecodeGeometryOrientation::Rotated90Or270,
                transpose(active_scaled),
                transpose(full_scaled),
            ),
        ];
        let mut selected: Option<(DecodeGeometryOrientation, ImageSize, ImageSize)> = None;
        for (orientation, target, full_candidate) in candidates {
            if selected
                .map(|(_, existing_target, existing_full)| {
                    existing_target == target && existing_full == full_candidate
                })
                .unwrap_or(false)
            {
                continue;
            }
            if target.width <= decoded_size.width
                && decoded_size.width <= full_candidate.width
                && target.height <= decoded_size.height
                && decoded_size.height <= full_candidate.height
            {
                if selected.is_some() {
                    return Err(inconsistent_decode_geometry(
                        decoded_size,
                        active_scaled,
                        full_scaled,
                        decode_scale,
                    ));
                }
                selected = Some((orientation, target, full_candidate));
            }
        }
        let (orientation, target, _) = selected.ok_or_else(|| {
            inconsistent_decode_geometry(decoded_size, active_scaled, full_scaled, decode_scale)
        })?;
        let horizontal = decoded_size.width - target.width;
        let vertical = decoded_size.height - target.height;
        let left = horizontal / 2;
        let top = vertical / 2;
        Ok(Some(ActiveCropPlan {
            orientation,
            source_size: decoded_size,
            target_size: target,
            borders: CropBorders {
                left,
                top,
                right: horizontal - left,
                bottom: vertical - top,
            },
        }))
    }
}

fn inconsistent_decode_geometry(
    decoded: ImageSize,
    active: ImageSize,
    full: ImageSize,
    scale: u32,
) -> RafError {
    RafError::format(format!(
        "decoded dimensions {}x{} are inconsistent with RAF active/full dimensions {}x{}/{}x{} at decode scale {scale}",
        decoded.width,
        decoded.height,
        active.width,
        active.height,
        full.width,
        full.height,
    ))
}

fn scale_dimensions(value: ImageSize, scale: u32, name: &str) -> RafResult<ImageSize> {
    if value.width == 0 || value.height == 0 {
        return Err(RafError::format(format!(
            "{name} dimensions must be positive"
        )));
    }
    if value.width % scale != 0 || value.height % scale != 0 {
        return Err(RafError::format(format!(
            "{name} dimensions {}x{} are not divisible by decode scale {scale}",
            value.width, value.height
        )));
    }
    Ok(ImageSize {
        width: value.width / scale,
        height: value.height / scale,
    })
}

const fn transpose(value: ImageSize) -> ImageSize {
    ImageSize {
        width: value.height,
        height: value.width,
    }
}

pub fn raw_exposure_correction_ev(raw_exposure_bias_ev: Option<f64>) -> RafResult<f64> {
    match raw_exposure_bias_ev {
        None => Ok(0.0),
        Some(bias) if bias.is_finite() => Ok(CAMERA_RAW_FUJI_EXPOSURE_CONSTANT_EV - bias),
        Some(_) => Err(RafError::format("RawExposureBias must be finite")),
    }
}

pub fn parse_raf_metadata(path: impl AsRef<Path>) -> RafResult<RafMetadata> {
    let mut source = File::open(path)?;
    let file_size = source.metadata()?.len();
    parse_raf_metadata_from(&mut source, file_size)
}

pub fn parse_raf_metadata_from<R: Read + Seek>(
    source: &mut R,
    file_size: u64,
) -> RafResult<RafMetadata> {
    parse_metadata_block(source, file_size, 0, file_size)
}

pub(crate) fn parse_metadata_block<R: Read + Seek>(
    source: &mut R,
    source_size: u64,
    block_offset: u64,
    block_length: u64,
) -> RafResult<RafMetadata> {
    if block_length < RAF_HEADER_SIZE {
        return Err(RafError::format("RAF block bounds are invalid"));
    }
    validate_region(
        "block",
        Region {
            offset: block_offset,
            length: block_length,
        },
        source_size,
    )?;
    let mut header = [0_u8; RAF_HEADER_SIZE as usize];
    read_exact_at(source, block_offset, &mut header, "RAF header")?;
    if &header[..RAF_SIGNATURE.len()] != RAF_SIGNATURE {
        return Err(RafError::format(format!(
            "not a Fujifilm RAF block at offset {block_offset}"
        )));
    }

    let jpeg = Region {
        offset: u64::from(read_be_u32(&header, 84, "JPEG offset")?),
        length: u64::from(read_be_u32(&header, 88, "JPEG length")?),
    };
    let metadata = Region {
        offset: u64::from(read_be_u32(&header, 92, "metadata offset")?),
        length: u64::from(read_be_u32(&header, 96, "metadata length")?),
    };
    let raw = Region {
        offset: u64::from(read_be_u32(&header, 100, "raw offset")?),
        length: u64::from(read_be_u32(&header, 104, "raw length")?),
    };
    if metadata.offset < RAF_HEADER_SIZE {
        return Err(RafError::format("RAF metadata overlaps the fixed header"));
    }
    if metadata.length < 4 {
        return Err(RafError::format("RAF metadata directory is truncated"));
    }
    if metadata.length > MAX_RAF_METADATA_BYTES {
        return Err(RafError::format(format!(
            "RAF metadata directory exceeds the safety limit of {MAX_RAF_METADATA_BYTES} bytes"
        )));
    }
    validate_region("metadata", metadata, block_length)?;
    validate_optional_payload_region("JPEG", jpeg, block_length)?;
    validate_optional_payload_region("raw", raw, block_length)?;
    validate_payload_non_overlap(jpeg, metadata, raw)?;

    if !jpeg.is_empty() {
        if jpeg.length < 2 {
            return Err(RafError::format("RAF embedded JPEG is truncated"));
        }
        let mut signature = [0_u8; 2];
        let absolute = checked_absolute(block_offset, jpeg.offset, "JPEG offset")?;
        read_exact_at(source, absolute, &mut signature, "RAF embedded JPEG")?;
        if signature != [0xff, 0xd8] {
            return Err(RafError::format("RAF embedded preview is not a JPEG"));
        }
    }

    let metadata_size = usize::try_from(metadata.length)
        .map_err(|_| RafError::format("RAF metadata length does not fit in memory"))?;
    let mut directory = vec![0_u8; metadata_size];
    let absolute_metadata = checked_absolute(block_offset, metadata.offset, "metadata offset")?;
    read_exact_at(
        source,
        absolute_metadata,
        &mut directory,
        "RAF metadata directory",
    )?;
    let entries = parse_directory(&directory)?;
    let mut result = RafMetadata {
        file_size: block_length,
        format_version: decode_ascii(&header[16..20], "format version")?,
        camera_id: decode_ascii(&header[20..28], "camera ID")?,
        camera_model: decode_ascii(&header[28..60], "camera model")?,
        directory_version: decode_ascii(&header[60..64], "directory version")?,
        jpeg,
        metadata,
        raw,
        entries,
        raw_image_full_size: None,
        raw_image_crop_top_left: None,
        raw_image_size_tag_0x0111: None,
        raw_image_size_tag_0x0112: None,
        raw_image_size_tag_0x0113: None,
        raw_image_aspect_ratio: None,
        raw_zoom_active: None,
        raw_zoom_top_left: None,
        raw_zoom_size: None,
        raw_bit_depth: None,
        raw_exposure_bias_ev: None,
        raw_exposure_auxiliary_ev: None,
    };
    populate_known_fields(&mut result)?;
    validate_geometry(&result)?;
    Ok(result)
}

fn validate_optional_payload_region(
    name: &str,
    region: Region,
    block_length: u64,
) -> RafResult<()> {
    if region.is_empty() {
        return Ok(());
    }
    if region.offset < RAF_HEADER_SIZE {
        return Err(RafError::format(format!(
            "RAF {name} overlaps the fixed header"
        )));
    }
    validate_region(name, region, block_length)
}

fn validate_payload_non_overlap(jpeg: Region, metadata: Region, raw: Region) -> RafResult<()> {
    let regions = [("JPEG", jpeg), ("metadata", metadata), ("raw", raw)];
    for left in 0..regions.len() {
        if regions[left].1.is_empty() {
            continue;
        }
        for right in left + 1..regions.len() {
            if regions[right].1.is_empty() {
                continue;
            }
            let left_end = regions[left].1.end()?;
            let right_end = regions[right].1.end()?;
            if regions[left].1.offset < right_end && regions[right].1.offset < left_end {
                return Err(RafError::format(format!(
                    "RAF {} and {} regions overlap",
                    regions[left].0, regions[right].0
                )));
            }
        }
    }
    Ok(())
}

fn populate_known_fields(metadata: &mut RafMetadata) -> RafResult<()> {
    metadata.raw_image_full_size =
        tag_u16_pair(metadata, TAG_RAW_IMAGE_FULL_SIZE, "RawImageFullSize")?
            .map(|[height, width]| ImageSize::new(width, height));
    metadata.raw_image_crop_top_left =
        tag_u16_pair(metadata, TAG_RAW_IMAGE_CROP_TOP_LEFT, "RawImageCropTopLeft")?
            .map(|[top, left]| ActiveOrigin::new(left, top));
    metadata.raw_image_size_tag_0x0111 = tag_u16_pair(
        metadata,
        TAG_RAW_IMAGE_CROPPED_SIZE,
        "RAF image size 0x0111",
    )?
    .map(|[height, width]| ImageSize::new(width, height));
    metadata.raw_image_size_tag_0x0112 = tag_u16_pair(
        metadata,
        TAG_RAW_IMAGE_CROP_SIZE_ADOBE_XT5,
        "RAF image size 0x0112",
    )?
    .map(|[width, height]| ImageSize::new(width, height));
    metadata.raw_image_size_tag_0x0113 = tag_u16_pair(
        metadata,
        TAG_RAW_IMAGE_ALTERNATE_SIZE,
        "RAF image size 0x0113",
    )?
    .map(|[height, width]| ImageSize::new(width, height));
    metadata.raw_image_aspect_ratio =
        tag_u16_pair(metadata, TAG_RAW_IMAGE_ASPECT_RATIO, "RawImageAspectRatio")?
            .map(|[height, width]| ImageSize::new(width, height));
    metadata.raw_zoom_active =
        tag_u32(metadata, TAG_RAW_ZOOM_ACTIVE, "RawZoomActive")?.map(|value| value != 0);
    metadata.raw_zoom_top_left = tag_u16_pair(metadata, TAG_RAW_ZOOM_TOP_LEFT, "RawZoomTopLeft")?
        .map(|[top, left]| ActiveOrigin::new(left, top));
    metadata.raw_zoom_size = tag_u16_pair(metadata, TAG_RAW_ZOOM_SIZE, "RawZoomSize")?
        .map(|[height, width]| ImageSize::new(width, height));
    metadata.raw_bit_depth =
        tag_u16_pair(metadata, TAG_RAW_BIT_DEPTH, "RawBitDepth")?.map(|[depth, _]| depth);
    metadata.raw_exposure_bias_ev =
        signed_rational16(metadata, TAG_RAW_EXPOSURE_BIAS, "RawExposureBias")?;
    metadata.raw_exposure_auxiliary_ev =
        signed_rational16(metadata, TAG_RAW_EXPOSURE_AUXILIARY, "RAF tag 0x9651")?;
    Ok(())
}

fn validate_geometry(metadata: &RafMetadata) -> RafResult<()> {
    let Some(active) = metadata.raw_image_cropped_size() else {
        return Ok(());
    };
    if active.width == 0 || active.height == 0 {
        return Err(RafError::format(
            "RawImageCroppedSize dimensions must be positive",
        ));
    }
    let Some(full) = metadata.raw_image_full_size else {
        return Ok(());
    };
    if full.width == 0 || full.height == 0 {
        return Err(RafError::format(
            "RawImageFullSize dimensions must be positive",
        ));
    }
    if active.width > full.width || active.height > full.height {
        return Err(RafError::format(
            "RawImageCroppedSize exceeds RawImageFullSize",
        ));
    }
    if let Some(origin) = metadata.raw_image_crop_top_left {
        let right = origin
            .left
            .checked_add(active.width)
            .ok_or_else(|| RafError::format("RAF active crop horizontal extent overflows"))?;
        let bottom = origin
            .top
            .checked_add(active.height)
            .ok_or_else(|| RafError::format("RAF active crop vertical extent overflows"))?;
        if right > full.width || bottom > full.height {
            return Err(RafError::format(
                "RAF active crop extends beyond RawImageFullSize",
            ));
        }
    }
    Ok(())
}

fn tag_u16_pair(metadata: &RafMetadata, tag: u16, name: &str) -> RafResult<Option<[u16; 2]>> {
    let Some(data) = metadata.tag_data(tag) else {
        return Ok(None);
    };
    if data.len() != 4 {
        return Err(RafError::format(format!(
            "{name} tag 0x{tag:04x} must contain four bytes"
        )));
    }
    Ok(Some([
        u16::from_be_bytes([data[0], data[1]]),
        u16::from_be_bytes([data[2], data[3]]),
    ]))
}

fn tag_u32(metadata: &RafMetadata, tag: u16, name: &str) -> RafResult<Option<u32>> {
    let Some(data) = metadata.tag_data(tag) else {
        return Ok(None);
    };
    if data.len() != 4 {
        return Err(RafError::format(format!(
            "{name} tag 0x{tag:04x} must contain four bytes"
        )));
    }
    Ok(Some(u32::from_be_bytes([
        data[0], data[1], data[2], data[3],
    ])))
}

fn signed_rational16(metadata: &RafMetadata, tag: u16, name: &str) -> RafResult<Option<f64>> {
    let Some(data) = metadata.tag_data(tag) else {
        return Ok(None);
    };
    if data.len() != 4 {
        return Err(RafError::format(format!(
            "{name} tag 0x{tag:04x} must contain four bytes"
        )));
    }
    let numerator = i16::from_be_bytes([data[0], data[1]]);
    let denominator = i16::from_be_bytes([data[2], data[3]]);
    if denominator == 0 {
        return Err(RafError::format(format!(
            "{name} tag 0x{tag:04x} has a zero denominator"
        )));
    }
    Ok(Some(f64::from(numerator) / f64::from(denominator)))
}

fn parse_directory(directory: &[u8]) -> RafResult<Vec<RafTag>> {
    if directory.len() < 4 {
        return Err(RafError::format("RAF metadata directory is truncated"));
    }
    let entry_count = usize::try_from(read_be_u32(directory, 0, "metadata entry count")?)
        .map_err(|_| RafError::format("RAF metadata entry count does not fit in memory"))?;
    let maximum = (directory.len() - 4) / 4;
    if entry_count > maximum {
        return Err(RafError::format(
            "RAF metadata entry count cannot fit in the declared region",
        ));
    }
    let mut cursor = 4_usize;
    let mut entries = Vec::with_capacity(entry_count);
    for index in 0..entry_count {
        let header_end = cursor
            .checked_add(4)
            .ok_or_else(|| RafError::format("RAF metadata cursor overflows"))?;
        if header_end > directory.len() {
            return Err(RafError::format(format!(
                "RAF metadata entry {index} header is truncated"
            )));
        }
        let tag = u16::from_be_bytes([directory[cursor], directory[cursor + 1]]);
        let payload_length = usize::from(u16::from_be_bytes([
            directory[cursor + 2],
            directory[cursor + 3],
        ]));
        cursor = header_end;
        let payload_end = cursor
            .checked_add(payload_length)
            .ok_or_else(|| RafError::format("RAF metadata payload end overflows"))?;
        if payload_end > directory.len() {
            return Err(RafError::format(format!(
                "RAF metadata tag 0x{tag:04x} payload is truncated"
            )));
        }
        if entries.iter().any(|entry: &RafTag| entry.tag == tag) {
            return Err(RafError::format(format!(
                "RAF metadata contains duplicate tag 0x{tag:04x}"
            )));
        }
        entries.push(RafTag {
            tag,
            data: directory[cursor..payload_end].to_vec(),
        });
        cursor = payload_end;
    }
    Ok(entries)
}

fn decode_ascii(data: &[u8], name: &str) -> RafResult<String> {
    let trimmed_length = data
        .iter()
        .rposition(|byte| *byte != 0 && *byte != b' ')
        .map_or(0, |index| index + 1);
    let trimmed = &data[..trimmed_length];
    if !trimmed.is_ascii() {
        return Err(RafError::format(format!("RAF {name} is not ASCII")));
    }
    Ok(String::from_utf8(trimmed.to_vec()).expect("ASCII is valid UTF-8"))
}

pub(crate) fn validate_region(name: &str, region: Region, size: u64) -> RafResult<()> {
    if region.offset > size {
        return Err(RafError::format(format!(
            "RAF {name} region is outside the file"
        )));
    }
    let end = region.end()?;
    if end > size {
        return Err(RafError::format(format!("RAF {name} region is truncated")));
    }
    Ok(())
}

pub(crate) fn checked_absolute(base: u64, relative: u64, name: &str) -> RafResult<u64> {
    base.checked_add(relative)
        .ok_or_else(|| RafError::format(format!("RAF {name} overflows")))
}

pub(crate) fn read_exact_at<R: Read + Seek>(
    source: &mut R,
    offset: u64,
    target: &mut [u8],
    name: &str,
) -> RafResult<()> {
    source.seek(SeekFrom::Start(offset))?;
    match source.read_exact(target) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => {
            Err(RafError::format(format!("{name} is truncated")))
        }
        Err(error) => Err(RafError::Io(error)),
    }
}

pub(crate) fn read_be_u32(data: &[u8], offset: usize, name: &str) -> RafResult<u32> {
    let end = offset
        .checked_add(4)
        .ok_or_else(|| RafError::format(format!("RAF {name} offset overflows")))?;
    let bytes = data
        .get(offset..end)
        .ok_or_else(|| RafError::format(format!("RAF {name} is truncated")))?;
    Ok(u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}
