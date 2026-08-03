use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;

use super::{
    checked_absolute, parse_metadata_block, parse_raf_metadata_from, read_exact_at,
    validate_region, ActiveOrigin, ImageSize, RafError, RafMetadata, RafResult, Region,
    RAF_HEADER_SIZE, TAG_WHITE_BALANCE_PAYLOAD,
};

pub const FUJI_MRAW_TABLE_OFFSET: u64 = 0x94;
pub const FUJI_MRAW_IDENTIFIER: &[u8; 16] = b"FUJIFILMM-RAW   ";
pub const FUJI_MRAW_FORMAT_VERSION: &str = "1.00";
pub const FUJI_MRAW_CONTAINER_VERSION: u32 = 2;
pub const FUJI_MRAW_RECORDS_OFFSET: u64 = 0xc0;
pub const FUJI_MRAW_TAGGED_PAYLOAD_BYTES: u16 = 0x40;
pub const FUJI_MRAW_TAG_COUNT: u16 = 7;
pub const FUJI_MRAW_RECORD_STRIDE: u64 = 0x50;
pub const MAX_FUJI_MRAW_FRAMES: u32 = 16;

const TAG_MRAW_FRAME_INDEX: u16 = 0x2001;
const TAG_MRAW_EXPOSURE_EV: u16 = 0x2003;
const TAG_MRAW_EXPOSURE_AUXILIARY_EV: u16 = 0x2004;
const TAG_MRAW_EXPOSURE_SECONDS: u16 = 0x2005;
const TAG_MRAW_F_NUMBER: u16 = 0x2006;
const TAG_MRAW_ISO: u16 = 0x2007;
const TAG_MRAW_UNKNOWN_0X2008: u16 = 0x2008;
const FUJI_MRAW_TAG_SEQUENCE: [u16; 7] = [
    TAG_MRAW_FRAME_INDEX,
    TAG_MRAW_EXPOSURE_EV,
    TAG_MRAW_EXPOSURE_AUXILIARY_EV,
    TAG_MRAW_EXPOSURE_SECONDS,
    TAG_MRAW_F_NUMBER,
    TAG_MRAW_ISO,
    TAG_MRAW_UNKNOWN_0X2008,
];

