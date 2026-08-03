//! Bounded ISO extraction from a RAF embedded-JPEG EXIF segment.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use crate::raf::Region;

const EXIF_HEADER: &[u8; 6] = b"Exif\0\0";
const TAG_EXIF_IFD: u16 = 0x8769;
const TAG_ISO_SPEED: u16 = 0x8827;

/// Match the Python renderer's forgiving ISO lookup: malformed/missing EXIF
/// disables the optional stage instead of failing the complete render.
pub fn camera_iso_speed(path: &Path, jpeg: Region) -> Option<u32> {
    camera_iso_speed_result(path, jpeg).ok().flatten()
}

fn camera_iso_speed_result(path: &Path, jpeg: Region) -> std::io::Result<Option<u32>> {
    if jpeg.length < 4 {
        return Ok(None);
    }
    let mut source = File::open(path)?;
    let file_length = source.metadata()?.len();
    let Some(jpeg_end) = jpeg.offset.checked_add(jpeg.length) else {
        return Ok(None);
    };
    if jpeg_end > file_length {
        return Ok(None);
    }
    source.seek(SeekFrom::Start(jpeg.offset))?;
    if read_u8(&mut source)? != 0xff || read_u8(&mut source)? != 0xd8 {
        return Ok(None);
    }
    let mut position = jpeg.offset + 2;
    while position + 2 <= jpeg_end {
        let mut prefix = read_u8(&mut source)?;
        position += 1;
        while prefix != 0xff {
            if position >= jpeg_end {
                return Ok(None);
            }
            prefix = read_u8(&mut source)?;
            position += 1;
        }
        let mut marker = read_u8(&mut source)?;
        position += 1;
        while marker == 0xff {
            if position >= jpeg_end {
                return Ok(None);
            }
            marker = read_u8(&mut source)?;
            position += 1;
        }
        if marker == 0xd9 || marker == 0xda {
            return Ok(None);
        }
        if marker == 0x01 || (0xd0..=0xd8).contains(&marker) {
            continue;
        }
        if position + 2 > jpeg_end {
            return Ok(None);
        }
        let segment_length = read_be_u16(&mut source)? as u64;
        position += 2;
        if segment_length < 2 {
            return Ok(None);
        }
        let payload_length = segment_length - 2;
        let Some(segment_end) = position.checked_add(payload_length) else {
            return Ok(None);
        };
        if segment_end > jpeg_end || payload_length > u16::MAX as u64 {
            return Ok(None);
        }
        if marker == 0xe1 {
            let mut payload = vec![0_u8; payload_length as usize];
            source.read_exact(&mut payload)?;
            if let Some(iso) = parse_exif_iso(&payload) {
                return Ok(Some(iso));
            }
        } else {
            source.seek(SeekFrom::Current(payload_length as i64))?;
        }
        position = segment_end;
    }
    Ok(None)
}

fn parse_exif_iso(payload: &[u8]) -> Option<u32> {
    let tiff = payload.strip_prefix(EXIF_HEADER)?;
    let order = ByteOrder::parse(tiff)?;
    if order.u16(tiff, 2)? != 42 {
        return None;
    }
    let ifd0 = order.u32(tiff, 4)? as usize;
    let exif_ifd = find_tag(tiff, order, ifd0, TAG_EXIF_IFD)?;
    if exif_ifd.kind != 4 || exif_ifd.count == 0 {
        return None;
    }
    let exif_offset = first_unsigned(tiff, order, exif_ifd)? as usize;
    let iso = find_tag(tiff, order, exif_offset, TAG_ISO_SPEED)?;
    let value = first_unsigned(tiff, order, iso)?;
    (value > 0).then_some(value)
}

#[derive(Clone, Copy)]
enum ByteOrder {
    Little,
    Big,
}

impl ByteOrder {
    fn parse(tiff: &[u8]) -> Option<Self> {
        match tiff.get(..2)? {
            b"II" => Some(Self::Little),
            b"MM" => Some(Self::Big),
            _ => None,
        }
    }

    fn u16(self, bytes: &[u8], offset: usize) -> Option<u16> {
        let value: [u8; 2] = bytes.get(offset..offset.checked_add(2)?)?.try_into().ok()?;
        Some(match self {
            Self::Little => u16::from_le_bytes(value),
            Self::Big => u16::from_be_bytes(value),
        })
    }

    fn u32(self, bytes: &[u8], offset: usize) -> Option<u32> {
        let value: [u8; 4] = bytes.get(offset..offset.checked_add(4)?)?.try_into().ok()?;
        Some(match self {
            Self::Little => u32::from_le_bytes(value),
            Self::Big => u32::from_be_bytes(value),
        })
    }
}

#[derive(Clone, Copy)]
struct IfdEntry {
    offset: usize,
    kind: u16,
    count: u32,
}

fn find_tag(tiff: &[u8], order: ByteOrder, ifd: usize, tag: u16) -> Option<IfdEntry> {
    let count = order.u16(tiff, ifd)? as usize;
    let entries = ifd.checked_add(2)?;
    let entries_end = entries.checked_add(count.checked_mul(12)?)?;
    if entries_end > tiff.len() {
        return None;
    }
    for index in 0..count {
        let offset = entries + index * 12;
        if order.u16(tiff, offset)? == tag {
            return Some(IfdEntry {
                offset,
                kind: order.u16(tiff, offset + 2)?,
                count: order.u32(tiff, offset + 4)?,
            });
        }
    }
    None
}

