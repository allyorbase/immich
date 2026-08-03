//! Durable little-endian RGB f32 cache for the bounded color-noise stage.

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use crate::pipeline::{CacheRowSource, PipelineIoError};

use super::{NoiseError, NoiseResult, CHANNELS};

const MAGIC: [u8; 8] = *b"FUJINR1\0";
const VERSION: u32 = 1;
const HEADER_BYTES: u64 = 64;
const ENCODE_BUFFER_BYTES: usize = 16 * 1024;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ColorNoiseCacheInfo {
    pub width: u32,
    pub height: u32,
    pub camera_iso_speed: Option<u32>,
    pub chroma_strength: f32,
}

impl ColorNoiseCacheInfo {
    fn validate(self) -> NoiseResult<Self> {
        if self.width == 0 || self.height == 0 || !self.chroma_strength.is_finite() {
            return Err(NoiseError::InvalidCache(
                "color-noise cache dimensions must be nonzero and strength finite".to_owned(),
            ));
        }
        let _ = self.payload_bytes()?;
        Ok(self)
    }

    fn row_samples(self) -> NoiseResult<usize> {
        (self.width as usize)
            .checked_mul(CHANNELS)
            .ok_or(NoiseError::ImageTooLarge)
    }

    fn sample_count(self) -> NoiseResult<u64> {
        u64::from(self.width)
            .checked_mul(u64::from(self.height))
            .and_then(|pixels| pixels.checked_mul(CHANNELS as u64))
            .ok_or(NoiseError::ImageTooLarge)
    }

    fn payload_bytes(self) -> NoiseResult<u64> {
        self.sample_count()?
            .checked_mul(std::mem::size_of::<f32>() as u64)
            .ok_or(NoiseError::ImageTooLarge)
    }
}

/// Rewindable file-backed output of the default color-noise stage.
///
/// The cache owns no image-sized memory. `read_rows` decodes only the range
/// requested by the downstream tile pipeline.
#[derive(Debug)]
pub struct ColorNoiseCache {
    file: File,
    path: PathBuf,
    info: ColorNoiseCacheInfo,
}

impl ColorNoiseCache {
    pub fn open(path: &Path) -> NoiseResult<Self> {
        let metadata = fs::symlink_metadata(path)?;
        if metadata.file_type().is_symlink() || !metadata.is_file() {
            return Err(NoiseError::InvalidCache(format!(
                "color-noise cache {} must be a regular non-symlink file",
                path.display()
            )));
        }
        let path = fs::canonicalize(path)?;
        let mut file = OpenOptions::new().read(true).open(&path)?;
        let info = read_header(&mut file)?;
        let expected_bytes = HEADER_BYTES
            .checked_add(info.payload_bytes()?)
            .ok_or(NoiseError::ImageTooLarge)?;
        if metadata.len() != expected_bytes {
            return Err(NoiseError::InvalidCache(format!(
                "color-noise cache length is {}; expected {expected_bytes}",
                metadata.len()
            )));
        }
        Ok(Self { file, path, info })
    }

