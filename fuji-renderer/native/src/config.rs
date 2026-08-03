use std::env;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};

const DEFAULT_CACHE_BYTES: u64 = 512 * 1024 * 1024;
const DEFAULT_WORKING_BYTES: u64 = 768 * 1024 * 1024;
const MIN_MEMORY_BYTES: u64 = 64 * 1024 * 1024;
const MAX_MEMORY_BYTES: u64 = 4 * 1024 * 1024 * 1024;
const MAX_TOTAL_MEMORY_BYTES: u64 = 4 * 1024 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkerPoolConfig {
    preview_workers: usize,
    export_workers: usize,
    queue_capacity: usize,
}

impl WorkerPoolConfig {
    pub fn new(
        preview_workers: usize,
        export_workers: usize,
        queue_capacity: usize,
    ) -> Result<Self> {
        if !(1..=32).contains(&preview_workers) {
            bail!("FUJI_RENDERER_PREVIEW_WORKERS must be between 1 and 32");
        }
        if export_workers != 1 {
            bail!("FUJI_RENDERER_EXPORT_WORKERS must be exactly 1");
        }
        if !(1..=256).contains(&queue_capacity) {
            bail!("FUJI_RENDERER_QUEUE_CAPACITY must be between 1 and 256");
        }
        Ok(Self {
            preview_workers,
            export_workers,
            queue_capacity,
        })
    }

    pub const fn preview_workers(&self) -> usize {
        self.preview_workers
    }

    pub const fn export_workers(&self) -> usize {
        self.export_workers
    }

    pub const fn queue_capacity(&self) -> usize {
        self.queue_capacity
    }
}

