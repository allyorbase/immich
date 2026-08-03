use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use crate::raf::{parse_raf_metadata, ImageSize, RAF_HEADER_SIZE};

use super::{
    FujiChromaticAberrationTable, FujiDistortionTable, FujiLensGeometryModel, FujiVignetteModel,
    LensError, LensResult, SignedRational,
};

const TAG_TIFF_ORIENTATION: u16 = 0x0112;
const TAG_FUJI_RAW_IFD: u16 = 0xf000;
const TAG_GEOMETRIC_DISTORTION: u16 = 0xf00b;
const TAG_CHROMATIC_ABERRATION: u16 = 0xf00f;
const TAG_VIGNETTING: u16 = 0xf010;
const TAG_CENTER_X: u16 = 0xf011;
const TAG_CENTER_Y: u16 = 0xf012;

const TIFF_TYPE_SHORT: u16 = 3;
const TIFF_TYPE_SLONG: u16 = 9;
const TIFF_TYPE_SRATIONAL: u16 = 10;
const TIFF_TYPE_IFD: u16 = 13;

const MAX_IFD_ENTRIES: usize = 4_096;
const MAX_GEOMETRY_NODES: usize = 256;
const MIN_GEOMETRY_NODES: usize = 4;
const MAX_VIGNETTE_NODES: usize = 256;

#[derive(Debug, Clone, PartialEq)]
pub struct FujiLensModels {
    geometry: Option<FujiLensGeometryModel>,
    vignette: Option<FujiVignetteModel>,
    tiff_orientation: u16,
    orientation_tag_present: bool,
    camera_model: String,
}

impl FujiLensModels {
    pub fn from_parts(
        geometry: Option<FujiLensGeometryModel>,
        vignette: Option<FujiVignetteModel>,
        tiff_orientation: u16,
        camera_model: impl Into<String>,
    ) -> LensResult<Self> {
        if !(1..=8).contains(&tiff_orientation) {
            return Err(LensError::InvalidModel(
                "TIFF Orientation must be an integer from 1 through 8".to_owned(),
            ));
        }
        if let (Some(geometry), Some(vignette)) = (&geometry, &vignette) {
            if geometry.active_size() != vignette.active_size() {
                return Err(LensError::InvalidModel(
                    "Fuji geometry and vignette active-image sizes differ".to_owned(),
                ));
            }
        }
        Ok(Self {
            geometry,
            vignette,
            tiff_orientation,
            orientation_tag_present: true,
            camera_model: camera_model.into(),
        })
    }

    pub fn geometry(&self) -> Option<&FujiLensGeometryModel> {
        self.geometry.as_ref()
    }

    pub fn vignette(&self) -> Option<&FujiVignetteModel> {
        self.vignette.as_ref()
    }

    pub const fn tiff_orientation(&self) -> u16 {
        self.tiff_orientation
    }

    pub const fn orientation_tag_present(&self) -> bool {
        self.orientation_tag_present
    }

    pub fn camera_model(&self) -> &str {
        &self.camera_model
    }

    pub const fn is_empty(&self) -> bool {
        self.geometry.is_none() && self.vignette.is_none()
    }
}

