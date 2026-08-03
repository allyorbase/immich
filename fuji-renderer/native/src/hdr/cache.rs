use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use crate::pipeline::{CacheRowSource, PipelineIoError};

use super::types::{HdrCancellation, HdrError, HdrResult};

const MAGIC: [u8; 8] = *b"FUJIF32\0";
const VERSION: u32 = 1;
pub(crate) const HEADER_BYTES: u64 = 64;
const MATERIALIZE_ROWS: u32 = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum FrameChannels {
    Signal = 1,
    Rgb = 3,
}

impl FrameChannels {
    fn from_u32(value: u32) -> HdrResult<Self> {
        match value {
            1 => Ok(Self::Signal),
            3 => Ok(Self::Rgb),
            _ => Err(HdrError::InvalidCache(format!(
                "unsupported HDR cache channel count {value}"
            ))),
        }
    }

    pub const fn count(self) -> usize {
        self as usize
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FloatFrameInfo {
    pub width: u32,
    pub height: u32,
    pub channels: FrameChannels,
    pub frame_index: u32,
    pub exposure_ev: f64,
}

impl FloatFrameInfo {
    pub fn row_samples(self) -> HdrResult<usize> {
        (self.width as usize)
            .checked_mul(self.channels.count())
            .ok_or_else(|| HdrError::InvalidCache("HDR cache row size overflows".to_owned()))
    }

    pub fn sample_count(self) -> HdrResult<u64> {
        u64::from(self.width)
            .checked_mul(u64::from(self.height))
            .and_then(|pixels| pixels.checked_mul(self.channels.count() as u64))
            .ok_or_else(|| HdrError::InvalidCache("HDR cache sample count overflows".to_owned()))
    }

    pub fn payload_bytes(self) -> HdrResult<u64> {
        self.sample_count()?
            .checked_mul(4)
            .ok_or_else(|| HdrError::InvalidCache("HDR cache byte length overflows".to_owned()))
    }
}

#[derive(Debug)]
pub struct FloatFrameWriter {
    file: Option<File>,
    path: PathBuf,
    info: FloatFrameInfo,
    written_samples: u64,
    finished: bool,
}

impl FloatFrameWriter {
    pub fn create(path: &Path, info: FloatFrameInfo) -> HdrResult<Self> {
        validate_info(info)?;
        validate_destination(path)?;
        let mut file = OpenOptions::new().write(true).create_new(true).open(path)?;
        write_header(&mut file, info)?;
        Ok(Self {
            file: Some(file),
            path: path.to_owned(),
            info,
            written_samples: 0,
            finished: false,
        })
    }

    pub const fn info(&self) -> FloatFrameInfo {
        self.info
    }

    pub fn write_rows(&mut self, rows: &[f32]) -> HdrResult<()> {
        let row_samples = self.info.row_samples()?;
        if rows.is_empty() || rows.len() % row_samples != 0 {
            return Err(HdrError::InvalidCache(format!(
                "HDR cache write must contain complete rows of {row_samples} samples"
            )));
        }
        if rows.iter().any(|value| !value.is_finite()) {
            return Err(HdrError::InvalidInput(
                "HDR cache refuses non-finite float samples".to_owned(),
            ));
        }
        let next = self
            .written_samples
            .checked_add(rows.len() as u64)
            .ok_or_else(|| {
                HdrError::InvalidCache("HDR written sample count overflows".to_owned())
            })?;
        if next > self.info.sample_count()? {
            return Err(HdrError::InvalidCache(
                "HDR cache write exceeds declared image".to_owned(),
            ));
        }
        let file = self.file.as_mut().expect("writer owns file until finish");
        let mut encoded = [0_u8; 16 * 1024];
        for chunk in rows.chunks(encoded.len() / 4) {
            for (bytes, value) in encoded.chunks_exact_mut(4).zip(chunk) {
                bytes.copy_from_slice(&value.to_bits().to_le_bytes());
            }
            file.write_all(&encoded[..chunk.len() * 4])?;
        }
        self.written_samples = next;
        Ok(())
    }

    pub fn finish(mut self) -> HdrResult<FloatFrameReader> {
        let expected = self.info.sample_count()?;
        if self.written_samples != expected {
            return Err(HdrError::InvalidCache(format!(
                "HDR cache contains {} samples; expected {expected}",
                self.written_samples
            )));
        }
        let file = self.file.take().expect("writer owns file until finish");
        file.sync_all()?;
        drop(file);
        self.finished = true;
        FloatFrameReader::open(&self.path)
    }
}

impl Drop for FloatFrameWriter {
    fn drop(&mut self) {
        if !self.finished {
            let _ = self.file.take();
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

#[derive(Debug)]
pub struct FloatFrameReader {
    file: File,
    path: PathBuf,
    info: FloatFrameInfo,
}

impl FloatFrameReader {
    pub fn open(path: &Path) -> HdrResult<Self> {
        let metadata = std::fs::symlink_metadata(path)?;
        if metadata.file_type().is_symlink() || !metadata.is_file() {
            return Err(HdrError::InvalidCache(
                "HDR cache must be a regular non-symlink file".to_owned(),
            ));
        }
        let mut file = OpenOptions::new().read(true).open(path)?;
        let info = read_header(&mut file)?;
        let expected = HEADER_BYTES
            .checked_add(info.payload_bytes()?)
            .ok_or_else(|| HdrError::InvalidCache("HDR cache file length overflows".to_owned()))?;
        if metadata.len() != expected {
            return Err(HdrError::InvalidCache(format!(
                "HDR cache length is {}; expected {expected}",
                metadata.len()
            )));
        }
        Ok(Self {
            file,
            path: path.to_owned(),
            info,
        })
    }

    pub const fn info(&self) -> FloatFrameInfo {
        self.info
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub const fn payload_offset(&self) -> u64 {
        HEADER_BYTES
    }

    pub fn storage_bytes(&self) -> HdrResult<u64> {
        HEADER_BYTES
            .checked_add(self.info.payload_bytes()?)
            .ok_or_else(|| HdrError::InvalidCache("HDR storage size overflows".to_owned()))
    }

    pub fn read_rows(
        &mut self,
        first_row: u32,
        row_count: u32,
        destination: &mut Vec<f32>,
    ) -> HdrResult<()> {
        if row_count == 0
            || first_row >= self.info.height
            || row_count > self.info.height - first_row
        {
            return Err(HdrError::InvalidCache(format!(
                "HDR row range [{first_row}, {}) exceeds height {}",
                first_row.saturating_add(row_count),
                self.info.height
            )));
        }
        let row_samples = self.info.row_samples()?;
        let samples = row_samples
            .checked_mul(row_count as usize)
            .ok_or_else(|| HdrError::InvalidCache("HDR tile size overflows".to_owned()))?;
        destination.resize(samples, 0.0);
        let offset = HEADER_BYTES
            .checked_add(
                u64::from(first_row)
                    .checked_mul(row_samples as u64)
                    .and_then(|value| value.checked_mul(4))
                    .ok_or_else(|| HdrError::InvalidCache("HDR row offset overflows".to_owned()))?,
            )
            .ok_or_else(|| HdrError::InvalidCache("HDR file offset overflows".to_owned()))?;
        self.file.seek(SeekFrom::Start(offset))?;
        let mut encoded = [0_u8; 16 * 1024];
        for chunk in destination.chunks_mut(encoded.len() / 4) {
            let bytes = chunk.len() * 4;
            self.file.read_exact(&mut encoded[..bytes])?;
            for (value, source) in chunk.iter_mut().zip(encoded.chunks_exact(4)) {
                *value = f32::from_bits(u32::from_le_bytes(
                    source.try_into().expect("four-byte float encoding"),
                ));
            }
        }
        if destination.iter().any(|value| !value.is_finite()) {
            return Err(HdrError::InvalidCache(
                "HDR cache contains non-finite samples".to_owned(),
            ));
        }
        Ok(())
    }
}

impl CacheRowSource for FloatFrameReader {
    fn dimensions(&self) -> [u32; 2] {
        [self.info.width, self.info.height]
    }

    fn read_rows(
        &mut self,
        first_row: u32,
        row_count: u32,
        destination: &mut Vec<f32>,
    ) -> Result<(), PipelineIoError> {
        if self.info.channels != FrameChannels::Rgb {
            return Err(PipelineIoError::new(
                "scalar HDR signal cache cannot act as an RGB source",
            ));
        }
        Self::read_rows(self, first_row, row_count, destination)
            .map_err(|error| PipelineIoError::new(error.to_string()))
    }
}

/// Materialize any prepared linear-ProPhoto row source into the strict f32
/// cache format required by mapped OpenCV operations. This is one sequential
/// pass and retains at most 64 RGB rows in anonymous memory.
pub fn materialize_rgb_source<Source, Cancellation>(
    source: &mut Source,
    destination: &Path,
    frame_index: u32,
    exposure_ev: f64,
    cancellation: &Cancellation,
) -> HdrResult<(FloatFrameReader, usize)>
where
    Source: CacheRowSource,
    Cancellation: HdrCancellation,
{
    let [width, height] = source.dimensions();
    let info = FloatFrameInfo {
        width,
        height,
        channels: FrameChannels::Rgb,
        frame_index,
        exposure_ev,
    };
    validate_info(info)?;
    let mut writer = FloatFrameWriter::create(destination, info)?;
    let mut rows = Vec::new();
    let mut first_row = 0_u32;
    while first_row < height {
        if cancellation.is_cancelled() {
            return Err(HdrError::Cancelled);
        }
        let row_count = MATERIALIZE_ROWS.min(height - first_row);
        source
            .read_rows(first_row, row_count, &mut rows)
            .map_err(|error| {
                HdrError::InvalidInput(format!("cannot materialize HDR source: {error}"))
            })?;
        let expected = (width as usize)
            .checked_mul(row_count as usize)
            .and_then(|pixels| pixels.checked_mul(3))
            .ok_or_else(|| HdrError::InvalidInput("HDR source tile size overflows".to_owned()))?;
        if rows.len() != expected || rows.iter().any(|value| !value.is_finite()) {
            return Err(HdrError::InvalidInput(
                "HDR source returned an invalid finite RGB tile".to_owned(),
            ));
        }
        writer.write_rows(&rows)?;
        first_row += row_count;
    }
    let peak_bytes = (width as usize)
        .checked_mul(MATERIALIZE_ROWS.min(height) as usize)
        .and_then(|pixels| pixels.checked_mul(3))
        .and_then(|samples| samples.checked_mul(std::mem::size_of::<f32>()))
        .ok_or_else(|| HdrError::InvalidInput("HDR source scratch size overflows".to_owned()))?;
    Ok((writer.finish()?, peak_bytes))
}

fn validate_info(info: FloatFrameInfo) -> HdrResult<()> {
    if info.width == 0 || info.height == 0 || !info.exposure_ev.is_finite() {
        return Err(HdrError::InvalidCache(
            "HDR cache dimensions and exposure must be finite/nonzero".to_owned(),
        ));
    }
    let _ = info.payload_bytes()?;
    Ok(())
}

fn validate_destination(path: &Path) -> HdrResult<()> {
    if path.exists() {
        return Err(HdrError::InvalidCache(
            "HDR cache destination already exists".to_owned(),
        ));
    }
    let parent = path
        .parent()
        .ok_or_else(|| HdrError::InvalidCache("HDR cache path has no parent".to_owned()))?;
    let metadata = std::fs::symlink_metadata(parent)?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(HdrError::InvalidCache(
            "HDR cache parent must be a non-symlink directory".to_owned(),
        ));
    }
    Ok(())
}

fn write_header(file: &mut File, info: FloatFrameInfo) -> HdrResult<()> {
    let mut header = [0_u8; HEADER_BYTES as usize];
    header[0..8].copy_from_slice(&MAGIC);
    header[8..12].copy_from_slice(&VERSION.to_le_bytes());
    header[12..16].copy_from_slice(&(HEADER_BYTES as u32).to_le_bytes());
    header[16..20].copy_from_slice(&info.width.to_le_bytes());
    header[20..24].copy_from_slice(&info.height.to_le_bytes());
    header[24..28].copy_from_slice(&(info.channels as u32).to_le_bytes());
    header[28..32].copy_from_slice(&info.frame_index.to_le_bytes());
    header[32..40].copy_from_slice(&info.payload_bytes()?.to_le_bytes());
    header[40..48].copy_from_slice(&info.exposure_ev.to_bits().to_le_bytes());
    file.write_all(&header)?;
    Ok(())
}

fn read_header(file: &mut File) -> HdrResult<FloatFrameInfo> {
    let mut header = [0_u8; HEADER_BYTES as usize];
    file.seek(SeekFrom::Start(0))?;
    file.read_exact(&mut header)?;
    if header[0..8] != MAGIC
        || u32::from_le_bytes(header[8..12].try_into().expect("version")) != VERSION
        || u32::from_le_bytes(header[12..16].try_into().expect("header length"))
            != HEADER_BYTES as u32
    {
        return Err(HdrError::InvalidCache(
            "unsupported HDR float-cache header".to_owned(),
        ));
    }
    let info = FloatFrameInfo {
        width: u32::from_le_bytes(header[16..20].try_into().expect("width")),
        height: u32::from_le_bytes(header[20..24].try_into().expect("height")),
        channels: FrameChannels::from_u32(u32::from_le_bytes(
            header[24..28].try_into().expect("channels"),
        ))?,
        frame_index: u32::from_le_bytes(header[28..32].try_into().expect("frame index")),
        exposure_ev: f64::from_bits(u64::from_le_bytes(
            header[40..48].try_into().expect("exposure"),
        )),
    };
    validate_info(info)?;
    let declared_payload = u64::from_le_bytes(header[32..40].try_into().expect("payload"));
    if declared_payload != info.payload_bytes()? {
        return Err(HdrError::InvalidCache(
            "HDR cache payload length disagrees with dimensions".to_owned(),
        ));
    }
    Ok(info)
}
