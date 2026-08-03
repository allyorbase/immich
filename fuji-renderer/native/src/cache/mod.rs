//! Persistent, bounded-memory decoded-preview cache.
//!
//! Cache payloads are streamed as interleaved little-endian RGB16 rows. The
//! reader uses positioned row reads, so neither a preview nor a future
//! full-resolution scratch image must be copied into one anonymous allocation.

use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};
use uuid::Uuid;

const MAGIC: [u8; 8] = *b"FUJIRGB1";
const FORMAT_VERSION: u32 = 1;
const HEADER_LENGTH: u32 = 80;
const CHANNELS: u16 = 3;
const SAMPLE_BITS: u16 = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum CacheColorSpace {
    CameraLinear = 1,
    LinearProphotoD50 = 2,
}

impl CacheColorSpace {
    fn from_code(code: u32) -> Result<Self, CacheError> {
        match code {
            1 => Ok(Self::CameraLinear),
            2 => Ok(Self::LinearProphotoD50),
            _ => Err(CacheError::InvalidHeader(format!(
                "unsupported cache color-space code {code}"
            ))),
        }
    }
}

/// Every setting which changes pixels before the cached checkpoint.
#[derive(Debug, Clone, Copy)]
pub struct CacheIdentity<'a> {
    pub source_checksum: &'a str,
    pub camera_model: &'a str,
    pub raw_width: u32,
    pub raw_height: u32,
    pub active_left: u32,
    pub active_top: u32,
    pub active_width: u32,
    pub active_height: u32,
    pub max_long_edge: u32,
    pub decoder_fingerprint: &'a str,
    pub algorithm_version: &'a str,
    pub lens_policy_version: &'a str,
    pub preserve_highlight_headroom: bool,
    pub color_space: CacheColorSpace,
}

impl CacheIdentity<'_> {
    pub fn key(self) -> Result<CacheKey, CacheError> {
        if !matches!(self.source_checksum.len(), 40 | 64)
            || !self
                .source_checksum
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        {
            return Err(CacheError::InvalidIdentity(
                "source checksum must be 40 or 64 lowercase hexadecimal characters".to_owned(),
            ));
        }
        for (name, value) in [
            ("camera model", self.camera_model),
            ("decoder fingerprint", self.decoder_fingerprint),
            ("algorithm version", self.algorithm_version),
            ("lens policy version", self.lens_policy_version),
        ] {
            if value.is_empty() || value.len() > 512 {
                return Err(CacheError::InvalidIdentity(format!(
                    "{name} must contain 1 to 512 bytes"
                )));
            }
        }
        if self.raw_width == 0
            || self.raw_height == 0
            || self.active_width == 0
            || self.active_height == 0
            || self.max_long_edge == 0
        {
            return Err(CacheError::InvalidIdentity(
                "cache geometry and maximum long edge must be nonzero".to_owned(),
            ));
        }
        let mut digest = Sha256::new();
        hash_field(&mut digest, b"fuji-preview-cache-v1");
        hash_field(&mut digest, self.source_checksum.as_bytes());
        hash_field(&mut digest, self.camera_model.as_bytes());
        for value in [
            self.raw_width,
            self.raw_height,
            self.active_left,
            self.active_top,
            self.active_width,
            self.active_height,
            self.max_long_edge,
            self.color_space as u32,
        ] {
            hash_field(&mut digest, &value.to_le_bytes());
        }
        hash_field(&mut digest, self.decoder_fingerprint.as_bytes());
        hash_field(&mut digest, self.algorithm_version.as_bytes());
        hash_field(&mut digest, self.lens_policy_version.as_bytes());
        hash_field(&mut digest, &[u8::from(self.preserve_highlight_headroom)]);
        Ok(CacheKey(digest.finalize().into()))
    }
}

fn hash_field(digest: &mut Sha256, value: &[u8]) {
    digest.update((value.len() as u64).to_le_bytes());
    digest.update(value);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CacheKey([u8; 32]);

impl CacheKey {
    pub const fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    pub const fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    pub fn hexadecimal(self) -> String {
        let mut result = String::with_capacity(64);
        for byte in self.0 {
            use std::fmt::Write as _;
            write!(result, "{byte:02x}").expect("writing to String cannot fail");
        }
        result
    }
}

impl fmt::Display for CacheKey {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.hexadecimal())
    }
}