pub fn read_fuji_lens_models(path: impl AsRef<Path>) -> LensResult<FujiLensModels> {
    let path = path.as_ref();
    let metadata = parse_raf_metadata(path)?;
    if metadata.raw.offset < RAF_HEADER_SIZE
        || metadata.raw.length < 8
        || metadata.raw.offset > metadata.file_size
        || metadata.raw.length > metadata.file_size - metadata.raw.offset
    {
        return Err(LensError::Format(
            "RAF raw region containing the embedded TIFF is outside the file".to_owned(),
        ));
    }
    let active_size = metadata.raw_image_cropped_size().ok_or_else(|| {
        LensError::Format(
            "RAF RawImageCroppedSize is required for embedded lens metadata".to_owned(),
        )
    })?;
    let mut file = File::open(path)?;
    let mut reader = BoundedTiffReader::new(&mut file, metadata.raw.offset, metadata.raw.length)?;
    let root_offset = reader.root_ifd_offset()?;
    let root_entries = reader.read_ifd(root_offset, "root IFD")?;
    let orientation_entry = unique_entry(&root_entries, TAG_TIFF_ORIENTATION, "Orientation")?;
    let (tiff_orientation, orientation_tag_present) = reader.read_orientation(orientation_entry)?;
    let raw_ifd_entry = unique_entry(&root_entries, TAG_FUJI_RAW_IFD, "Fuji raw IFD")?;
    let Some(raw_ifd_entry) = raw_ifd_entry else {
        return Ok(FujiLensModels {
            geometry: None,
            vignette: None,
            tiff_orientation,
            orientation_tag_present,
            camera_model: metadata.camera_model,
        });
    };
    if raw_ifd_entry.type_code != TIFF_TYPE_IFD || raw_ifd_entry.count != 1 {
        return Err(LensError::Format(
            "Fuji raw IFD tag 0xf000 must be one TIFF IFD pointer".to_owned(),
        ));
    }
    let raw_ifd_offset = reader.inline_u32(raw_ifd_entry.value_field);
    let entries = reader.read_ifd(u64::from(raw_ifd_offset), "Fuji raw IFD")?;
    let distortion_entry = unique_entry(
        &entries,
        TAG_GEOMETRIC_DISTORTION,
        "GeometricDistortionParams",
    )?;
    let chromatic_entry = unique_entry(
        &entries,
        TAG_CHROMATIC_ABERRATION,
        "ChromaticAberrationParams",
    )?;
    let vignette_entry = unique_entry(&entries, TAG_VIGNETTING, "VignettingParams")?;
    let center_x = reader.read_inline_slong(
        unique_entry(&entries, TAG_CENTER_X, "lens center X")?,
        "lens center X",
    )?;
    let center_y = reader.read_inline_slong(
        unique_entry(&entries, TAG_CENTER_Y, "lens center Y")?,
        "lens center Y",
    )?;
    let center = [center_x, center_y];
    let active = [active_size.width, active_size.height];

    let distortion = distortion_entry
        .map(|entry| read_distortion_table(&mut reader, entry))
        .transpose()?;
    let chromatic_aberration = chromatic_entry
        .map(|entry| read_chromatic_table(&mut reader, entry))
        .transpose()?;
    let geometry = if distortion.is_none() && chromatic_aberration.is_none() {
        None
    } else {
        Some(FujiLensGeometryModel::new(
            distortion,
            chromatic_aberration,
            center,
            active,
        )?)
    };
    let vignette = vignette_entry
        .map(|entry| read_vignette_model(&mut reader, entry, center, active_size, tiff_orientation))
        .transpose()?;
    Ok(FujiLensModels {
        geometry,
        vignette,
        tiff_orientation,
        orientation_tag_present,
        camera_model: metadata.camera_model,
    })
}

#[derive(Debug, Clone, Copy)]
struct TiffEntry {
    tag: u16,
    type_code: u16,
    count: u32,
    value_field: [u8; 4],
    value_or_offset: u32,
}

#[derive(Debug, Clone, Copy)]
enum ByteOrder {
    Little,
    Big,
}

struct BoundedTiffReader<'file> {
    source: &'file mut File,
    base_offset: u64,
    length: u64,
    byte_order: ByteOrder,
    root_ifd_offset: u32,
}

impl<'file> BoundedTiffReader<'file> {
    fn new(source: &'file mut File, base_offset: u64, length: u64) -> LensResult<Self> {
        let mut header = [0_u8; 8];
        source.seek(SeekFrom::Start(base_offset))?;
        source.read_exact(&mut header)?;
        let byte_order = match &header[..2] {
            b"II" => ByteOrder::Little,
            b"MM" => ByteOrder::Big,
            _ => {
                return Err(LensError::Format(
                    "RAF raw region does not start with a TIFF byte-order marker".to_owned(),
                ))
            }
        };
        let magic = read_u16(byte_order, [header[2], header[3]]);
        if magic != 42 {
            return Err(LensError::Format(
                "Fuji embedded TIFF has an invalid magic".to_owned(),
            ));
        }
        let root_ifd_offset = read_u32(byte_order, [header[4], header[5], header[6], header[7]]);
        Ok(Self {
            source,
            base_offset,
            length,
            byte_order,
            root_ifd_offset,
        })
    }

    const fn root_ifd_offset(&self) -> LensResult<u64> {
        Ok(self.root_ifd_offset as u64)
    }