impl Default for WorkerPoolConfig {
    fn default() -> Self {
        let available = std::thread::available_parallelism().map_or(1, usize::from);
        Self {
            preview_workers: available.clamp(1, 8),
            export_workers: 1,
            queue_capacity: 16,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryConfig {
    cache_bytes: u64,
    working_bytes: u64,
    tile_edge: u32,
}

impl MemoryConfig {
    pub fn new(cache_bytes: u64, working_bytes: u64, tile_edge: u32) -> Result<Self> {
        for (name, value) in [
            ("FUJI_RENDERER_CACHE_BYTES", cache_bytes),
            ("FUJI_RENDERER_WORKING_BYTES", working_bytes),
        ] {
            if !(MIN_MEMORY_BYTES..=MAX_MEMORY_BYTES).contains(&value) {
                bail!("{name} must be between {MIN_MEMORY_BYTES} and {MAX_MEMORY_BYTES}");
            }
        }
        if !(64..=2_048).contains(&tile_edge) || !tile_edge.is_power_of_two() {
            bail!("FUJI_RENDERER_TILE_EDGE must be a power of two between 64 and 2048");
        }
        let total = cache_bytes
            .checked_add(working_bytes)
            .context("renderer memory limits overflow")?;
        if total > MAX_TOTAL_MEMORY_BYTES {
            bail!("combined renderer cache and working memory must not exceed 4294967296 bytes");
        }
        Ok(Self {
            cache_bytes,
            working_bytes,
            tile_edge,
        })
    }

    pub const fn cache_bytes(&self) -> u64 {
        self.cache_bytes
    }

    pub const fn working_bytes(&self) -> u64 {
        self.working_bytes
    }

    pub const fn tile_edge(&self) -> u32 {
        self.tile_edge
    }
}

impl Default for MemoryConfig {
    fn default() -> Self {
        Self {
            cache_bytes: DEFAULT_CACHE_BYTES,
            working_bytes: DEFAULT_WORKING_BYTES,
            tile_edge: 512,
        }
    }
}

#[derive(Debug, Clone)]
pub struct RendererConfig {
    pub input_roots: Vec<PathBuf>,
    pub output_root: PathBuf,
    pub cache_root: PathBuf,
    pub profile_root: PathBuf,
    pub libraries: NativeLibraryConfig,
    pub bind: SocketAddr,
    pub workers: WorkerPoolConfig,
    pub memory: MemoryConfig,
    pub coordinator_entries: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeLibraryConfig {
    pub libraw: PathBuf,
    pub turbojpeg: PathBuf,
    pub webp: PathBuf,
}

impl RendererConfig {
    pub fn from_env() -> Result<Self> {
        let input_value =
            env::var_os("FUJI_RENDERER_INPUT_ROOTS").unwrap_or_else(|| "/data".into());
        let input_roots = env::split_paths(&input_value)
            .map(|value| absolute_path("FUJI_RENDERER_INPUT_ROOTS", value))
            .collect::<Result<Vec<_>>>()?;
        if input_roots.is_empty() {
            bail!("FUJI_RENDERER_INPUT_ROOTS must contain at least one path");
        }

        let defaults = WorkerPoolConfig::default();
        let workers = WorkerPoolConfig::new(
            env_usize("FUJI_RENDERER_PREVIEW_WORKERS", defaults.preview_workers())?,
            env_usize("FUJI_RENDERER_EXPORT_WORKERS", defaults.export_workers())?,
            env_usize("FUJI_RENDERER_QUEUE_CAPACITY", defaults.queue_capacity())?,
        )?;
        let defaults = MemoryConfig::default();
        let memory = MemoryConfig::new(
            env_u64("FUJI_RENDERER_CACHE_BYTES", defaults.cache_bytes())?,
            env_u64("FUJI_RENDERER_WORKING_BYTES", defaults.working_bytes())?,
            env_u32("FUJI_RENDERER_TILE_EDGE", defaults.tile_edge())?,
        )?;
        let coordinator_entries = env_usize("FUJI_RENDERER_COORDINATOR_ENTRIES", 1_024)?;
        if !(1..=65_536).contains(&coordinator_entries) {
            bail!("FUJI_RENDERER_COORDINATOR_ENTRIES must be between 1 and 65536");
        }

        let output_root = absolute_path(
            "FUJI_RENDERER_OUTPUT_ROOT",
            env::var_os("FUJI_RENDERER_OUTPUT_ROOT").unwrap_or_else(|| "/data/thumbs".into()),
        )?;
        let cache_root = absolute_path(
            "FUJI_RENDERER_CACHE_ROOT",
            env::var_os("FUJI_RENDERER_CACHE_ROOT")
                .unwrap_or_else(|| output_root.join(".fuji-native-cache-v1").into_os_string()),
        )?;
        let libraries = NativeLibraryConfig {
            libraw: absolute_path(
                "FUJI_RENDERER_LIBRAW_LIBRARY",
                env::var_os("FUJI_RENDERER_LIBRAW_LIBRARY").unwrap_or_else(default_libraw_library),
            )?,
            turbojpeg: absolute_path(
                "FUJI_RENDERER_TURBOJPEG_LIBRARY",
                env::var_os("FUJI_RENDERER_TURBOJPEG_LIBRARY")
                    .unwrap_or_else(|| default_system_library("libturbojpeg.so.0")),
            )?,
            webp: absolute_path(
                "FUJI_RENDERER_WEBP_LIBRARY",
                env::var_os("FUJI_RENDERER_WEBP_LIBRARY")
                    .unwrap_or_else(|| default_system_library("libwebp.so.7")),
            )?,
        };

        Ok(Self {
            input_roots,
            output_root,
            cache_root,
            profile_root: absolute_path(
                "FUJI_RENDERER_PROFILE_ROOT",
                env::var_os("FUJI_RENDERER_PROFILE_ROOT").unwrap_or_else(|| "/profiles".into()),
            )?,
            libraries,
            bind: env::var("FUJI_RENDERER_BIND")
                .unwrap_or_else(|_| "0.0.0.0:8000".to_owned())
                .parse()
                .context("FUJI_RENDERER_BIND must be an IP socket address")?,
            workers,
            memory,
            coordinator_entries,
        })
    }

    pub fn validate_startup(&mut self) -> Result<()> {
        let mut available_inputs = Vec::new();
        for root in &self.input_roots {
            match root.symlink_metadata() {
                Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
                    bail!("FUJI_RENDERER_INPUT_ROOTS entries must be non-symlink directories")
                }
                Ok(_) => available_inputs.push(root.canonicalize().with_context(|| {
                    format!("cannot canonicalize input root {}", root.display())
                })?),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error).context("cannot inspect renderer input root"),
            }
        }
        if available_inputs.is_empty() {
            bail!("none of the configured renderer input roots exist");
        }
        self.input_roots = available_inputs;

        std::fs::create_dir_all(&self.output_root)
            .context("cannot create FUJI_RENDERER_OUTPUT_ROOT")?;
        reject_symlink_or_non_directory("FUJI_RENDERER_OUTPUT_ROOT", &self.output_root)?;
        self.output_root = self
            .output_root
            .canonicalize()
            .context("cannot canonicalize FUJI_RENDERER_OUTPUT_ROOT")?;

        std::fs::create_dir_all(&self.cache_root)
            .context("cannot create FUJI_RENDERER_CACHE_ROOT")?;
        reject_symlink_or_non_directory("FUJI_RENDERER_CACHE_ROOT", &self.cache_root)?;
        self.cache_root = self
            .cache_root
            .canonicalize()
            .context("cannot canonicalize FUJI_RENDERER_CACHE_ROOT")?;

        reject_symlink_or_non_directory("FUJI_RENDERER_PROFILE_ROOT", &self.profile_root)?;
        self.profile_root = self
            .profile_root
            .canonicalize()
            .context("cannot canonicalize FUJI_RENDERER_PROFILE_ROOT")?;

        for (name, path) in [
            ("FUJI_RENDERER_LIBRAW_LIBRARY", &mut self.libraries.libraw),
            (
                "FUJI_RENDERER_TURBOJPEG_LIBRARY",
                &mut self.libraries.turbojpeg,
            ),
            ("FUJI_RENDERER_WEBP_LIBRARY", &mut self.libraries.webp),
        ] {
            *path = canonical_regular_file(name, path)?;
        }
        Ok(())
    }
}

fn default_libraw_library() -> std::ffi::OsString {
    let filename = match std::env::consts::ARCH {
        "x86_64" => "libraw_r-d8e0001f.so.23.0.0",
        "aarch64" => "libraw_r-2b223eab.so.23.0.0",
        _ => "libraw_r-unsupported-architecture.so",
    };
    Path::new("/usr/local/lib/python3.11/site-packages/rawpy.libs")
        .join(filename)
        .into_os_string()
}

fn default_system_library(filename: &str) -> std::ffi::OsString {
    let triplet = match std::env::consts::ARCH {
        "x86_64" => "x86_64-linux-gnu",
        "aarch64" => "aarch64-linux-gnu",
        _ => "unsupported-architecture",
    };
    Path::new("/usr/lib")
        .join(triplet)
        .join(filename)
        .into_os_string()
}

fn canonical_regular_file(name: &str, path: &Path) -> Result<PathBuf> {
    let canonical = path
        .canonicalize()
        .with_context(|| format!("{name} is unavailable at {}", path.display()))?;
    let metadata = canonical
        .symlink_metadata()
        .with_context(|| format!("cannot inspect {name}"))?;
    if !metadata.is_file() || metadata.file_type().is_symlink() {
        bail!("{name} must resolve to a regular file");
    }
    Ok(canonical)
}

fn reject_symlink_or_non_directory(name: &str, path: &Path) -> Result<()> {
    let metadata = path
        .symlink_metadata()
        .with_context(|| format!("{name} is unavailable"))?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        bail!("{name} must be a non-symlink directory");
    }
    Ok(())
}

fn absolute_path(name: &str, value: impl Into<PathBuf>) -> Result<PathBuf> {
    let path = value.into();
    if !path.is_absolute() {
        bail!("{name} must be an absolute container path");
    }
    Ok(path)
}

fn env_usize(name: &str, default: usize) -> Result<usize> {
    env::var(name).map_or(Ok(default), |value| {
        value
            .parse()
            .with_context(|| format!("{name} must be an integer"))
    })
}

fn env_u64(name: &str, default: u64) -> Result<u64> {
    env::var(name).map_or(Ok(default), |value| {
        value
            .parse()
            .with_context(|| format!("{name} must be an integer"))
    })
}

fn env_u32(name: &str, default: u32) -> Result<u32> {
    env::var(name).map_or(Ok(default), |value| {
        value
            .parse()
            .with_context(|| format!("{name} must be an integer"))
    })
}

#[cfg(test)]
mod tests {
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};