#[derive(Debug)]
pub enum CacheError {
    Io(io::Error),
    InvalidIdentity(String),
    InvalidHeader(String),
    WrongKey {
        expected: CacheKey,
        actual: CacheKey,
    },
    InvalidRows(String),
    IncompletePayload {
        expected_samples: u64,
        written_samples: u64,
    },
}

impl fmt::Display for CacheError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(formatter, "cache I/O failed: {error}"),
            Self::InvalidIdentity(message) | Self::InvalidHeader(message) => {
                formatter.write_str(message)
            }
            Self::WrongKey { expected, actual } => {
                write!(
                    formatter,
                    "cache key mismatch: expected {expected}, got {actual}"
                )
            }
            Self::InvalidRows(message) => formatter.write_str(message),
            Self::IncompletePayload {
                expected_samples,
                written_samples,
            } => write!(
                formatter,
                "cache payload has {written_samples} samples; expected {expected_samples}"
            ),
        }
    }
}

impl std::error::Error for CacheError {}

impl From<io::Error> for CacheError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CacheImageInfo {
    pub key: CacheKey,
    pub width: u32,
    pub height: u32,
    pub color_space: CacheColorSpace,
}

impl CacheImageInfo {
    fn row_samples(self) -> Result<usize, CacheError> {
        (self.width as usize)
            .checked_mul(CHANNELS as usize)
            .ok_or_else(|| CacheError::InvalidHeader("cache row size overflows usize".to_owned()))
    }

    fn sample_count(self) -> Result<u64, CacheError> {
        u64::from(self.width)
            .checked_mul(u64::from(self.height))
            .and_then(|pixels| pixels.checked_mul(u64::from(CHANNELS)))
            .ok_or_else(|| CacheError::InvalidHeader("cache sample count overflows u64".to_owned()))
    }

    fn payload_bytes(self) -> Result<u64, CacheError> {
        self.sample_count()?.checked_mul(2).ok_or_else(|| {
            CacheError::InvalidHeader("cache payload length overflows u64".to_owned())
        })
    }
}

#[derive(Debug)]
pub struct CacheStore {
    root: PathBuf,
}

impl CacheStore {
    pub fn open(root: &Path) -> Result<Self, CacheError> {
        fs::create_dir_all(root)?;
        let metadata = fs::symlink_metadata(root)?;
        if !metadata.is_dir() || metadata.file_type().is_symlink() {
            return Err(CacheError::InvalidIdentity(
                "cache root must be a non-symlink directory".to_owned(),
            ));
        }
        let root = root.canonicalize()?;
        Ok(Self { root })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn path_for(&self, key: CacheKey) -> PathBuf {
        self.root.join(format!("{}.rgb16", key.hexadecimal()))
    }

    pub fn begin_write(&self, info: CacheImageInfo) -> Result<CacheWriter, CacheError> {
        if info.width == 0 || info.height == 0 {
            return Err(CacheError::InvalidHeader(
                "cache width and height must be nonzero".to_owned(),
            ));
        }
        let final_path = self.path_for(info.key);
        let temporary_path = self.root.join(format!(
            ".{}.{}.tmp",
            info.key.hexadecimal(),
            Uuid::new_v4()
        ));
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary_path)?;
        write_header(&mut file, info)?;
        Ok(CacheWriter {
            file: Some(file),
            temporary_path,
            final_path,
            info,
            written_samples: 0,
            committed: false,
        })
    }

    pub fn load(&self, key: CacheKey) -> Result<CacheReader, CacheError> {
        let path = self.path_for(key);
        let mut file = OpenOptions::new().read(true).open(&path)?;
        let info = read_header(&mut file)?;
        if info.key != key {
            return Err(CacheError::WrongKey {
                expected: key,
                actual: info.key,
            });
        }
        let expected_length = u64::from(HEADER_LENGTH)
            .checked_add(info.payload_bytes()?)
            .ok_or_else(|| {
                CacheError::InvalidHeader("cache file length overflows u64".to_owned())
            })?;
        let actual_length = file.metadata()?.len();
        if actual_length != expected_length {
            return Err(CacheError::InvalidHeader(format!(
                "cache file length is {actual_length}; expected {expected_length}"
            )));
        }
        Ok(CacheReader { file, path, info })
    }
}