    fn read(&mut self, offset: u64, length: usize, name: &str) -> LensResult<Vec<u8>> {
        let length_u64 = u64::try_from(length)
            .map_err(|_| LensError::Format(format!("Fuji embedded TIFF {name} is too large")))?;
        if offset > self.length || length_u64 > self.length - offset {
            return Err(LensError::Format(format!(
                "Fuji embedded TIFF {name} is outside the RAF raw region"
            )));
        }
        let absolute = self.base_offset.checked_add(offset).ok_or_else(|| {
            LensError::Format(format!("Fuji embedded TIFF {name} offset overflows"))
        })?;
        self.source.seek(SeekFrom::Start(absolute))?;
        let mut result = vec![0_u8; length];
        self.source.read_exact(&mut result).map_err(|error| {
            if error.kind() == std::io::ErrorKind::UnexpectedEof {
                LensError::Format(format!("Fuji embedded TIFF {name} is truncated"))
            } else {
                LensError::Io(error)
            }
        })?;
        Ok(result)
    }

    fn read_ifd(&mut self, offset: u64, name: &str) -> LensResult<Vec<TiffEntry>> {
        let count_data = self.read(offset, 2, &format!("{name} entry count"))?;
        let count = usize::from(read_u16(
            self.byte_order,
            count_data.try_into().expect("two bytes"),
        ));
        if count > MAX_IFD_ENTRIES {
            return Err(LensError::Format(format!(
                "Fuji embedded TIFF {name} has too many entries"
            )));
        }
        let table_length = count
            .checked_mul(12)
            .and_then(|length| length.checked_add(4))
            .ok_or_else(|| LensError::Format(format!("Fuji {name} size overflows")))?;
        let table = self.read(offset + 2, table_length, &format!("{name} entries"))?;
        let mut result = Vec::with_capacity(count);
        for entry in table[..count * 12].chunks_exact(12) {
            let value_field: [u8; 4] = entry[8..12].try_into().expect("four-byte value");
            result.push(TiffEntry {
                tag: read_u16(self.byte_order, entry[0..2].try_into().expect("tag")),
                type_code: read_u16(self.byte_order, entry[2..4].try_into().expect("type")),
                count: read_u32(self.byte_order, entry[4..8].try_into().expect("count")),
                value_field,
                value_or_offset: read_u32(self.byte_order, value_field),
            });
        }
        Ok(result)
    }

    const fn inline_u32(&self, value: [u8; 4]) -> u32 {
        read_u32(self.byte_order, value)
    }

    fn read_orientation(&self, entry: Option<&TiffEntry>) -> LensResult<(u16, bool)> {
        let Some(entry) = entry else {
            return Ok((1, false));
        };
        if entry.type_code != TIFF_TYPE_SHORT || entry.count != 1 {
            return Err(LensError::Format(
                "TIFF Orientation tag 0x0112 must be one TIFF SHORT".to_owned(),
            ));
        }
        let value = read_u16(
            self.byte_order,
            [entry.value_field[0], entry.value_field[1]],
        );
        if !(1..=8).contains(&value) {
            return Err(LensError::Format(
                "TIFF Orientation tag 0x0112 must have a value from 1 through 8".to_owned(),
            ));
        }
        Ok((value, true))
    }

    fn read_inline_slong(&self, entry: Option<&TiffEntry>, name: &str) -> LensResult<i32> {
        let Some(entry) = entry else {
            return Ok(0);
        };
        if entry.type_code != TIFF_TYPE_SLONG || entry.count != 1 {
            return Err(LensError::Format(format!(
                "Fuji {name} tag 0x{:04x} must be one TIFF SLONG",
                entry.tag
            )));
        }
        Ok(read_i32(self.byte_order, entry.value_field))
    }

    fn read_rationals(
        &mut self,
        entry: &TiffEntry,
        maximum_count: usize,
        name: &str,
    ) -> LensResult<Vec<SignedRational>> {
        if entry.type_code != TIFF_TYPE_SRATIONAL {
            return Err(LensError::Format(format!(
                "Fuji {name} tag 0x{:04x} must use TIFF SRATIONAL",
                entry.tag
            )));
        }
        let count = usize::try_from(entry.count)
            .map_err(|_| LensError::Format(format!("Fuji {name} count is too large")))?;
        if count == 0 || count > maximum_count {
            return Err(LensError::Format(format!(
                "Fuji {name} tag 0x{:04x} exceeds the safety limit",
                entry.tag
            )));
        }
        let bytes = count
            .checked_mul(8)
            .ok_or_else(|| LensError::Format(format!("Fuji {name} size overflows")))?;
        let data = self.read(u64::from(entry.value_or_offset), bytes, name)?;
        data.chunks_exact(8)
            .enumerate()
            .map(|(index, value)| {
                SignedRational::new(
                    read_i32(self.byte_order, value[0..4].try_into().expect("numerator")),
                    read_i32(
                        self.byte_order,
                        value[4..8].try_into().expect("denominator"),
                    ),
                )
                .map_err(|_| {
                    LensError::Format(format!(
                        "Fuji {name} tag 0x{:04x} rational {index} has a zero denominator",
                        entry.tag
                    ))
                })
            })
            .collect()
    }
}