    use tempfile::TempDir;

    use super::{MemoryConfig, NativeLibraryConfig, RendererConfig, WorkerPoolConfig};

    #[test]
    fn worker_and_memory_limits_are_hard_bounded() {
        assert!(WorkerPoolConfig::new(0, 1, 1).is_err());
        assert!(WorkerPoolConfig::new(33, 1, 1).is_err());
        assert!(WorkerPoolConfig::new(8, 0, 16).is_err());
        assert!(WorkerPoolConfig::new(8, 2, 16).is_err());
        assert!(WorkerPoolConfig::new(8, 1, 16).is_ok());
        assert!(MemoryConfig::new(64 << 20, 64 << 20, 512).is_ok());
        assert!(MemoryConfig::new(64 << 20, 64 << 20, 300).is_err());
        assert!(MemoryConfig::new(3 << 30, 2 << 30, 512).is_err());
    }

    #[test]
    fn startup_canonicalizes_only_safe_directories() {
        let temporary = TempDir::new().expect("temporary directory");
        let input = temporary.path().join("input");
        let output = temporary.path().join("output");
        let profiles = temporary.path().join("profiles");
        let cache = temporary.path().join("cache");
        let libraw = temporary.path().join("libraw.so");
        let turbojpeg = temporary.path().join("libturbojpeg.so");
        let webp = temporary.path().join("libwebp.so");
        std::fs::create_dir(&input).expect("input directory");
        std::fs::create_dir(&profiles).expect("profile directory");
        for library in [&libraw, &turbojpeg, &webp] {
            std::fs::write(library, b"test library fixture").expect("library fixture");
        }
        let mut config = RendererConfig {
            input_roots: vec![input.clone()],
            output_root: output.clone(),
            cache_root: cache.clone(),
            profile_root: profiles.clone(),
            libraries: NativeLibraryConfig {
                libraw,
                turbojpeg,
                webp,
            },
            bind: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 8000),
            workers: WorkerPoolConfig::default(),
            memory: MemoryConfig::default(),
            coordinator_entries: 16,
        };
        config.validate_startup().expect("valid startup");
        assert_eq!(
            config.input_roots,
            vec![input.canonicalize().expect("input")]
        );
        assert_eq!(config.output_root, output.canonicalize().expect("output"));
        assert_eq!(config.cache_root, cache.canonicalize().expect("cache"));
    }
}