#[derive(Debug)]
pub struct CacheWriter {
    file: Option<File>,
    temporary_path: PathBuf,
    final_path: PathBuf,
    info: CacheImageInfo,
    written_samples: u64,
    committed: bool,
}

impl CacheWriter {
    pub fn write_rows(&mut self, rows: &[u16]) -> Result<(), CacheError> {
        let row_samples = self.info.row_samples()?;
        if rows.is_empty() || rows.len() % row_samples != 0 {
            return Err(CacheError::InvalidRows(format!(
                "cache write must contain one or more complete rows of {row_samples} samples"
            )));
        }
        let new_total = self
            .written_samples
            .checked_add(rows.len() as u64)
            .ok_or_else(|| CacheError::InvalidRows("written sample count overflows".to_owned()))?;
        let expected = self.info.sample_count()?;
        if new_total > expected {
            return Err(CacheError::InvalidRows(format!(
                "cache write would exceed expected {expected} samples"
            )));
        }
        let file = self.file.as_mut().expect("writer file exists until finish");
        let mut bytes = [0u8; 8192];
        for chunk in rows.chunks(bytes.len() / 2) {
            for (destination, sample) in bytes.chunks_exact_mut(2).zip(chunk) {
                destination.copy_from_slice(&sample.to_le_bytes());
            }
            file.write_all(&bytes[..chunk.len() * 2])?;
        }
        self.written_samples = new_total;
        Ok(())
    }

    pub fn finish(mut self) -> Result<CacheReader, CacheError> {
        let expected = self.info.sample_count()?;
        if self.written_samples != expected {
            return Err(CacheError::IncompletePayload {
                expected_samples: expected,
                written_samples: self.written_samples,
            });
        }
        let file = self.file.take().expect("writer file exists until finish");
        file.sync_all()?;
        drop(file);
        fs::rename(&self.temporary_path, &self.final_path)?;
        File::open(
            self.final_path
                .parent()
                .expect("cache file always has the cache root as parent"),
        )?
        .sync_all()?;
        self.committed = true;
        CacheReader::open_path(self.final_path.clone(), self.info)
    }
}

impl Drop for CacheWriter {
    fn drop(&mut self) {
        if !self.committed {
            let _ = self.file.take();
            let _ = fs::remove_file(&self.temporary_path);
        }
    }
}

#[derive(Debug)]
pub struct CacheReader {
    file: File,
    path: PathBuf,
    info: CacheImageInfo,
}

impl CacheReader {
    fn open_path(path: PathBuf, expected: CacheImageInfo) -> Result<Self, CacheError> {
        let mut file = OpenOptions::new().read(true).open(&path)?;
        let actual = read_header(&mut file)?;
        if actual != expected {
            return Err(CacheError::InvalidHeader(
                "published cache header changed during creation".to_owned(),
            ));
        }
        Ok(Self {
            file,
            path,
            info: actual,
        })
    }

    pub const fn info(&self) -> CacheImageInfo {
        self.info
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Read complete rows into caller-owned scratch and return its used slice.
    pub fn read_rows<'a>(
        &mut self,
        first_row: u32,
        row_count: u32,
        scratch: &'a mut Vec<u16>,
    ) -> Result<&'a [u16], CacheError> {
        if row_count == 0
            || first_row >= self.info.height
            || row_count > self.info.height - first_row
        {
            return Err(CacheError::InvalidRows(format!(
                "row range [{first_row}, {}) is outside cache height {}",
                first_row.saturating_add(row_count),
                self.info.height
            )));
        }
        let row_samples = self.info.row_samples()?;
        let samples = row_samples
            .checked_mul(row_count as usize)
            .ok_or_else(|| CacheError::InvalidRows("tile sample count overflows".to_owned()))?;
        scratch.resize(samples, 0);
        let byte_offset = u64::from(HEADER_LENGTH)
            .checked_add(
                u64::from(first_row)
                    .checked_mul(row_samples as u64)
                    .and_then(|value| value.checked_mul(2))
                    .ok_or_else(|| CacheError::InvalidRows("row offset overflows".to_owned()))?,
            )
            .ok_or_else(|| CacheError::InvalidRows("file offset overflows".to_owned()))?;
        self.file.seek(SeekFrom::Start(byte_offset))?;
        let mut bytes = [0u8; 8192];
        for chunk in scratch.chunks_mut(bytes.len() / 2) {
            let used_bytes = chunk.len() * 2;
            self.file.read_exact(&mut bytes[..used_bytes])?;
            for (destination, encoded) in chunk.iter_mut().zip(bytes.chunks_exact(2)) {
                *destination = u16::from_le_bytes([encoded[0], encoded[1]]);
            }
        }
        Ok(scratch)
    }
}