fn unique_entry<'entries>(
    entries: &'entries [TiffEntry],
    tag: u16,
    name: &str,
) -> LensResult<Option<&'entries TiffEntry>> {
    let mut matches = entries.iter().filter(|entry| entry.tag == tag);
    let first = matches.next();
    if matches.next().is_some() {
        return Err(LensError::Format(format!(
            "Fuji embedded TIFF contains duplicate {name} tag 0x{tag:04x}"
        )));
    }
    Ok(first)
}

fn read_distortion_table(
    reader: &mut BoundedTiffReader<'_>,
    entry: &TiffEntry,
) -> LensResult<FujiDistortionTable> {
    let values = reader.read_rationals(
        entry,
        2 * MAX_GEOMETRY_NODES + 1,
        "GeometricDistortionParams",
    )?;
    if values.len() < 1 + 2 * MIN_GEOMETRY_NODES || values.len() % 2 == 0 {
        return Err(LensError::Format(
            "Fuji GeometricDistortionParams must contain one header and matching radius/distortion arrays"
                .to_owned(),
        ));
    }
    let count = (values.len() - 1) / 2;
    FujiDistortionTable::new(
        values[0],
        values[1..1 + count].to_vec(),
        values[1 + count..].to_vec(),
    )
}

fn read_chromatic_table(
    reader: &mut BoundedTiffReader<'_>,
    entry: &TiffEntry,
) -> LensResult<FujiChromaticAberrationTable> {
    let values = reader.read_rationals(
        entry,
        3 * MAX_GEOMETRY_NODES + 2,
        "ChromaticAberrationParams",
    )?;
    if values.len() < 2 + 3 * MIN_GEOMETRY_NODES || (values.len() - 2) % 3 != 0 {
        return Err(LensError::Format(
            "Fuji ChromaticAberrationParams must contain a header, matching radius/red/blue arrays, and a trailing header"
                .to_owned(),
        ));
    }
    let count = (values.len() - 2) / 3;
    FujiChromaticAberrationTable::new(
        values[0],
        values[1..1 + count].to_vec(),
        values[1 + count..1 + 2 * count].to_vec(),
        values[1 + 2 * count..1 + 3 * count].to_vec(),
        *values.last().expect("validated nonempty table"),
    )
}

fn read_vignette_model(
    reader: &mut BoundedTiffReader<'_>,
    entry: &TiffEntry,
    center: [i32; 2],
    active_size: ImageSize,
    tiff_orientation: u16,
) -> LensResult<FujiVignetteModel> {
    let values = reader.read_rationals(entry, 2 * MAX_VIGNETTE_NODES + 1, "VignettingParams")?;
    if values.len() < 3 || values.len() % 2 == 0 {
        return Err(LensError::Format(
            "Fuji VignettingParams must contain one header and matching radius/transmission arrays"
                .to_owned(),
        ));
    }
    let count = (values.len() - 1) / 2;
    let header = values[0];
    if header.numerator() <= 0 || header.denominator() != count as i32 {
        return Err(LensError::Format(
            "Fuji VignettingParams header denominator does not match its node count".to_owned(),
        ));
    }
    FujiVignetteModel::new(
        header.numerator(),
        values[1..1 + count].to_vec(),
        values[1 + count..].to_vec(),
        center,
        [active_size.width, active_size.height],
        tiff_orientation,
    )
}

const fn read_u16(order: ByteOrder, bytes: [u8; 2]) -> u16 {
    match order {
        ByteOrder::Little => u16::from_le_bytes(bytes),
        ByteOrder::Big => u16::from_be_bytes(bytes),
    }
}

const fn read_u32(order: ByteOrder, bytes: [u8; 4]) -> u32 {
    match order {
        ByteOrder::Little => u32::from_le_bytes(bytes),
        ByteOrder::Big => u32::from_be_bytes(bytes),
    }
}

const fn read_i32(order: ByteOrder, bytes: [u8; 4]) -> i32 {
    match order {
        ByteOrder::Little => i32::from_le_bytes(bytes),
        ByteOrder::Big => i32::from_be_bytes(bytes),
    }
}