fn first_unsigned(tiff: &[u8], order: ByteOrder, entry: IfdEntry) -> Option<u32> {
    let element_size = match entry.kind {
        1 => 1_usize,
        3 => 2,
        4 => 4,
        _ => return None,
    };
    if entry.count == 0 {
        return None;
    }
    let byte_count = element_size.checked_mul(entry.count as usize)?;
    let value_field = entry.offset.checked_add(8)?;
    let value_offset = if byte_count <= 4 {
        value_field
    } else {
        order.u32(tiff, value_field)? as usize
    };
    match entry.kind {
        1 => Some(u32::from(*tiff.get(value_offset)?)),
        3 => Some(u32::from(order.u16(tiff, value_offset)?)),
        4 => order.u32(tiff, value_offset),
        _ => None,
    }
}

fn read_u8(source: &mut File) -> std::io::Result<u8> {
    let mut value = [0_u8; 1];
    source.read_exact(&mut value)?;
    Ok(value[0])
}

fn read_be_u16(source: &mut File) -> std::io::Result<u16> {
    let mut value = [0_u8; 2];
    source.read_exact(&mut value)?;
    Ok(u16::from_be_bytes(value))
}

#[cfg(test)]
mod tests {
    use std::env;
    use std::fs;
    use std::path::PathBuf;

    use tempfile::tempdir;

    use super::*;

    #[test]
    fn extracts_short_iso_from_little_endian_exif() {
        let jpeg = synthetic_jpeg(640, ByteOrder::Little);
        let temporary = tempdir().unwrap();
        let path = temporary.path().join("fixture.raf");
        let mut file = vec![0xaa; 37];
        file.extend_from_slice(&jpeg);
        fs::write(&path, file).unwrap();
        assert_eq!(
            camera_iso_speed(
                &path,
                Region {
                    offset: 37,
                    length: jpeg.len() as u64
                }
            ),
            Some(640)
        );
    }

    #[test]
    fn malformed_or_missing_exif_is_none() {
        let temporary = tempdir().unwrap();
        let path = temporary.path().join("fixture.raf");
        fs::write(&path, [0xff, 0xd8, 0xff, 0xd9]).unwrap();
        assert_eq!(
            camera_iso_speed(
                &path,
                Region {
                    offset: 0,
                    length: 4
                }
            ),
            None
        );
    }

    #[test]
    #[ignore = "requires an actual RAF path and expected ISO"]
    fn actual_raf_iso_matches_python_fixture() {
        let path = PathBuf::from(env::var("FUJI_NOISE_RAF").expect("RAF fixture path"));
        let expected = env::var("FUJI_NOISE_EXPECTED_ISO")
            .expect("expected ISO")
            .parse::<u32>()
            .expect("numeric expected ISO");
        let metadata = crate::raf::parse_raf_metadata(&path).unwrap();
        assert_eq!(camera_iso_speed(&path, metadata.jpeg), Some(expected));
    }

    fn synthetic_jpeg(iso: u16, order: ByteOrder) -> Vec<u8> {
        let mut tiff = vec![0_u8; 44];
        tiff[..2].copy_from_slice(match order {
            ByteOrder::Little => b"II",
            ByteOrder::Big => b"MM",
        });
        put_u16(&mut tiff, 2, 42, order);
        put_u32(&mut tiff, 4, 8, order);
        put_u16(&mut tiff, 8, 1, order);
        put_u16(&mut tiff, 10, TAG_EXIF_IFD, order);
        put_u16(&mut tiff, 12, 4, order);
        put_u32(&mut tiff, 14, 1, order);
        put_u32(&mut tiff, 18, 26, order);
        put_u16(&mut tiff, 26, 1, order);
        put_u16(&mut tiff, 28, TAG_ISO_SPEED, order);
        put_u16(&mut tiff, 30, 3, order);
        put_u32(&mut tiff, 32, 1, order);
        put_u16(&mut tiff, 36, iso, order);
        let mut payload = EXIF_HEADER.to_vec();
        payload.extend_from_slice(&tiff);
        let mut jpeg = vec![0xff, 0xd8, 0xff, 0xe1];
        jpeg.extend_from_slice(&((payload.len() + 2) as u16).to_be_bytes());
        jpeg.extend_from_slice(&payload);
        jpeg.extend_from_slice(&[0xff, 0xd9]);
        jpeg
    }

    fn put_u16(output: &mut [u8], offset: usize, value: u16, order: ByteOrder) {
        let bytes = match order {
            ByteOrder::Little => value.to_le_bytes(),
            ByteOrder::Big => value.to_be_bytes(),
        };
        output[offset..offset + 2].copy_from_slice(&bytes);
    }

    fn put_u32(output: &mut [u8], offset: usize, value: u32, order: ByteOrder) {
        let bytes = match order {
            ByteOrder::Little => value.to_le_bytes(),
            ByteOrder::Big => value.to_be_bytes(),
        };
        output[offset..offset + 4].copy_from_slice(&bytes);
    }
}