    pub const fn info(&self) -> ColorNoiseCacheInfo {
        self.info
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn storage_bytes(&self) -> NoiseResult<u64> {
        HEADER_BYTES
            .checked_add(self.info.payload_bytes()?)
            .ok_or(NoiseError::ImageTooLarge)
    }

    fn read_rows_inner(
        &mut self,
        first_row: u32,
        row_count: u32,
        destination: &mut Vec<f32>,
    ) -> NoiseResult<()> {
        if row_count == 0
            || first_row >= self.info.height
            || row_count > self.info.height - first_row
        {
            return Err(NoiseError::InvalidCache(format!(
                "color-noise cache row range [{first_row}, {}) exceeds height {}",
                first_row.saturating_add(row_count),
                self.info.height
            )));
        }
        let row_samples = self.info.row_samples()?;
        let sample_count = row_samples
            .checked_mul(row_count as usize)
            .ok_or(NoiseError::ImageTooLarge)?;
        destination.resize(sample_count, 0.0);
        let byte_offset = u64::from(first_row)
            .checked_mul(row_samples as u64)
            .and_then(|value| value.checked_mul(std::mem::size_of::<f32>() as u64))
            .and_then(|value| value.checked_add(HEADER_BYTES))
            .ok_or(NoiseError::ImageTooLarge)?;
        self.file.seek(SeekFrom::Start(byte_offset))?;
        let mut encoded = [0_u8; ENCODE_BUFFER_BYTES];
        for chunk in destination.chunks_mut(encoded.len() / 4) {
            let byte_count = chunk
                .len()
                .checked_mul(4)
                .ok_or(NoiseError::ImageTooLarge)?;
            self.file.read_exact(&mut encoded[..byte_count])?;
            for (value, bytes) in chunk.iter_mut().zip(encoded.chunks_exact(4)) {
                *value = f32::from_bits(u32::from_le_bytes(
                    bytes.try_into().expect("four-byte float encoding"),
                ));
            }
        }
        if destination.iter().any(|value| !value.is_finite()) {
            return Err(NoiseError::InvalidCache(
                "color-noise cache contains non-finite samples".to_owned(),
            ));
        }
        Ok(())
    }
}

impl CacheRowSource for ColorNoiseCache {
    fn dimensions(&self) -> [u32; 2] {
        [self.info.width, self.info.height]
    }

    fn read_rows(
        &mut self,
        first_row: u32,
        row_count: u32,
        destination: &mut Vec<f32>,
    ) -> Result<(), PipelineIoError> {
        self.read_rows_inner(first_row, row_count, destination)
            .map_err(|error| PipelineIoError::new(error.to_string()))
    }
}

pub(super) struct ColorNoiseCacheWriter {
    file: Option<File>,
    path: PathBuf,
    info: ColorNoiseCacheInfo,
    written_samples: u64,
    finished: bool,
}

impl ColorNoiseCacheWriter {
    pub(super) fn create(path: &Path, info: ColorNoiseCacheInfo) -> NoiseResult<Self> {
        let info = info.validate()?;
        validate_destination(path)?;
        let parent = path
            .parent()
            .filter(|candidate| !candidate.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let parent = fs::canonicalize(parent)?;
        let file_name = path.file_name().ok_or_else(|| {
            NoiseError::InvalidCache("color-noise cache path has no file name".to_owned())
        })?;
        let path = parent.join(file_name);
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)?;
        write_header(&mut file, info)?;
        Ok(Self {
            file: Some(file),
            path,
            info,
            written_samples: 0,
            finished: false,
        })
    }

    pub(super) fn write_rows(&mut self, rows: &[f32]) -> NoiseResult<()> {
        let row_samples = self.info.row_samples()?;
        if rows.is_empty() || rows.len() % row_samples != 0 {
            return Err(NoiseError::InvalidCache(format!(
                "color-noise cache write must contain complete rows of {row_samples} samples"
            )));
        }
        if rows.iter().any(|value| !value.is_finite()) {
            return Err(NoiseError::InvalidCache(
                "color-noise cache refuses non-finite samples".to_owned(),
            ));
        }
        let next = self
            .written_samples
            .checked_add(rows.len() as u64)
            .ok_or(NoiseError::ImageTooLarge)?;
        if next > self.info.sample_count()? {
            return Err(NoiseError::InvalidCache(
                "color-noise cache write exceeds declared image".to_owned(),
            ));
        }
        let file = self.file.as_mut().expect("writer owns file until finish");
        let mut encoded = [0_u8; ENCODE_BUFFER_BYTES];
        for chunk in rows.chunks(encoded.len() / 4) {
            for (bytes, value) in encoded.chunks_exact_mut(4).zip(chunk) {
                bytes.copy_from_slice(&value.to_bits().to_le_bytes());
            }
            file.write_all(&encoded[..chunk.len() * 4])?;
        }
        self.written_samples = next;
        Ok(())
    }

