//! Atomic, bounded persistent cache for interactive preview source frames.
//!
//! A cache entry is a validated RGB f32 frame plus a small JSON descriptor.
//! The descriptor is published last, so a crash can leave at worst an ignored
//! orphan frame. Cache construction is serialized in-process; the renderer's
//! global core permit supplies the same guarantee at the HTTP boundary.

use std::collections::HashMap;
use std::fs::{self, File, FileTimes, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::cache::CacheKey;
use crate::develop::Pv2012ImageStatistics;
use crate::hdr::{FloatFrameReader, FrameChannels};

pub const WARM_PREVIEW_ALGORITHM_VERSION: &str = "warm-preview-linear-v2";
pub const WARM_PREVIEW_LENS_POLICY_VERSION: &str = "fuji-embedded-lens-v1";
const METADATA_VERSION: u32 = 2;
const MAX_METADATA_BYTES: u64 = 16 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WarmPreviewMetadata {
    pub version: u32,
    pub cache_key: String,
    pub source_checksum: String,
    pub camera_model: String,
    pub width: u32,
    pub height: u32,
    pub max_long_edge: u32,
    pub camera_white_balance: [f32; 4],
    pub linear_code_scale: f32,
    pub raw_exposure_correction_ev: f64,
    pub iso_speed: Option<u32>,
    pub highlight_headroom_effective: bool,
    pub mraw_highlight_treatment: bool,
    pub mraw_severe_headroom_fraction: Option<f64>,
    pub multi_raw_fusion_enabled: bool,
    pub mraw_refinement_span_ev: Option<f64>,
    pub developed_cache_present: bool,
    pub developed_statistics: Option<Pv2012ImageStatistics>,
    pub decoder_fingerprint: String,
    pub algorithm_version: String,
    pub lens_policy_version: String,
}

impl WarmPreviewMetadata {
    pub fn new(cache_key: CacheKey) -> Self {
        Self {
            version: METADATA_VERSION,
            cache_key: cache_key.hexadecimal(),
            source_checksum: String::new(),
            camera_model: String::new(),
            width: 0,
            height: 0,
            max_long_edge: 0,
            camera_white_balance: [0.0; 4],
            linear_code_scale: 0.0,
            raw_exposure_correction_ev: 0.0,
            iso_speed: None,
            highlight_headroom_effective: false,
            mraw_highlight_treatment: false,
            mraw_severe_headroom_fraction: None,
            multi_raw_fusion_enabled: false,
            mraw_refinement_span_ev: None,
            developed_cache_present: false,
            developed_statistics: None,
            decoder_fingerprint: String::new(),
            algorithm_version: WARM_PREVIEW_ALGORITHM_VERSION.to_owned(),
            lens_policy_version: WARM_PREVIEW_LENS_POLICY_VERSION.to_owned(),
        }
    }

    fn validate(&self, key: CacheKey, frame: &FloatFrameReader) -> Result<()> {
        let info = frame.info();
        if self.version != METADATA_VERSION
            || self.cache_key != key.hexadecimal()
            || self.algorithm_version != WARM_PREVIEW_ALGORITHM_VERSION
            || self.lens_policy_version != WARM_PREVIEW_LENS_POLICY_VERSION
        {
            bail!("warm preview cache identity/version mismatch");
        }
        if self.source_checksum.len() != 40 && self.source_checksum.len() != 64 {
            bail!("warm preview cache has an invalid source checksum");
        }
        if !self
            .source_checksum
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        {
            bail!("warm preview cache source checksum is not lowercase hexadecimal");
        }
        if self.camera_model.is_empty()
            || self.width == 0
            || self.height == 0
            || self.max_long_edge == 0
            || info.channels != FrameChannels::Rgb
            || info.width != self.width
            || info.height != self.height
            || info.frame_index != 0
            || info.exposure_ev != 0.0
        {
            bail!("warm preview cache geometry or frame descriptor is invalid");
        }
        if self
            .camera_white_balance
            .iter()
            .any(|value| !value.is_finite())
            || self.camera_white_balance[..3]
                .iter()
                .any(|value| *value <= 0.0)
            || self.camera_white_balance[3] < 0.0
            || !self.linear_code_scale.is_finite()
            || self.linear_code_scale <= 0.0
            || !self.raw_exposure_correction_ev.is_finite()
            || self
                .mraw_severe_headroom_fraction
                .is_some_and(|value| !value.is_finite() || !(0.0..=1.0).contains(&value))
            || self
                .mraw_refinement_span_ev
                .is_some_and(|value| !value.is_finite() || value < 0.0)
        {
            bail!("warm preview cache contains invalid numeric metadata");
        }
        if self.multi_raw_fusion_enabled && !self.mraw_highlight_treatment {
            bail!("warm preview fusion metadata requires M-RAW highlight treatment");
        }
        if self.developed_cache_present != self.developed_statistics.is_some() {
            bail!("developed-preview cache and statistics must be published together");
        }
        if let Some(statistics) = self.developed_statistics {
            statistics
                .validate()
                .context("developed-preview statistics are invalid")?;
        }
        Ok(())
    }
}

#[derive(Debug)]
pub struct WarmPreviewEntry {
    pub metadata: WarmPreviewMetadata,
    pub frame: FloatFrameReader,
    pub developed: Option<FloatFrameReader>,
}

#[derive(Debug)]
pub struct WarmPreviewCache {
    root: PathBuf,
    maximum_bytes: u64,
    construction: Mutex<()>,
}

impl WarmPreviewCache {
    pub fn open(cache_root: &Path, maximum_bytes: u64) -> Result<Self> {
        let root = cache_root.join("interactive-preview-v1");
        match fs::symlink_metadata(&root) {
            Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
                bail!("interactive preview cache root must be a non-symlink directory")
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                fs::DirBuilder::new()
                    .mode(0o700)
                    .create(&root)
                    .with_context(|| {
                        format!("cannot create interactive preview cache {}", root.display())
                    })?;
            }
            Err(error) => return Err(error).context("cannot inspect interactive preview cache"),
        }
        let root = root
            .canonicalize()
            .context("cannot canonicalize interactive preview cache")?;
        Ok(Self {
            root,
            maximum_bytes,
            construction: Mutex::new(()),
        })
    }

    pub fn load_or_build<Build>(
        &self,
        key: CacheKey,
        build: Build,
    ) -> Result<(WarmPreviewEntry, bool)>
    where
        Build: FnOnce(&Path, &Path) -> Result<WarmPreviewMetadata>,
    {
        let _guard = self.lock();
        if let Some(entry) = self.try_load(key)? {
            return Ok((entry, true));
        }

        let temporary_frame = self
            .root
            .join(format!(".{}.{}.f32.tmp", key, Uuid::new_v4()));
        let _temporary_frame_cleanup = TemporaryFile::new(temporary_frame.clone());
        let temporary_developed =
            self.root
                .join(format!(".{}.{}.developed.f32.tmp", key, Uuid::new_v4()));
        let _temporary_developed_cleanup = TemporaryFile::new(temporary_developed.clone());
        let build_result = build(&temporary_frame, &temporary_developed);
        let metadata = match build_result {
            Ok(metadata) => metadata,
            Err(error) => {
                let _ = fs::remove_file(&temporary_frame);
                return Err(error);
            }
        };
        let temporary_reader = FloatFrameReader::open(&temporary_frame)
            .context("cannot validate constructed warm preview frame")?;
        metadata.validate(key, &temporary_reader)?;
        drop(temporary_reader);
        if metadata.developed_cache_present {
            let developed = FloatFrameReader::open(&temporary_developed)
                .context("cannot validate constructed developed-preview frame")?;
            validate_developed_frame(&metadata, &developed)?;
        } else if temporary_developed.exists() {
            bail!("warm preview builder produced an undeclared developed cache");
        }

        let frame_path = self.frame_path(key);
        let developed_path = self.developed_path(key);
        let metadata_path = self.metadata_path(key);
        remove_regular_file_if_present(&frame_path)?;
        remove_regular_file_if_present(&developed_path)?;
        remove_regular_file_if_present(&metadata_path)?;
        fs::rename(&temporary_frame, &frame_path)
            .context("cannot atomically publish warm preview frame")?;
        if metadata.developed_cache_present {
            if let Err(error) = fs::rename(&temporary_developed, &developed_path) {
                let _ = fs::remove_file(&frame_path);
                return Err(error).context("cannot atomically publish developed-preview frame");
            }
        }

        let temporary_metadata = self
            .root
            .join(format!(".{}.{}.json.tmp", key, Uuid::new_v4()));
        let _temporary_metadata_cleanup = TemporaryFile::new(temporary_metadata.clone());
        if let Err(error) = write_metadata(&temporary_metadata, &metadata) {
            let _ = fs::remove_file(&temporary_metadata);
            let _ = fs::remove_file(&frame_path);
            let _ = fs::remove_file(&developed_path);
            return Err(error);
        }
        if let Err(error) = fs::rename(&temporary_metadata, &metadata_path) {
            let _ = fs::remove_file(&temporary_metadata);
            let _ = fs::remove_file(&frame_path);
            let _ = fs::remove_file(&developed_path);
            return Err(error).context("cannot atomically publish warm preview metadata");
        }
        sync_directory(&self.root)?;
        self.enforce_budget(Some(key))?;
        self.try_load(key)?
            .map(|entry| (entry, false))
            .context("published warm preview cache disappeared")
    }

    fn try_load(&self, key: CacheKey) -> Result<Option<WarmPreviewEntry>> {
        let metadata_path = self.metadata_path(key);
        let frame_path = self.frame_path(key);
        let developed_path = self.developed_path(key);
        let metadata_exists = metadata_path.exists();
        let frame_exists = frame_path.exists();
        if metadata_exists != frame_exists {
            remove_regular_file_if_present(&metadata_path)?;
            remove_regular_file_if_present(&frame_path)?;
            remove_regular_file_if_present(&developed_path)?;
            return Ok(None);
        }
        if !metadata_exists {
            remove_regular_file_if_present(&developed_path)?;
            return Ok(None);
        }
        let result: Result<WarmPreviewEntry> = (|| {
            let metadata_file = open_regular_readonly(&metadata_path, MAX_METADATA_BYTES)?;
            let metadata: WarmPreviewMetadata = serde_json::from_reader(metadata_file)
                .context("cannot decode warm preview metadata")?;
            let frame =
                FloatFrameReader::open(&frame_path).context("cannot open warm preview frame")?;
            metadata.validate(key, &frame)?;
            let developed = if metadata.developed_cache_present {
                let developed = FloatFrameReader::open(&developed_path)
                    .context("cannot open developed-preview frame")?;
                validate_developed_frame(&metadata, &developed)?;
                Some(developed)
            } else {
                if developed_path.exists() {
                    bail!("warm preview cache contains an undeclared developed frame");
                }
                None
            };
            Ok(WarmPreviewEntry {
                metadata,
                frame,
                developed,
            })
        })();
        match result {
            Ok(entry) => {
                if let Err(error) = touch_regular_file(&metadata_path) {
                    tracing::warn!(
                        %error,
                        cache_key = %key,
                        "cannot update warm preview cache recency"
                    );
                }
                Ok(Some(entry))
            }
            Err(error) => {
                tracing::warn!(%error, cache_key = %key, "discarding invalid warm preview cache");
                remove_regular_file_if_present(&metadata_path)?;
                remove_regular_file_if_present(&frame_path)?;
                remove_regular_file_if_present(&developed_path)?;
                Ok(None)
            }
        }
    }

    fn enforce_budget(&self, protected: Option<CacheKey>) -> Result<()> {
        let mut groups = HashMap::<String, BudgetEntry>::new();
        for item in fs::read_dir(&self.root).context("cannot scan warm preview cache")? {
            let item = item?;
            let path = item.path();
            let metadata = fs::symlink_metadata(&path)?;
            if metadata.file_type().is_symlink() || !metadata.is_file() {
                continue;
            }
            let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            let Some((key, kind)) = classify_cache_file(name) else {
                continue;
            };
            groups.entry(key.to_owned()).or_default().insert(
                kind,
                BudgetFile {
                    path,
                    length: metadata.len(),
                    modified: metadata.modified().unwrap_or(UNIX_EPOCH),
                },
            );
        }

        let mut total = groups
            .values()
            .fold(0_u64, |sum, entry| sum.saturating_add(entry.bytes()));
        let protected = protected.map(CacheKey::hexadecimal);
        let mut entries: Vec<_> = groups.into_values().collect();
        entries.sort_by(|left, right| {
            left.last_used()
                .cmp(&right.last_used())
                .then_with(|| left.key.cmp(&right.key))
        });
        for entry in entries {
            if total <= self.maximum_bytes {
                break;
            }
            if protected.as_deref() == Some(entry.key.as_str()) {
                continue;
            }
            let length = entry.bytes();
            entry.remove()?;
            total = total.saturating_sub(length);
        }
        Ok(())
    }

    fn frame_path(&self, key: CacheKey) -> PathBuf {
        self.root.join(format!("{key}.f32"))
    }

    fn metadata_path(&self, key: CacheKey) -> PathBuf {
        self.root.join(format!("{key}.json"))
    }

    fn developed_path(&self, key: CacheKey) -> PathBuf {
        self.root.join(format!("{key}.developed.f32"))
    }

    fn lock(&self) -> MutexGuard<'_, ()> {
        self.construction
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

#[derive(Debug, Clone, Copy)]
enum BudgetFileKind {
    Metadata,
    Frame,
    Developed,
}

#[derive(Debug)]
struct BudgetFile {
    path: PathBuf,
    length: u64,
    modified: SystemTime,
}

#[derive(Debug, Default)]
struct BudgetEntry {
    key: String,
    metadata: Option<BudgetFile>,
    frame: Option<BudgetFile>,
    developed: Option<BudgetFile>,
}

impl BudgetEntry {
    fn insert(&mut self, kind: BudgetFileKind, file: BudgetFile) {
        let key = file
            .path
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(classify_cache_file)
            .map(|(key, _)| key.to_owned())
            .expect("budget entries originate from classified cache paths");
        if self.key.is_empty() {
            self.key = key;
        }
        match kind {
            BudgetFileKind::Metadata => self.metadata = Some(file),
            BudgetFileKind::Frame => self.frame = Some(file),
            BudgetFileKind::Developed => self.developed = Some(file),
        }
    }

    fn bytes(&self) -> u64 {
        [&self.metadata, &self.frame, &self.developed]
            .into_iter()
            .flatten()
            .fold(0_u64, |sum, file| sum.saturating_add(file.length))
    }

    fn last_used(&self) -> SystemTime {
        self.metadata
            .as_ref()
            .map_or(UNIX_EPOCH, |file| file.modified)
    }

    fn remove(self) -> Result<()> {
        // Remove the descriptor first. A process crash can then leave only
        // ignored payload orphans, never a descriptor pointing at half an entry.
        for file in [self.metadata, self.developed, self.frame]
            .into_iter()
            .flatten()
        {
            remove_regular_file_if_present(&file.path)?;
        }
        Ok(())
    }
}

fn classify_cache_file(name: &str) -> Option<(&str, BudgetFileKind)> {
    let (key, kind) = if let Some(key) = name.strip_suffix(".developed.f32") {
        (key, BudgetFileKind::Developed)
    } else if let Some(key) = name.strip_suffix(".f32") {
        (key, BudgetFileKind::Frame)
    } else if let Some(key) = name.strip_suffix(".json") {
        (key, BudgetFileKind::Metadata)
    } else {
        return None;
    };
    if key.len() == 64
        && key
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        Some((key, kind))
    } else {
        None
    }
}