fn write_header(file: &mut File, info: CacheImageInfo) -> Result<(), CacheError> {
    let payload_bytes = info.payload_bytes()?;
    let row_bytes = u64::from(info.width)
        .checked_mul(u64::from(CHANNELS))
        .and_then(|value| value.checked_mul(2))
        .ok_or_else(|| CacheError::InvalidHeader("cache row bytes overflow".to_owned()))?;
    let mut header = [0u8; HEADER_LENGTH as usize];
    header[0..8].copy_from_slice(&MAGIC);
    header[8..12].copy_from_slice(&FORMAT_VERSION.to_le_bytes());
    header[12..16].copy_from_slice(&HEADER_LENGTH.to_le_bytes());
    header[16..20].copy_from_slice(&info.width.to_le_bytes());
    header[20..24].copy_from_slice(&info.height.to_le_bytes());
    header[24..26].copy_from_slice(&CHANNELS.to_le_bytes());
    header[26..28].copy_from_slice(&SAMPLE_BITS.to_le_bytes());
    header[28..32].copy_from_slice(&(info.color_space as u32).to_le_bytes());
    header[32..40].copy_from_slice(&row_bytes.to_le_bytes());
    header[40..48].copy_from_slice(&payload_bytes.to_le_bytes());
    header[48..80].copy_from_slice(info.key.as_bytes());
    file.write_all(&header)?;
    Ok(())
}

fn read_header(file: &mut File) -> Result<CacheImageInfo, CacheError> {
    file.seek(SeekFrom::Start(0))?;
    let mut header = [0u8; HEADER_LENGTH as usize];
    file.read_exact(&mut header)?;
    if header[0..8] != MAGIC {
        return Err(CacheError::InvalidHeader("invalid cache magic".to_owned()));
    }
    let version = u32::from_le_bytes(header[8..12].try_into().expect("four-byte slice"));
    let header_length = u32::from_le_bytes(header[12..16].try_into().expect("four-byte slice"));
    if version != FORMAT_VERSION || header_length != HEADER_LENGTH {
        return Err(CacheError::InvalidHeader(format!(
            "unsupported cache version/header {version}/{header_length}"
        )));
    }
    let width = u32::from_le_bytes(header[16..20].try_into().expect("four-byte slice"));
    let height = u32::from_le_bytes(header[20..24].try_into().expect("four-byte slice"));
    let channels = u16::from_le_bytes(header[24..26].try_into().expect("two-byte slice"));
    let sample_bits = u16::from_le_bytes(header[26..28].try_into().expect("two-byte slice"));
    let color_space = CacheColorSpace::from_code(u32::from_le_bytes(
        header[28..32].try_into().expect("four-byte slice"),
    ))?;
    let row_bytes = u64::from_le_bytes(header[32..40].try_into().expect("eight-byte slice"));
    let payload_bytes = u64::from_le_bytes(header[40..48].try_into().expect("eight-byte slice"));
    let key = CacheKey::from_bytes(header[48..80].try_into().expect("32-byte slice"));
    let info = CacheImageInfo {
        key,
        width,
        height,
        color_space,
    };
    if width == 0 || height == 0 || channels != CHANNELS || sample_bits != SAMPLE_BITS {
        return Err(CacheError::InvalidHeader(
            "cache geometry/channel/sample header is invalid".to_owned(),
        ));
    }
    let expected_row_bytes = u64::from(width) * u64::from(CHANNELS) * 2;
    if row_bytes != expected_row_bytes || payload_bytes != info.payload_bytes()? {
        return Err(CacheError::InvalidHeader(
            "cache row or payload byte count is inconsistent".to_owned(),
        ));
    }
    Ok(info)
}