    pub(super) fn finish(mut self) -> NoiseResult<ColorNoiseCache> {
        let expected = self.info.sample_count()?;
        if self.written_samples != expected {
            return Err(NoiseError::InvalidCache(format!(
                "color-noise cache contains {} samples; expected {expected}",
                self.written_samples
            )));
        }
        let mut file = self.file.take().expect("writer owns file until finish");
        file.flush()?;
        file.sync_all()?;
        drop(file);
        self.finished = true;
        ColorNoiseCache::open(&self.path)
    }
}

impl Drop for ColorNoiseCacheWriter {
    fn drop(&mut self) {
        if !self.finished {
            let _ = self.file.take();
            let _ = fs::remove_file(&self.path);
        }
    }
}

fn validate_destination(path: &Path) -> NoiseResult<()> {
    match fs::symlink_metadata(path) {
        Ok(_) => {
            return Err(NoiseError::InvalidCache(format!(
                "color-noise cache destination {} already exists",
                path.display()
            )))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    let parent = path
        .parent()
        .filter(|candidate| !candidate.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let metadata = fs::symlink_metadata(parent)?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(NoiseError::InvalidCache(
            "color-noise cache parent must be a non-symlink directory".to_owned(),
        ));
    }
    Ok(())
}

fn write_header(file: &mut File, info: ColorNoiseCacheInfo) -> NoiseResult<()> {
    let mut header = [0_u8; HEADER_BYTES as usize];
    header[0..8].copy_from_slice(&MAGIC);
    header[8..12].copy_from_slice(&VERSION.to_le_bytes());
    header[12..16].copy_from_slice(&(HEADER_BYTES as u32).to_le_bytes());
    header[16..20].copy_from_slice(&info.width.to_le_bytes());
    header[20..24].copy_from_slice(&info.height.to_le_bytes());
    header[24..28].copy_from_slice(&(CHANNELS as u32).to_le_bytes());
    header[28..32].copy_from_slice(&info.camera_iso_speed.unwrap_or(0).to_le_bytes());
    header[32..36].copy_from_slice(&info.chroma_strength.to_bits().to_le_bytes());
    header[40..48].copy_from_slice(&info.payload_bytes()?.to_le_bytes());
    file.write_all(&header)?;
    Ok(())
}

fn read_header(file: &mut File) -> NoiseResult<ColorNoiseCacheInfo> {
    let mut header = [0_u8; HEADER_BYTES as usize];
    file.seek(SeekFrom::Start(0))?;
    file.read_exact(&mut header)?;
    let version = u32::from_le_bytes(header[8..12].try_into().expect("version"));
    let header_bytes = u32::from_le_bytes(header[12..16].try_into().expect("header length"));
    let channels = u32::from_le_bytes(header[24..28].try_into().expect("channels"));
    if header[0..8] != MAGIC
        || version != VERSION
        || header_bytes != HEADER_BYTES as u32
        || channels != CHANNELS as u32
    {
        return Err(NoiseError::InvalidCache(
            "unsupported color-noise f32 cache header".to_owned(),
        ));
    }
    let iso = u32::from_le_bytes(header[28..32].try_into().expect("ISO"));
    let info = ColorNoiseCacheInfo {
        width: u32::from_le_bytes(header[16..20].try_into().expect("width")),
        height: u32::from_le_bytes(header[20..24].try_into().expect("height")),
        camera_iso_speed: (iso > 0).then_some(iso),
        chroma_strength: f32::from_bits(u32::from_le_bytes(
            header[32..36].try_into().expect("strength"),
        )),
    }
    .validate()?;
    let declared_payload = u64::from_le_bytes(header[40..48].try_into().expect("payload length"));
    if declared_payload != info.payload_bytes()? {
        return Err(NoiseError::InvalidCache(
            "color-noise cache payload disagrees with dimensions".to_owned(),
        ));
    }
    Ok(info)
}