fn validate_developed_frame(
    metadata: &WarmPreviewMetadata,
    frame: &FloatFrameReader,
) -> Result<()> {
    let info = frame.info();
    if info.channels != FrameChannels::Rgb
        || info.width != metadata.width
        || info.height != metadata.height
        || info.frame_index != 0
        || info.exposure_ev != 0.0
    {
        bail!("developed-preview cache geometry or frame descriptor is invalid");
    }
    Ok(())
}

#[derive(Debug)]
struct TemporaryFile {
    path: PathBuf,
}

impl TemporaryFile {
    fn new(path: PathBuf) -> Self {
        Self { path }
    }
}

impl Drop for TemporaryFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

fn open_regular_readonly(path: &Path, maximum_bytes: u64) -> Result<File> {
    let metadata = fs::symlink_metadata(path)?;
    if metadata.file_type().is_symlink() || !metadata.is_file() || metadata.len() > maximum_bytes {
        bail!("cache metadata must be a bounded regular non-symlink file");
    }
    OpenOptions::new()
        .read(true)
        .open(path)
        .with_context(|| format!("cannot open {}", path.display()))
}

fn touch_regular_file(path: &Path) -> Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        bail!("cache metadata must be a regular non-symlink file");
    }
    let file = OpenOptions::new()
        .write(true)
        .open(path)
        .with_context(|| format!("cannot open {} to update recency", path.display()))?;
    file.set_times(FileTimes::new().set_modified(SystemTime::now()))
        .with_context(|| format!("cannot update recency for {}", path.display()))
}