#[cfg(test)]
mod tests {
    use std::fs::OpenOptions;

    use tempfile::tempdir;

    use super::{CacheColorSpace, CacheIdentity, CacheImageInfo, CacheKey, CacheStore};

    fn identity(checksum: &str) -> CacheIdentity<'_> {
        CacheIdentity {
            source_checksum: checksum,
            camera_model: "X-T5",
            raw_width: 7872,
            raw_height: 5196,
            active_left: 12,
            active_top: 21,
            active_width: 7728,
            active_height: 5152,
            max_long_edge: 2048,
            decoder_fingerprint: "libraw-0.21.2-d332fd",
            algorithm_version: "native-cache-v1",
            lens_policy_version: "fuji-lens-v1",
            preserve_highlight_headroom: true,
            color_space: CacheColorSpace::LinearProphotoD50,
        }
    }

    #[test]
    fn identity_is_stable_and_every_checkpoint_field_is_framed() {
        let checksum = "a".repeat(64);
        let first = identity(&checksum).key().expect("cache key");
        let second = identity(&checksum).key().expect("cache key");
        assert_eq!(first, second);
        assert_eq!(first.hexadecimal().len(), 64);

        let mut changed = identity(&checksum);
        changed.max_long_edge += 1;
        assert_ne!(first, changed.key().expect("changed cache key"));
        let mut changed = identity(&checksum);
        changed.preserve_highlight_headroom = false;
        assert_ne!(first, changed.key().expect("changed cache key"));
        let mut changed = identity(&checksum);
        changed.lens_policy_version = "fuji-lens-v2";
        assert_ne!(first, changed.key().expect("changed cache key"));
    }

    #[test]
    fn streamed_rows_round_trip_without_an_image_sized_reader_allocation() {
        let directory = tempdir().expect("temporary cache");
        let store = CacheStore::open(directory.path()).expect("open cache");
        let info = CacheImageInfo {
            key: CacheKey::from_bytes([7; 32]),
            width: 4,
            height: 3,
            color_space: CacheColorSpace::CameraLinear,
        };
        let mut writer = store.begin_write(info).expect("begin cache write");
        let pixels: Vec<_> = (0..36).map(|value| value * 101).collect();
        writer.write_rows(&pixels[..12]).expect("first row");
        writer.write_rows(&pixels[12..]).expect("remaining rows");
        let mut reader = writer.finish().expect("publish cache");
        let mut scratch = Vec::new();
        assert_eq!(
            reader.read_rows(1, 2, &mut scratch).expect("read rows"),
            &pixels[12..]
        );
        assert_eq!(reader.info(), info);
        assert_eq!(store.load(info.key).expect("reload cache").info(), info);
    }

    #[test]
    fn incomplete_or_truncated_payload_never_loads_as_valid() {
        let directory = tempdir().expect("temporary cache");
        let store = CacheStore::open(directory.path()).expect("open cache");
        let info = CacheImageInfo {
            key: CacheKey::from_bytes([9; 32]),
            width: 2,
            height: 2,
            color_space: CacheColorSpace::LinearProphotoD50,
        };
        let mut writer = store.begin_write(info).expect("begin cache write");
        writer.write_rows(&[1; 6]).expect("one row");
        assert!(writer.finish().is_err());
        assert!(!store.path_for(info.key).exists());

        let mut writer = store.begin_write(info).expect("begin complete cache write");
        writer.write_rows(&[2; 12]).expect("complete image");
        let reader = writer.finish().expect("publish complete image");
        OpenOptions::new()
            .write(true)
            .open(reader.path())
            .expect("open published cache")
            .set_len(81)
            .expect("truncate cache");
        assert!(store.load(info.key).is_err());
    }
}