#[derive(Debug, Clone, PartialEq)]
pub struct MultiRawFrame {
    pub frame_index: u32,
    pub block: Region,
    pub exposure_ev: f64,
    pub exposure_auxiliary_ev: f64,
    pub exposure_seconds: f64,
    pub f_number: f64,
    pub iso: u32,
    pub unknown_tag_0x2008: u32,
    pub metadata: Region,
    pub raw: Region,
    pub raw_exposure_bias_ev: Option<f64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct MultiRawContainer {
    pub source_size: u64,
    pub format_version: String,
    pub container_version: u32,
    pub record_version: String,
    pub tagged_payload_bytes: u16,
    pub tag_count: u16,
    pub frames: Vec<MultiRawFrame>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MultiRawFrameFingerprint {
    pub format_version: String,
    pub camera_id: String,
    pub camera_model: String,
    pub directory_version: String,
    pub metadata_length: u64,
    pub raw_image_full_size: Option<ImageSize>,
    pub raw_image_crop_top_left: Option<ActiveOrigin>,
    pub raw_image_size_tag_0x0111: Option<ImageSize>,
    pub raw_image_size_tag_0x0112: Option<ImageSize>,
    pub raw_image_size_tag_0x0113: Option<ImageSize>,
    pub raw_bit_depth: Option<u16>,
    pub white_balance_payload: Option<Vec<u8>>,
}

impl MultiRawFrameFingerprint {
    pub fn from_metadata(metadata: &RafMetadata) -> Self {
        Self {
            format_version: metadata.format_version.clone(),
            camera_id: metadata.camera_id.clone(),
            camera_model: metadata.camera_model.clone(),
            directory_version: metadata.directory_version.clone(),
            metadata_length: metadata.metadata.length,
            raw_image_full_size: metadata.raw_image_full_size,
            raw_image_crop_top_left: metadata.raw_image_crop_top_left,
            raw_image_size_tag_0x0111: metadata.raw_image_size_tag_0x0111,
            raw_image_size_tag_0x0112: metadata.raw_image_size_tag_0x0112,
            raw_image_size_tag_0x0113: metadata.raw_image_size_tag_0x0113,
            raw_bit_depth: metadata.raw_bit_depth,
            white_balance_payload: metadata
                .tag_data(TAG_WHITE_BALANCE_PAYLOAD)
                .map(<[u8]>::to_vec),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CopyRangeKind {
    PrimaryHeaderPrefix,
    SelectedRawLength,
    PrimaryPreMetadata,
    SelectedMetadata,
    PrimaryPostMetadata,
    SelectedRaw,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CopyRange {
    pub kind: CopyRangeKind,
    pub source: Region,
    pub destination_offset: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MaterializationPlan {
    pub frame_index: u32,
    pub output_size: u64,
    pub ranges: Vec<CopyRange>,
}

impl MaterializationPlan {
    /// Execute validated ranges using caller-owned bounded scratch memory.
    ///
    /// The destination must be empty. The caller remains responsible for
    /// opening it exclusively and atomically publishing it after validation.
    pub fn execute<R: Read + Seek, W: Write + Seek>(
        &self,
        source: &mut R,
        destination: &mut W,
        scratch: &mut [u8],
    ) -> RafResult<u64> {
        if scratch.is_empty() {
            return Err(RafError::format(
                "M-RAW materialization scratch buffer must not be empty",
            ));
        }
        if scratch.len() > 16 * 1024 * 1024 {
            return Err(RafError::format(
                "M-RAW materialization scratch buffer exceeds 16 MiB",
            ));
        }
        let destination_length = destination.seek(SeekFrom::End(0))?;
        if destination_length != 0 {
            return Err(RafError::format(
                "M-RAW materialization destination must be empty",
            ));
        }
        destination.seek(SeekFrom::Start(0))?;
        let mut written = 0_u64;
        for range in &self.ranges {
            if range.destination_offset != written {
                return Err(RafError::format(
                    "M-RAW materialization plan has a destination gap",
                ));
            }
            source.seek(SeekFrom::Start(range.source.offset))?;
            let mut remaining = range.source.length;
            while remaining > 0 {
                let count = usize::try_from(remaining.min(scratch.len() as u64))
                    .map_err(|_| RafError::format("M-RAW copy length does not fit in memory"))?;
                match source.read_exact(&mut scratch[..count]) {
                    Ok(()) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => {
                        return Err(RafError::format(
                            "M-RAW source range became truncated while copying",
                        ));
                    }
                    Err(error) => return Err(RafError::Io(error)),
                }
                destination.write_all(&scratch[..count])?;
                remaining -= count as u64;
                written = written
                    .checked_add(count as u64)
                    .ok_or_else(|| RafError::format("M-RAW output size overflows"))?;
            }
        }
        if written != self.output_size {
            return Err(RafError::format(
                "materialized M-RAW frame has an unexpected output size",
            ));
        }
        Ok(written)
    }
}

impl MultiRawContainer {
    pub fn materialization_plan(&self, frame_index: u32) -> RafResult<MaterializationPlan> {
        let primary = self
            .frames
            .first()
            .ok_or_else(|| RafError::format("Fujifilm M-RAW contains no frames"))?;
        let selected = self
            .frames
            .get(frame_index as usize)
            .ok_or_else(|| RafError::format("M-RAW frame index is outside the container"))?;
        let primary_metadata_end = primary.metadata.end()?;
        if primary.metadata.offset < RAF_HEADER_SIZE {
            return Err(RafError::format(
                "primary M-RAW metadata overlaps the RAF header",
            ));
        }
        if primary_metadata_end > primary.raw.offset {
            return Err(RafError::format(
                "primary M-RAW metadata overlaps its raw payload",
            ));
        }
        if selected.metadata.length != primary.metadata.length {
            return Err(RafError::format(
                "selected M-RAW metadata length differs from the primary",
            ));
        }
        if primary.raw.end()? != primary.block.length
            || selected.raw.end()? != selected.block.length
        {
            return Err(RafError::format(
                "M-RAW raw payload does not end at its block boundary",
            ));
        }
        let selected_header = checked_absolute(selected.block.offset, 104, "selected header")?;
        let selected_metadata = checked_absolute(
            selected.block.offset,
            selected.metadata.offset,
            "selected metadata",
        )?;
        let selected_raw =
            checked_absolute(selected.block.offset, selected.raw.offset, "selected raw")?;
        let output_size = primary
            .raw
            .offset
            .checked_add(selected.raw.length)
            .ok_or_else(|| RafError::format("M-RAW materialized size overflows"))?;
        let ranges = vec![
            CopyRange {
                kind: CopyRangeKind::PrimaryHeaderPrefix,
                source: Region {
                    offset: 0,
                    length: 104,
                },
                destination_offset: 0,
            },
            CopyRange {
                kind: CopyRangeKind::SelectedRawLength,
                source: Region {
                    offset: selected_header,
                    length: 4,
                },
                destination_offset: 104,
            },
            CopyRange {
                kind: CopyRangeKind::PrimaryPreMetadata,
                source: Region {
                    offset: RAF_HEADER_SIZE,
                    length: primary.metadata.offset - RAF_HEADER_SIZE,
                },
                destination_offset: RAF_HEADER_SIZE,
            },
            CopyRange {
                kind: CopyRangeKind::SelectedMetadata,
                source: Region {
                    offset: selected_metadata,
                    length: selected.metadata.length,
                },
                destination_offset: primary.metadata.offset,
            },
            CopyRange {
                kind: CopyRangeKind::PrimaryPostMetadata,
                source: Region {
                    offset: primary_metadata_end,
                    length: primary.raw.offset - primary_metadata_end,
                },
                destination_offset: primary_metadata_end,
            },
            CopyRange {
                kind: CopyRangeKind::SelectedRaw,
                source: Region {
                    offset: selected_raw,
                    length: selected.raw.length,
                },
                destination_offset: primary.raw.offset,
            },
        ];
        let mut destination_end = 0_u64;
        for range in &ranges {
            validate_region(
                "M-RAW materialization source",
                range.source,
                self.source_size,
            )?;
            if range.destination_offset != destination_end {
                return Err(RafError::format(
                    "M-RAW materialization plan has a destination gap",
                ));
            }
            destination_end = range
                .destination_offset
                .checked_add(range.source.length)
                .ok_or_else(|| RafError::format("M-RAW destination range overflows"))?;
        }
        if destination_end != output_size {
            return Err(RafError::format(
                "M-RAW materialization plan has an unexpected output size",
            ));
        }
        Ok(MaterializationPlan {
            frame_index,
            output_size,
            ranges,
        })
    }
}

#[derive(Debug)]
struct RawRecord {
    frame_index: u32,
    block: Region,
    exposure_ev: f64,
    exposure_auxiliary_ev: f64,
    exposure_seconds: f64,
    f_number: f64,
    iso: u32,
    unknown_tag_0x2008: u32,
}

pub fn parse_raf_multi_raw(path: impl AsRef<Path>) -> RafResult<Option<MultiRawContainer>> {
    let mut source = File::open(path)?;
    let file_size = source.metadata()?.len();
    parse_raf_multi_raw_from(&mut source, file_size)
}

pub fn parse_raf_multi_raw_from<R: Read + Seek>(
    source: &mut R,
    file_size: u64,
) -> RafResult<Option<MultiRawContainer>> {
    let _primary_source_metadata = parse_raf_metadata_from(source, file_size)?;
    let identifier_end = FUJI_MRAW_TABLE_OFFSET
        .checked_add(FUJI_MRAW_IDENTIFIER.len() as u64)
        .ok_or_else(|| RafError::format("Fujifilm M-RAW identifier offset overflows"))?;
    if file_size < identifier_end {
        return Ok(None);
    }
    let mut identifier = [0_u8; FUJI_MRAW_IDENTIFIER.len()];
    read_exact_at(
        source,
        FUJI_MRAW_TABLE_OFFSET,
        &mut identifier,
        "Fujifilm M-RAW identifier",
    )?;
    if &identifier != FUJI_MRAW_IDENTIFIER {
        return Ok(None);
    }
    let mut fixed = [0_u8; 28];
    read_exact_at(
        source,
        identifier_end,
        &mut fixed,
        "Fujifilm M-RAW table header",
    )?;
    let format_version = decode_mraw_ascii(&fixed[0..4], "format version")?;
    let container_version = u32_at(&fixed, 4, "container version")?;
    let frame_count = u32_at(&fixed, 8, "frame count")?;
    let record_version = decode_mraw_ascii(&fixed[12..16], "record version")?;
    let reserved = &fixed[16..24];
    let tagged_payload_bytes = u16::from_be_bytes([fixed[24], fixed[25]]);
    let tag_count = u16::from_be_bytes([fixed[26], fixed[27]]);
    if format_version != FUJI_MRAW_FORMAT_VERSION {
        return Err(RafError::format(format!(
            "unsupported Fujifilm M-RAW format version {format_version:?}"
        )));
    }
    if container_version != FUJI_MRAW_CONTAINER_VERSION {
        return Err(RafError::format(format!(
            "unsupported Fujifilm M-RAW container version {container_version}"
        )));
    }
    if record_version != FUJI_MRAW_FORMAT_VERSION {
        return Err(RafError::format(format!(
            "unsupported Fujifilm M-RAW record version {record_version:?}"
        )));
    }
    if reserved.iter().any(|byte| *byte != 0) {
        return Err(RafError::format(
            "Fujifilm M-RAW reserved bytes are nonzero",
        ));
    }
    if !(2..=MAX_FUJI_MRAW_FRAMES).contains(&frame_count) {
        return Err(RafError::format(format!(
            "Fujifilm M-RAW frame count {frame_count} is invalid"
        )));
    }
    if tagged_payload_bytes != FUJI_MRAW_TAGGED_PAYLOAD_BYTES {
        return Err(RafError::format(format!(
            "unsupported Fujifilm M-RAW tagged payload size {tagged_payload_bytes}"
        )));
    }
    if tag_count != FUJI_MRAW_TAG_COUNT {
        return Err(RafError::format(format!(
            "unsupported Fujifilm M-RAW tag count {tag_count}"
        )));
    }

    let table_length = u64::from(frame_count)
        .checked_mul(FUJI_MRAW_RECORD_STRIDE)
        .ok_or_else(|| RafError::format("Fujifilm M-RAW table length overflows"))?;
    validate_region(
        "M-RAW frame table",
        Region {
            offset: FUJI_MRAW_RECORDS_OFFSET,
            length: table_length,
        },
        file_size,
    )?;
    let mut records = Vec::with_capacity(frame_count as usize);
    for record_index in 0..frame_count {
        let offset = FUJI_MRAW_RECORDS_OFFSET
            .checked_add(u64::from(record_index) * FUJI_MRAW_RECORD_STRIDE)
            .ok_or_else(|| RafError::format("Fujifilm M-RAW record offset overflows"))?;
        let mut record = [0_u8; FUJI_MRAW_RECORD_STRIDE as usize];
        read_exact_at(source, offset, &mut record, "Fujifilm M-RAW frame record")?;
        records.push(parse_record(&record, record_index)?);
    }
    for (expected_index, record) in records.iter().enumerate() {
        if record.frame_index != expected_index as u32 {
            return Err(RafError::format(
                "Fujifilm M-RAW frame IDs must be ordered uniquely from zero",
            ));
        }
    }
    let mut expected_offset = 0_u64;
    for record in &records {
        if record.block.offset != expected_offset {
            return Err(RafError::format(
                "Fujifilm M-RAW frame blocks must be contiguous",
            ));
        }
        validate_region("M-RAW frame block", record.block, file_size)?;
        expected_offset = record.block.end()?;
    }
    if expected_offset != file_size {
        return Err(RafError::format(
            "Fujifilm M-RAW frame blocks do not cover the complete file",
        ));
    }

    let mut block_metadata = Vec::with_capacity(records.len());
    for record in &records {
        block_metadata.push(parse_metadata_block(
            source,
            file_size,
            record.block.offset,
            record.block.length,
        )?);
    }
    let first = block_metadata
        .first()
        .ok_or_else(|| RafError::format("Fujifilm M-RAW contains no frames"))?;
    let table_end = FUJI_MRAW_RECORDS_OFFSET
        .checked_add(table_length)
        .ok_or_else(|| RafError::format("Fujifilm M-RAW table end overflows"))?;
    let first_payload = [first.jpeg, first.metadata, first.raw]
        .into_iter()
        .filter(|region| !region.is_empty())
        .map(|region| region.offset)
        .min();
    if first_payload.map_or(false, |offset| table_end > offset) {
        return Err(RafError::format(
            "Fujifilm M-RAW table overlaps the first frame payload",
        ));
    }

    let expected_fingerprint = MultiRawFrameFingerprint::from_metadata(first);
    for (index, (record, metadata)) in records.iter().zip(&block_metadata).enumerate() {
        validate_region(
            &format!("M-RAW frame {index} raw"),
            metadata.raw,
            record.block.length,
        )?;
        if metadata.raw.end()? != record.block.length {
            return Err(RafError::format(format!(
                "Fujifilm M-RAW frame {index} raw payload does not end at its block boundary"
            )));
        }
        if MultiRawFrameFingerprint::from_metadata(metadata) != expected_fingerprint {
            return Err(RafError::format(format!(
                "Fujifilm M-RAW frame {index} camera/geometry metadata does not match frame zero"
            )));
        }
    }

    let reference = records
        .first()
        .ok_or_else(|| RafError::format("Fujifilm M-RAW contains no records"))?;
    if reference.exposure_ev.abs() > 1.0e-12 {
        return Err(RafError::format(
            "Fujifilm M-RAW frame zero must declare 0 EV",
        ));
    }
    let reference_signal = exposure_signal(reference);
    for (index, record) in records.iter().enumerate() {
        let measured_ev = (exposure_signal(record) / reference_signal).log2();
        if !measured_ev.is_finite() || (measured_ev - record.exposure_ev).abs() > 0.15 {
            return Err(RafError::format(format!(
                "Fujifilm M-RAW frame {index} exposure settings disagree with its EV tag"
            )));
        }
    }

    let frames = records
        .iter()
        .zip(block_metadata)
        .map(|(record, metadata)| MultiRawFrame {
            frame_index: record.frame_index,
            block: record.block,
            exposure_ev: record.exposure_ev,
            exposure_auxiliary_ev: record.exposure_auxiliary_ev,
            exposure_seconds: record.exposure_seconds,
            f_number: record.f_number,
            iso: record.iso,
            unknown_tag_0x2008: record.unknown_tag_0x2008,
            metadata: metadata.metadata,
            raw: metadata.raw,
            raw_exposure_bias_ev: metadata.raw_exposure_bias_ev,
        })
        .collect();
    Ok(Some(MultiRawContainer {
        source_size: file_size,
        format_version,
        container_version,
        record_version,
        tagged_payload_bytes,
        tag_count,
        frames,
    }))
}

fn exposure_signal(record: &RawRecord) -> f64 {
    record.exposure_seconds * f64::from(record.iso) / record.f_number.powi(2)
}

fn parse_record(record: &[u8; 80], record_index: u32) -> RafResult<RawRecord> {
    let block_offset = u64_at(record, 0, "block offset")?;
    let block_length = u64_at(record, 8, "block length")?;
    let mut cursor = 16_usize;
    let mut payloads: Vec<(u16, &[u8])> = Vec::with_capacity(FUJI_MRAW_TAG_SEQUENCE.len());
    for expected_tag in FUJI_MRAW_TAG_SEQUENCE {
        let header_end = cursor
            .checked_add(4)
            .ok_or_else(|| RafError::format("Fujifilm M-RAW tag cursor overflows"))?;
        if header_end > record.len() {
            return Err(RafError::format(format!(
                "Fujifilm M-RAW record {record_index} tag header is truncated"
            )));
        }
        let tag = u16::from_be_bytes([record[cursor], record[cursor + 1]]);
        let payload_length =
            usize::from(u16::from_be_bytes([record[cursor + 2], record[cursor + 3]]));
        cursor = header_end;
        let payload_end = cursor
            .checked_add(payload_length)
            .ok_or_else(|| RafError::format("Fujifilm M-RAW payload end overflows"))?;
        if payload_end > record.len() {
            return Err(RafError::format(format!(
                "Fujifilm M-RAW record {record_index} tag 0x{tag:04x} is truncated"
            )));
        }
        if tag != expected_tag {
            return Err(RafError::format(format!(
                "Fujifilm M-RAW record {record_index} has unsupported tag sequence"
            )));
        }
        payloads.push((tag, &record[cursor..payload_end]));
        cursor = payload_end;
    }
    if cursor != record.len() {
        return Err(RafError::format(format!(
            "Fujifilm M-RAW record {record_index} tagged payload does not fill its declared record"
        )));
    }
    let payload = |tag| {
        payloads
            .iter()
            .find(|(observed, _)| *observed == tag)
            .map(|(_, data)| *data)
            .ok_or_else(|| RafError::format("Fujifilm M-RAW record is missing a required tag"))
    };
    let exposure_ev = signed_rational16(payload(TAG_MRAW_EXPOSURE_EV)?, "exposure EV")?;
    let exposure_auxiliary_ev = signed_rational16(
        payload(TAG_MRAW_EXPOSURE_AUXILIARY_EV)?,
        "auxiliary exposure EV",
    )?;
    if (exposure_ev - exposure_auxiliary_ev).abs() > 1.0e-12 {
        return Err(RafError::format(format!(
            "Fujifilm M-RAW record {record_index} exposure tags disagree"
        )));
    }
    let iso = payload_u32(payload(TAG_MRAW_ISO)?, "ISO")?;
    if iso == 0 {
        return Err(RafError::format("Fujifilm M-RAW ISO must be positive"));
    }
    Ok(RawRecord {
        frame_index: payload_u32(payload(TAG_MRAW_FRAME_INDEX)?, "frame index")?,
        block: Region {
            offset: block_offset,
            length: block_length,
        },
        exposure_ev,
        exposure_auxiliary_ev,
        exposure_seconds: unsigned_rational32(
            payload(TAG_MRAW_EXPOSURE_SECONDS)?,
            "exposure time",
        )?,
        f_number: unsigned_rational32(payload(TAG_MRAW_F_NUMBER)?, "f-number")?,
        iso,
        unknown_tag_0x2008: payload_u32(payload(TAG_MRAW_UNKNOWN_0X2008)?, "tag 0x2008")?,
    })
}

fn payload_u32(data: &[u8], name: &str) -> RafResult<u32> {
    if data.len() != 4 {
        return Err(RafError::format(format!(
            "Fujifilm M-RAW {name} must contain four bytes"
        )));
    }
    Ok(u32::from_be_bytes([data[0], data[1], data[2], data[3]]))
}

fn signed_rational16(data: &[u8], name: &str) -> RafResult<f64> {
    if data.len() != 4 {
        return Err(RafError::format(format!(
            "Fujifilm M-RAW {name} must contain four bytes"
        )));
    }
    let numerator = i16::from_be_bytes([data[0], data[1]]);
    let denominator = i16::from_be_bytes([data[2], data[3]]);
    if denominator == 0 {
        return Err(RafError::format(format!(
            "Fujifilm M-RAW {name} has a zero denominator"
        )));
    }
    Ok(f64::from(numerator) / f64::from(denominator))
}

fn unsigned_rational32(data: &[u8], name: &str) -> RafResult<f64> {
    if data.len() != 8 {
        return Err(RafError::format(format!(
            "Fujifilm M-RAW {name} must contain eight bytes"
        )));
    }
    let numerator = u32::from_be_bytes([data[0], data[1], data[2], data[3]]);
    let denominator = u32::from_be_bytes([data[4], data[5], data[6], data[7]]);
    if denominator == 0 {
        return Err(RafError::format(format!(
            "Fujifilm M-RAW {name} has a zero denominator"
        )));
    }
    let value = f64::from(numerator) / f64::from(denominator);
    if !value.is_finite() || value <= 0.0 {
        return Err(RafError::format(format!(
            "Fujifilm M-RAW {name} must be positive"
        )));
    }
    Ok(value)
}

fn decode_mraw_ascii(data: &[u8], name: &str) -> RafResult<String> {
    let length = data
        .iter()
        .rposition(|byte| *byte != 0 && *byte != b' ')
        .map_or(0, |index| index + 1);
    let value = &data[..length];
    if !value.is_ascii() {
        return Err(RafError::format(format!("RAF M-RAW {name} is not ASCII")));
    }
    Ok(String::from_utf8(value.to_vec()).expect("ASCII is valid UTF-8"))
}

fn u32_at(data: &[u8], offset: usize, name: &str) -> RafResult<u32> {
    let bytes = data
        .get(offset..offset + 4)
        .ok_or_else(|| RafError::format(format!("Fujifilm M-RAW {name} is truncated")))?;
    Ok(u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

fn u64_at(data: &[u8], offset: usize, name: &str) -> RafResult<u64> {
    let bytes = data
        .get(offset..offset + 8)
        .ok_or_else(|| RafError::format(format!("Fujifilm M-RAW {name} is truncated")))?;
    Ok(u64::from_be_bytes([
        bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
    ]))
}