fn write_metadata(path: &Path, metadata: &WarmPreviewMetadata) -> Result<()> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .with_context(|| format!("cannot create {}", path.display()))?;
    serde_json::to_writer(&mut file, metadata).context("cannot encode warm preview metadata")?;
    file.write_all(b"\n")?;
    file.sync_all()?;
    Ok(())
}

fn remove_regular_file_if_present(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_file() => {
            bail!(
                "refusing to replace non-regular cache path {}",
                path.display()
            )
        }
        Ok(_) => fs::remove_file(path)
            .with_context(|| format!("cannot remove invalid cache file {}", path.display())),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).with_context(|| format!("cannot inspect {}", path.display())),
    }
}

fn sync_directory(path: &Path) -> Result<()> {
    File::open(path)?.sync_all()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::fs::{self, FileTimes, OpenOptions};
    use std::path::Path;
    use std::time::{Duration, UNIX_EPOCH};

    use tempfile::tempdir;

    use crate::hdr::{FloatFrameInfo, FloatFrameReader, FloatFrameWriter, FrameChannels};

    use super::{WarmPreviewCache, WarmPreviewMetadata};
    use crate::cache::CacheKey;

    fn write_test_frame(path: &Path, value: f32) -> anyhow::Result<()> {
        let info = FloatFrameInfo {
            width: 2,
            height: 1,
            channels: FrameChannels::Rgb,
            frame_index: 0,
            exposure_ev: 0.0,
        };
        let mut writer = FloatFrameWriter::create(path, info)?;
        writer.write_rows(&[value; 6])?;
        drop(writer.finish()?);
        Ok(())
    }

    fn test_metadata(key: CacheKey, developed_cache_present: bool) -> WarmPreviewMetadata {
        let mut metadata = WarmPreviewMetadata::new(key);
        metadata.source_checksum = "a".repeat(64);
        metadata.camera_model = "X-T5".to_owned();
        metadata.width = 2;
        metadata.height = 1;
        metadata.max_long_edge = 2;
        metadata.camera_white_balance = [2.0, 1.0, 3.0, 0.0];
        metadata.linear_code_scale = 1.0 / 65_535.0;
        metadata.developed_cache_present = developed_cache_present;
        metadata.developed_statistics =
            developed_cache_present.then_some(crate::develop::Pv2012ImageStatistics {
                q0001_log2: -1.0,
                q001_log2: -1.0,
                q005_log2: -1.0,
                q01_log2: -1.0,
                q99_log2: -1.0,
                q995_log2: -1.0,
                q999_log2: -1.0,
                q9999_log2: -1.0,
                included_sample_count: 2,
            });
        metadata.decoder_fingerprint = "libraw-test".to_owned();
        metadata
    }

    fn build_test_entry(
        cache: &WarmPreviewCache,
        key: CacheKey,
        base_value: f32,
        developed_value: Option<f32>,
    ) {
        let (_, hit) = cache
            .load_or_build(key, |base, developed| {
                write_test_frame(base, base_value)?;
                if let Some(value) = developed_value {
                    write_test_frame(developed, value)?;
                }
                Ok(test_metadata(key, developed_value.is_some()))
            })
            .expect("build test entry");
        assert!(!hit);
    }

    fn read_frame(reader: &mut FloatFrameReader) -> Vec<f32> {
        let mut samples = Vec::new();
        reader
            .read_rows(0, reader.info().height, &mut samples)
            .expect("read cached frame");
        samples
    }

    fn set_modified(path: &Path, elapsed: Duration) {
        let file = OpenOptions::new()
            .write(true)
            .open(path)
            .expect("open cache descriptor");
        file.set_times(FileTimes::new().set_modified(UNIX_EPOCH + elapsed))
            .expect("set cache descriptor time");
    }

    fn entry_bytes(cache: &WarmPreviewCache, key: CacheKey) -> u64 {
        [
            cache.metadata_path(key),
            cache.frame_path(key),
            cache.developed_path(key),
        ]
        .into_iter()
        .map(|path| fs::metadata(path).expect("cache entry file").len())
        .sum()
    }

    #[test]
    fn cache_build_is_atomic_and_second_call_is_a_hit() {
        let temporary = tempdir().expect("temporary cache");
        let cache =
            WarmPreviewCache::open(temporary.path(), 64 * 1024 * 1024).expect("open warm cache");
        let key = CacheKey::from_bytes([3; 32]);
        let mut builds = 0;
        let mut build = |path: &Path, _developed: &Path| {
            builds += 1;
            write_test_frame(path, 0.1)?;
            Ok(test_metadata(key, false))
        };
        let (_, hit) = cache.load_or_build(key, &mut build).expect("build cache");
        assert!(!hit);
        let (_, hit) = cache.load_or_build(key, &mut build).expect("load cache");
        assert!(hit);
        assert_eq!(builds, 1);
    }

    #[test]
    fn developed_checkpoint_is_identical_on_cache_hit() {
        let temporary = tempdir().expect("temporary cache");
        let cache =
            WarmPreviewCache::open(temporary.path(), 64 * 1024 * 1024).expect("open warm cache");
        let key = CacheKey::from_bytes([7; 32]);
        let mut builds = 0;
        let mut build = |base: &Path, developed: &Path| {
            builds += 1;
            write_test_frame(base, 0.125)?;
            write_test_frame(developed, 0.875)?;
            Ok(test_metadata(key, true))
        };

        let (mut first, hit) = cache.load_or_build(key, &mut build).expect("build cache");
        assert!(!hit);
        let first_base = read_frame(&mut first.frame);
        let first_developed = read_frame(first.developed.as_mut().expect("developed checkpoint"));
        drop(first);

        let (mut second, hit) = cache.load_or_build(key, &mut build).expect("load cache");
        assert!(hit);
        assert_eq!(read_frame(&mut second.frame), first_base);
        assert_eq!(
            read_frame(second.developed.as_mut().expect("developed checkpoint")),
            first_developed
        );
        assert_eq!(builds, 1);
    }

    #[test]
    fn budget_evicts_the_whole_oldest_entry_and_retains_the_hot_entry() {
        let temporary = tempdir().expect("temporary cache");
        let mut cache =
            WarmPreviewCache::open(temporary.path(), u64::MAX).expect("open warm preview cache");
        let oldest = CacheKey::from_bytes([1; 32]);
        let hottest = CacheKey::from_bytes([2; 32]);
        build_test_entry(&cache, oldest, 0.1, Some(0.2));
        build_test_entry(&cache, hottest, 0.3, Some(0.4));

        set_modified(&cache.metadata_path(oldest), Duration::from_secs(10));
        set_modified(&cache.metadata_path(hottest), Duration::from_secs(20));
        let (_, hit) = cache
            .load_or_build(hottest, |_, _| -> anyhow::Result<WarmPreviewMetadata> {
                panic!("a hot cache entry must not be rebuilt")
            })
            .expect("touch hot entry");
        assert!(hit);
        assert!(
            fs::metadata(cache.metadata_path(hottest))
                .expect("hot descriptor")
                .modified()
                .expect("hot modified time")
                > UNIX_EPOCH + Duration::from_secs(20)
        );

        cache.maximum_bytes = entry_bytes(&cache, hottest);
        cache.enforce_budget(None).expect("enforce cache budget");

        assert!(!cache.metadata_path(oldest).exists());
        assert!(!cache.frame_path(oldest).exists());
        assert!(!cache.developed_path(oldest).exists());
        assert!(cache.metadata_path(hottest).exists());
        assert!(cache.frame_path(hottest).exists());
        assert!(cache.developed_path(hottest).exists());
    }
}
