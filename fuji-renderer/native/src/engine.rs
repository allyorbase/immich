//! End-to-end native commit renderer.
//!
//! The core keeps the large image representations bounded to LibRaw's RGB16
//! decode plus one final RGB8 frame. Floating-point work is tiled, profile
//! payloads and native codec handles are loaded once, and outputs are staged
//! beside their final paths before a cancellation-aware publish.

use std::collections::BTreeMap;
use std::env;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use anyhow::{bail, Context, Result};
use uuid::Uuid;

use crate::cache::{CacheColorSpace, CacheIdentity, CacheKey};
use crate::codec::{JpegOptions, TurboJpeg, WebP, WebPOptions};
use crate::color::CreativeProfile;
use crate::config::RendererConfig;
use crate::develop::{DevelopSettings, Pv2012ImageStatistics};
use crate::hdr::{
    analyze_and_register_triplet, materialize_rgb_source, FloatFrameReader, FusionMode, HdrError,
    MrawFusionRowSource, OpenCvBridge, RegistrationScratchPaths, TripletRegistration,
};
use crate::highlight::HighlightOptions;
use crate::image::{
    apply_request_spatial_edits, resize_long_edge, scaled_dimensions, Rgb8Frame, Rgb8FrameCollector,
};
use crate::lens::{read_fuji_lens_models, DecodedOrientation, LensCorrectionPlan};
use crate::models::{
    CropParameters, DerivativeSettings, DevelopSettingsRequest, ImageFormat, OutputResult,
    PrepareRequest, PrepareResponse, PrepareState, PreviewRequest, RenderRequest, RenderResponse,
    RenderSummary, SpatialEdit,
};
use crate::noise::iso::camera_iso_speed;
use crate::noise::{default_chroma_denoise_strength, ColorNoiseOptions, OpenCvColorNoiseReducer};
use crate::path_policy::CanonicalRenderOutputs;
use crate::pipeline::{measure_source_statistics, render_tiles, CacheRowSource, TileRenderOptions};
use crate::preview_cache::{
    WarmPreviewCache, WarmPreviewEntry, WarmPreviewMetadata, WARM_PREVIEW_ALGORITHM_VERSION,
    WARM_PREVIEW_LENS_POLICY_VERSION,
};
use crate::profiles::ProfileBundle;
use crate::raf::{parse_raf_metadata, parse_raf_multi_raw, MultiRawContainer};
use crate::raw::{
    uses_camera_profile_coordinates, DecodeMetadata, DecodeOptions, DecodedRaw, InstalledLibRaw,
    OutputOrientation, WhiteBalance,
};
use crate::source::{DevelopedLinearSource, PreparedRawSource};
use crate::white_balance::{
    apply_forward_matrix_correction_in_place, relative_forward_matrix_correction,
    resolve_camera_white_balance, WhiteBalanceMatrix,
};

const FULL_SIZE_QUALITY: u8 = 95;
const OUTPUT_MODE: u32 = 0o664;

fn warm_preview_decoder_contract(
    camera_model: &str,
    mut decoder_fingerprint: String,
) -> (String, CacheColorSpace) {
    if uses_camera_profile_coordinates(camera_model) {
        decoder_fingerprint.push_str(";output-color-0");
        (decoder_fingerprint, CacheColorSpace::CameraLinear)
    } else {
        (decoder_fingerprint, CacheColorSpace::LinearProphotoD50)
    }
}

#[derive(Debug)]
pub struct StagedCommit {
    outputs: BTreeMap<&'static str, StagedOutput>,
    camera_model: String,
    profile_slug: String,
    render_revision: String,
    highlight_headroom_effective: bool,
    multi_raw_fusion_enabled: bool,
    full_resolution_demosaic: bool,
    published: bool,
}

#[derive(Debug)]
pub struct RenderedPreview {
    pub jpeg: Vec<u8>,
    pub width: u32,
    pub height: u32,
}

/// Preview-only approximation of LibRaw's pre-demosaic WB change.
///
/// The cached as-shot source remains exact when all gains are one. For an
/// interactive Temperature/Tint change, channel ratios and the RGB16 ceiling
/// are applied tile-wise. The explicit final render still asks LibRaw to apply
/// the requested gains before X-Trans interpolation.
struct PreviewWhiteBalanceSource<Source> {
    source: Source,
    gain_ratios: [f32; 3],
    maximum: f32,
    correction: Option<WhiteBalanceMatrix>,
    gains_identity: bool,
    identity: bool,
}

struct CachedStatisticsSource<Source> {
    source: Source,
    statistics: Pv2012ImageStatistics,
}

impl<Source> CachedStatisticsSource<Source> {
    const fn new(source: Source, statistics: Pv2012ImageStatistics) -> Self {
        Self { source, statistics }
    }
}

impl<Source: CacheRowSource> CacheRowSource for CachedStatisticsSource<Source> {
    fn dimensions(&self) -> [u32; 2] {
        self.source.dimensions()
    }

    fn read_rows(
        &mut self,
        first_row: u32,
        row_count: u32,
        destination: &mut Vec<f32>,
    ) -> std::result::Result<(), crate::pipeline::PipelineIoError> {
        self.source.read_rows(first_row, row_count, destination)
    }

    fn cached_statistics(&self) -> Option<Pv2012ImageStatistics> {
        Some(self.statistics)
    }
}

impl<Source> PreviewWhiteBalanceSource<Source> {
    fn new(
        source: Source,
        gain_ratios: [f32; 3],
        maximum: f32,
        correction: Option<WhiteBalanceMatrix>,
    ) -> Result<Self> {
        if gain_ratios
            .iter()
            .any(|value| !value.is_finite() || *value <= 0.0)
            || !maximum.is_finite()
            || maximum <= 0.0
        {
            bail!("interactive white-balance transform is invalid");
        }
        let gains_identity = gain_ratios == [1.0; 3];
        Ok(Self {
            source,
            gain_ratios,
            maximum,
            correction,
            gains_identity,
            identity: gains_identity && correction.is_none(),
        })
    }
}

impl<Source: CacheRowSource> CacheRowSource for PreviewWhiteBalanceSource<Source> {
    fn dimensions(&self) -> [u32; 2] {
        self.source.dimensions()
    }

    fn read_rows(
        &mut self,
        first_row: u32,
        row_count: u32,
        destination: &mut Vec<f32>,
    ) -> std::result::Result<(), crate::pipeline::PipelineIoError> {
        self.source.read_rows(first_row, row_count, destination)?;
        if !self.identity {
            if !self.gains_identity {
                for pixel in destination.chunks_exact_mut(3) {
                    for (sample, gain) in pixel.iter_mut().zip(self.gain_ratios) {
                        *sample = (*sample * gain).clamp(0.0, self.maximum);
                    }
                }
            }
            if let Some(correction) = self.correction {
                apply_forward_matrix_correction_in_place(destination, correction)
                    .map_err(|error| crate::pipeline::PipelineIoError::new(error.to_string()))?;
            }
        }
        Ok(())
    }

    fn cached_statistics(&self) -> Option<Pv2012ImageStatistics> {
        self.identity
            .then(|| self.source.cached_statistics())
            .flatten()
    }
}

impl StagedCommit {
    pub fn publish(mut self, still_current: impl Fn() -> bool) -> Result<RenderResponse> {
        if !still_current() {
            bail!("render was superseded before publication");
        }
        for name in ["fullSize", "preview", "thumbnail"] {
            let output = self
                .outputs
                .get(name)
                .with_context(|| format!("staged render is missing {name}"))?;
            fs::rename(&output.staged, &output.final_path).with_context(|| {
                format!(
                    "cannot publish staged derivative {}",
                    output.final_path.display()
                )
            })?;
        }
        sync_output_directories(self.outputs.values().map(|output| &output.final_path))?;
        self.published = true;
        self.response()
    }

    fn response(&self) -> Result<RenderResponse> {
        let full = self
            .outputs
            .get("fullSize")
            .context("staged render is missing fullSize")?;
        let outputs = self
            .outputs
            .iter()
            .map(|(name, output)| {
                Ok((
                    (*name).to_owned(),
                    OutputResult {
                        path: path_string(&output.final_path)?,
                        width: output.width,
                        height: output.height,
                    },
                ))
            })
            .collect::<Result<BTreeMap<_, _>>>()?;
        Ok(RenderResponse {
            output_path: path_string(&full.final_path)?,
            profile_slug: self.profile_slug.clone(),
            width: full.width,
            height: full.height,
            renderer_version: crate::api::RENDERER_VERSION.to_owned(),
            renderer_release: crate::api::RENDERER_RELEASE.to_owned(),
            render_revision: self.render_revision.clone(),
            outputs,
            render_summary: RenderSummary {
                process_model: crate::api::PROCESS_MODEL.to_owned(),
                camera_model: self.camera_model.clone(),
                full_resolution_demosaic: self.full_resolution_demosaic,
                raw_highlight_headroom_effective: self.highlight_headroom_effective,
                multi_raw_fusion_enabled: self.multi_raw_fusion_enabled,
            },
        })
    }

    #[cfg(test)]
    fn read_staged_preview(&self) -> Result<RenderedPreview> {
        let preview = self
            .outputs
            .get("preview")
            .context("staged render is missing preview")?;
        let jpeg = fs::read(&preview.staged).with_context(|| {
            format!(
                "cannot read transient preview JPEG {}",
                preview.staged.display()
            )
        })?;
        Ok(RenderedPreview {
            jpeg,
            width: preview.width,
            height: preview.height,
        })
    }
}

impl Drop for StagedCommit {
    fn drop(&mut self) {
        if !self.published {
            for output in self.outputs.values() {
                let _ = fs::remove_file(&output.staged);
            }
        }
    }
}

#[derive(Debug)]
struct StagedOutput {
    staged: PathBuf,
    final_path: PathBuf,
    width: u32,
    height: u32,
}

pub struct NativeRenderer {
    decoder: Arc<InstalledLibRaw>,
    profiles: Arc<ProfileBundle>,
    jpeg: TurboJpeg,
    webp: WebP,
    noise: Option<OpenCvColorNoiseReducer>,
    hdr: Option<OpenCvBridge>,
    cache_root: PathBuf,
    warm_preview_cache: WarmPreviewCache,
    tile_options: TileRenderOptions,
}

impl std::fmt::Debug for NativeRenderer {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("NativeRenderer")
            .field("decoder", &self.decoder.library_path())
            .field("profile_root", &self.profiles.root())
            .field("noise", &self.noise)
            .field("hdr", &self.hdr)
            .field("cache_root", &self.cache_root)
            .field("warm_preview_cache", &self.warm_preview_cache)
            .field("tile_options", &self.tile_options)
            .finish_non_exhaustive()
    }
}

impl NativeRenderer {
    pub fn load(config: &RendererConfig) -> Result<Self> {
        let decoder = InstalledLibRaw::load(&config.libraries.libraw)
            .context("cannot initialize pinned LibRaw")?;
        let profiles = ProfileBundle::load(&config.profile_root)
            .context("cannot load pinned camera-profile bundle")?;
        let jpeg =
            TurboJpeg::load(&config.libraries.turbojpeg).context("cannot initialize TurboJPEG")?;
        let webp = WebP::load(&config.libraries.webp).context("cannot initialize libwebp")?;
        let noise = load_noise_reducer_from_env()?;
        let hdr = load_hdr_bridge_from_env()?;
        let tile_options = TileRenderOptions::new(config.workers.preview_workers(), 96)
            .context("cannot configure native tile workers")?;
        let warm_preview_cache =
            WarmPreviewCache::open(&config.cache_root, config.memory.cache_bytes())
                .context("cannot initialize persistent interactive-preview cache")?;
        Ok(Self {
            decoder: Arc::new(decoder),
            profiles: Arc::new(profiles),
            jpeg,
            webp,
            noise,
            hdr,
            cache_root: config.cache_root.clone(),
            warm_preview_cache,
            tile_options,
        })
    }

    /// Prepare or validate the profile-independent interactive source cache.
    pub fn prepare_preview(
        &self,
        request: &PrepareRequest,
        input: &Path,
        cancelled: impl Fn() -> bool + Sync,
    ) -> Result<PrepareResponse> {
        let started = Instant::now();
        let inspection = self
            .decoder
            .inspect(input)
            .context("cannot inspect RAF for interactive preparation")?;
        let full_dimensions =
            oriented_dimensions(inspection.geometry.target_size, inspection.orientation);
        let maximum = request
            .max_long_edge
            .min(full_dimensions[0].max(full_dimensions[1]));
        let scale = maximum as f32 / full_dimensions[0].max(full_dimensions[1]) as f32;
        let dimensions = scaled_dimensions(full_dimensions, scale)
            .context("cannot resolve prepared-preview dimensions")?;
        let (entry, cache_hit) = self.load_or_build_warm_preview(
            input,
            &request.source_checksum,
            request.max_long_edge,
            dimensions,
            &inspection,
            &cancelled,
        )?;
        Ok(PrepareResponse {
            cache_key: entry.metadata.cache_key.clone(),
            state: PrepareState::Ready,
            camera_model: entry.metadata.camera_model.clone(),
            width: entry.metadata.width,
            height: entry.metadata.height,
            cache_hit,
            elapsed_ms: started.elapsed().as_millis().try_into().unwrap_or(u64::MAX),
        })
    }

    /// Render a bounded interactive JPEG without publishing an Immich asset.
    ///
    /// The first request creates an atomic, profile-independent linear cache.
    /// Later film-simulation and Basic-control previews reuse that cache and
    /// never decode, demosaic, register M-RAW frames, or touch an asset path.
    pub fn render_preview(
        &self,
        request: &PreviewRequest,
        input: &Path,
        cancelled: impl Fn() -> bool + Sync,
    ) -> Result<RenderedPreview> {
        if cancelled() {
            bail!("preview was cancelled before inspection");
        }
        let inspection = self
            .decoder
            .inspect(input)
            .context("cannot inspect preview RAF geometry")?;
        let full_dimensions =
            oriented_dimensions(inspection.geometry.target_size, inspection.orientation);
        let preview_dimensions = scaled_dimensions(full_dimensions, request.render_scale())
            .context("cannot resolve preview renderScale dimensions")?;
        let spatial_edits = scale_preview_spatial_edits(
            &request.spatial_edits,
            full_dimensions,
            preview_dimensions,
        )?;

        let maximum = preview_dimensions[0].max(preview_dimensions[1]);
        let (entry, cache_hit) = self.load_or_build_warm_preview(
            input,
            &request.source_checksum,
            maximum,
            preview_dimensions,
            &inspection,
            &cancelled,
        )?;
        if cancelled() {
            bail!("preview was cancelled after cache preparation");
        }
        let profile = self
            .profiles
            .profile(&request.profile_slug)
            .context("cannot select interactive creative profile")?;
        let (white_balance, correction) = self.resolve_white_balance(
            &entry.metadata.camera_model,
            entry.metadata.camera_white_balance,
            &request.settings,
        )?;
        let requested_multipliers = match white_balance {
            WhiteBalance::Camera => entry.metadata.camera_white_balance,
            WhiteBalance::User(values) => values,
        };
        let gain_ratios = preview_white_balance_gain_ratios(
            entry.metadata.camera_white_balance,
            requested_multipliers,
        )?;
        let refine_chromatic = entry.metadata.multi_raw_fusion_enabled
            && !is_monochrome_profile(&request.profile_slug);
        let refinement_weight = if refine_chromatic {
            1.0 - smoothstep(
                entry.metadata.mraw_refinement_span_ev.unwrap_or(0.25),
                0.05,
                0.25,
            )
        } else {
            0.0
        };
        let maximum = entry.metadata.linear_code_scale * 65_535.0;
        let custom_white_balance =
            request.settings.temperature.is_some() || request.settings.tint.is_some();
        let frame = if entry.developed.is_some() && !custom_white_balance {
            let developed = entry
                .developed
                .context("developed-preview cache disappeared")?;
            let statistics = entry
                .metadata
                .developed_statistics
                .context("developed-preview cache is missing image statistics")?;
            let developed = CachedStatisticsSource::new(developed, statistics);
            let source =
                PreviewWhiteBalanceSource::new(developed, gain_ratios, maximum, correction)?;
            self.render_profile_source(source, &profile.creative, &request.settings, &cancelled)?
        } else {
            let source = PreviewWhiteBalanceSource::new(entry.frame, gain_ratios, maximum, None)?;
            self.develop_and_render_source(
                source,
                entry.metadata.raw_exposure_correction_ev,
                correction,
                HighlightOptions {
                    mraw_highlight_treatment: entry.metadata.mraw_highlight_treatment,
                    fused_chromatic_refinement: refine_chromatic,
                    fused_chromatic_refinement_weight: refinement_weight,
                    mraw_severe_headroom_fraction: entry.metadata.mraw_severe_headroom_fraction,
                    ..HighlightOptions::default()
                },
                entry.metadata.iso_speed,
                &profile.creative,
                &request.settings,
                &cancelled,
            )?
        };
        let frame = apply_request_spatial_edits(frame, &spatial_edits)
            .context("cannot apply interactive spatial edits")?;
        if cancelled() {
            bail!("preview was cancelled before encoding");
        }
        let rendered = self.encode_interactive_preview(&frame, request)?;
        tracing::info!(
            cache_hit,
            width = rendered.width,
            height = rendered.height,
            profile = request.profile_slug,
            "native interactive preview complete"
        );
        Ok(rendered)
    }

    fn load_or_build_warm_preview<Cancellation>(
        &self,
        input: &Path,
        source_checksum: &str,
        max_long_edge: u32,
        dimensions: [u32; 2],
        inspection: &crate::raw::RawInspection,
        cancelled: &Cancellation,
    ) -> Result<(WarmPreviewEntry, bool)>
    where
        Cancellation: Fn() -> bool + Sync,
    {
        if cancelled() {
            bail!("preview was cancelled before cache lookup");
        }
        let decoder_fingerprint = format!(
            "rawpy-{};libraw-{};sha256-{}",
            inspection.rawpy_version,
            inspection.libraw_version_text,
            inspection.libraw_library_sha256
        );
        let camera_model = inspection.identified_camera.normalized_model.as_str();
        // Invalidate X100VI caches created before its Lightroom-matching
        // output_color=0 contract. Keep both the semantic field and a
        // human-readable fingerprint marker so cache metadata explains why
        // an old yellow frame cannot be reused. X-T5 retains its exact key.
        let (decoder_fingerprint, cache_color_space) =
            warm_preview_decoder_contract(camera_model, decoder_fingerprint);
        let key = CacheIdentity {
            source_checksum,
            camera_model,
            raw_width: inspection.geometry.full_mosaic_size[0],
            raw_height: inspection.geometry.full_mosaic_size[1],
            active_left: inspection.geometry.target_origin[0],
            active_top: inspection.geometry.target_origin[1],
            active_width: inspection.geometry.target_size[0],
            active_height: inspection.geometry.target_size[1],
            max_long_edge,
            decoder_fingerprint: &decoder_fingerprint,
            algorithm_version: WARM_PREVIEW_ALGORITHM_VERSION,
            lens_policy_version: WARM_PREVIEW_LENS_POLICY_VERSION,
            preserve_highlight_headroom: true,
            color_space: cache_color_space,
        }
        .key()
        .context("cannot construct interactive-preview cache identity")?;
        let (entry, cache_hit) =
            self.warm_preview_cache
                .load_or_build(key, |destination, developed_destination| {
                    self.build_warm_preview(
                        input,
                        source_checksum,
                        max_long_edge,
                        dimensions,
                        key,
                        &decoder_fingerprint,
                        destination,
                        developed_destination,
                        cancelled,
                    )
                })?;
        if entry.metadata.source_checksum != source_checksum
            || entry.metadata.camera_model != camera_model
            || [entry.metadata.width, entry.metadata.height] != dimensions
            || entry.metadata.max_long_edge != max_long_edge
            || entry.metadata.decoder_fingerprint != decoder_fingerprint
        {
            bail!("interactive-preview cache metadata disagrees with request identity");
        }
        Ok((entry, cache_hit))
    }

    #[allow(clippy::too_many_arguments)]
    fn build_warm_preview<Cancellation>(
        &self,
        input: &Path,
        source_checksum: &str,
        max_long_edge: u32,
        render_dimensions: [u32; 2],
        key: CacheKey,
        decoder_fingerprint: &str,
        destination: &Path,
        developed_destination: &Path,
        cancelled: &Cancellation,
    ) -> Result<WarmPreviewMetadata>
    where
        Cancellation: Fn() -> bool + Sync,
    {
        if cancelled() {
            bail!("preview was cancelled before cache decode");
        }
        let raf = parse_raf_metadata(input).context("cannot parse cache RAF metadata")?;
        let multi_raw =
            parse_raf_multi_raw(input).context("cannot inspect cached RAF M-RAW container")?;
        let mraw_highlight_treatment = multi_raw
            .as_ref()
            .is_some_and(|container| container.frames.len() == 3);
        let decode_options = DecodeOptions {
            half_size: true,
            white_balance: WhiteBalance::Camera,
            preserve_highlight_headroom: true,
        };
        let decoded = self
            .decoder
            .decode(input, decode_options)
            .context("cannot decode as-shot interactive source")?;
        let severe_headroom_fraction =
            if mraw_highlight_treatment && decoded.metadata.headroom.enabled {
                Some(raw_severe_headroom_fraction(&decoded)?)
            } else {
                None
            };
        let primary_dimensions = [decoded.width, decoded.height];
        let primary_metadata = decoded.metadata.clone();
        let camera_white_balance = decoded.metadata.camera_white_balance;
        let linear_code_scale = decoded.metadata.headroom.uint16_to_linear_scale as f32;
        let headroom_effective = decoded.metadata.headroom.enabled;
        let lens_models = read_fuji_lens_models(input)
            .context("cannot parse cached Fujifilm lens corrections")?;
        let lens_plan = LensCorrectionPlan::new(
            &lens_models,
            decoded.width,
            decoded.height,
            lens_orientation(decoded.metadata.orientation),
        )
        .context("cannot prepare cached Fujifilm lens corrections")?;
        let mut primary_source =
            PreparedRawSource::new(decoded, Some(lens_plan), render_dimensions)
                .context("cannot construct cached prepared RAW source")?;
        let raw_exposure_correction_ev = raf
            .raw_exposure_correction_ev()
            .context("cannot resolve cached RAF exposure correction")?;
        let iso_speed = camera_iso_speed(input, raf.jpeg);

        let mut multi_raw_fusion_enabled = false;
        let mut mraw_refinement_span_ev = None;
        if let Some(container) = multi_raw
            .as_ref()
            .filter(|container| container.frames.len() == 3)
        {
            let bridge = self
                .hdr
                .as_ref()
                .context("three-frame M-RAW cache requires the hash-pinned OpenCV HDR bridge")?;
            let scratch = TransientDirectory::create(&self.cache_root, "warm-mraw")?;
            let mut primary_cache = materialize_rgb_source(
                &mut primary_source,
                &scratch.path().join("source-frame0.f32"),
                0,
                container.frames[0].exposure_ev,
                cancelled,
            )
            .context("cannot materialize cached primary M-RAW frame")?
            .0;
            drop(primary_source);
            let paths = RegistrationScratchPaths::in_directory(scratch.path());
            let exposure_evs = [
                container.frames[0].exposure_ev,
                container.frames[1].exposure_ev,
                container.frames[2].exposure_ev,
            ];
            let registration = analyze_and_register_triplet(
                &mut primary_cache,
                exposure_evs,
                &paths,
                bridge,
                cancelled,
                |frame_index| {
                    if cancelled() {
                        return Err(HdrError::Cancelled);
                    }
                    self.materialize_mraw_auxiliary(
                        input,
                        container,
                        frame_index,
                        decode_options,
                        render_dimensions,
                        primary_dimensions,
                        &primary_metadata,
                        scratch.path(),
                        cancelled,
                    )
                    .map_err(|error| {
                        HdrError::RegistrationFailed(format!(
                            "cannot prepare cached M-RAW auxiliary {frame_index}: {error:#}"
                        ))
                    })
                },
            )
            .context("cannot analyze cached M-RAW triplet")?;
            let primary_path = primary_cache.path().to_owned();
            let (dark, bright, mode) = match registration {
                TripletRegistration::Registered(registered) => {
                    let registered = *registered;
                    let scales = registered.analysis.fitted_scales_to_primary;
                    mraw_refinement_span_ev = registered
                        .analysis
                        .observed
                        .maximum_central_80_percent_span_ev;
                    multi_raw_fusion_enabled = registered.analysis.fusion_enabled;
                    if multi_raw_fusion_enabled {
                        (
                            registered.registered_dark,
                            registered.registered_bright,
                            registered_fusion_mode(true, scales),
                        )
                    } else {
                        (
                            FloatFrameReader::open(&primary_path)?,
                            FloatFrameReader::open(&primary_path)?,
                            registered_fusion_mode(false, scales),
                        )
                    }
                }
                TripletRegistration::Rejected(_) => (
                    FloatFrameReader::open(&primary_path)?,
                    FloatFrameReader::open(&primary_path)?,
                    FusionMode::PrimaryFallback,
                ),
            };
            let mut fused = MrawFusionRowSource::new(primary_cache, dark, bright, mode, cancelled)
                .context("cannot construct cached M-RAW fusion source")?;
            drop(
                materialize_rgb_source(&mut fused, destination, 0, 0.0, cancelled)
                    .context("cannot persist cached M-RAW source")?
                    .0,
            );
            drop(scratch);
        } else {
            drop(
                materialize_rgb_source(&mut primary_source, destination, 0, 0.0, cancelled)
                    .context("cannot persist cached RAW source")?
                    .0,
            );
        }
        let developed_cache_present = !multi_raw_fusion_enabled;
        let developed_statistics = if developed_cache_present {
            let base = FloatFrameReader::open(destination)
                .context("cannot reopen warm base source for default development")?;
            self.materialize_default_developed_preview(
                base,
                raw_exposure_correction_ev,
                HighlightOptions {
                    mraw_highlight_treatment,
                    fused_chromatic_refinement: false,
                    fused_chromatic_refinement_weight: 0.0,
                    mraw_severe_headroom_fraction: severe_headroom_fraction,
                    ..HighlightOptions::default()
                },
                iso_speed,
                developed_destination,
                cancelled,
            )?;
            let mut developed = FloatFrameReader::open(developed_destination)
                .context("cannot reopen developed preview for statistics")?;
            let [width, height] = developed.dimensions();
            Some(
                measure_source_statistics(
                    &mut developed,
                    width,
                    height,
                    self.tile_options.tile_rows(),
                    cancelled,
                )
                .context("cannot measure developed-preview image statistics")?,
            )
        } else {
            None
        };
        if cancelled() {
            bail!("preview was cancelled before cache publication");
        }
        let mut metadata = WarmPreviewMetadata::new(key);
        metadata.source_checksum = source_checksum.to_owned();
        metadata.camera_model = raf.camera_model;
        metadata.width = render_dimensions[0];
        metadata.height = render_dimensions[1];
        metadata.max_long_edge = max_long_edge;
        metadata.camera_white_balance = camera_white_balance;
        metadata.linear_code_scale = linear_code_scale;
        metadata.raw_exposure_correction_ev = raw_exposure_correction_ev;
        metadata.iso_speed = iso_speed;
        metadata.highlight_headroom_effective = headroom_effective;
        metadata.mraw_highlight_treatment = mraw_highlight_treatment;
        metadata.mraw_severe_headroom_fraction = severe_headroom_fraction;
        metadata.multi_raw_fusion_enabled = multi_raw_fusion_enabled;
        metadata.mraw_refinement_span_ev = mraw_refinement_span_ev;
        metadata.developed_cache_present = developed_cache_present;
        metadata.developed_statistics = developed_statistics;
        metadata.decoder_fingerprint = decoder_fingerprint.to_owned();
        Ok(metadata)
    }

    fn materialize_default_developed_preview<Cancellation>(
        &self,
        base: FloatFrameReader,
        raw_exposure_correction_ev: f64,
        highlight_options: HighlightOptions,
        iso_speed: Option<u32>,
        destination: &Path,
        cancelled: &Cancellation,
    ) -> Result<()>
    where
        Cancellation: Fn() -> bool + Sync,
    {
        let mut developed = DevelopedLinearSource::from_source(
            base,
            raw_exposure_correction_ev,
            None,
            highlight_options,
            self.tile_options.tile_rows(),
        )
        .context("cannot construct default developed-preview source")?;
        if default_chroma_denoise_strength(iso_speed) > 0.0 {
            let reducer = self.noise.as_ref().context(
                "default preview color-noise reduction requires the hash-pinned OpenCV bridge",
            )?;
            let scratch = TransientDirectory::create(&self.cache_root, "warm-noise")?;
            let noise_path = scratch.path().join("developed-noise.f32");
            let mut denoised = reducer
                .persist_default_from_source(
                    &mut developed,
                    &noise_path,
                    iso_speed,
                    ColorNoiseOptions::default(),
                    cancelled,
                )
                .context("cannot create default developed-preview noise cache")?;
            drop(
                materialize_rgb_source(&mut denoised.cache, destination, 0, 0.0, cancelled)
                    .context("cannot persist default denoised preview source")?
                    .0,
            );
            drop(scratch);
        } else {
            drop(
                materialize_rgb_source(&mut developed, destination, 0, 0.0, cancelled)
                    .context("cannot persist default developed preview source")?
                    .0,
            );
        }
        Ok(())
    }

    fn encode_interactive_preview(
        &self,
        frame: &Rgb8Frame,
        request: &PreviewRequest,
    ) -> Result<RenderedPreview> {
        // Preserve the production derivative contract exactly: the explicit
        // commit path first writes a quality-95 full-size JPEG, reopens that
        // JPEG, and derives the quality-selected preview from its decoded
        // pixels. Skipping this intermediate generation is visibly different
        // and makes an interactive preview an unreliable final-render oracle.
        let mut full_size = Vec::new();
        self.jpeg
            .compress_rgb8(
                frame.pixels(),
                frame.width(),
                frame.height(),
                JpegOptions {
                    quality: FULL_SIZE_QUALITY,
                    progressive: false,
                },
                &mut full_size,
            )
            .context("cannot encode interactive full-size generation")?;
        let derivative_source = self
            .jpeg
            .decompress_rgb8(&full_size)
            .context("cannot decode interactive full-size generation")?;
        let resized = resize_long_edge(&derivative_source, request.image.size)
            .context("cannot resize interactive preview")?;
        let mut jpeg = Vec::new();
        self.jpeg
            .compress_rgb8(
                resized.pixels(),
                resized.width(),
                resized.height(),
                JpegOptions {
                    quality: request.image.quality,
                    progressive: false,
                },
                &mut jpeg,
            )
            .context("cannot encode interactive preview JPEG")?;
        Ok(RenderedPreview {
            jpeg,
            width: resized.width(),
            height: resized.height(),
        })
    }

    /// Stage a full-resolution commit. No final output path changes here.
    pub fn stage_commit(
        &self,
        request: &RenderRequest,
        input: &Path,
        outputs: &CanonicalRenderOutputs,
        cancelled: impl Fn() -> bool + Sync,
    ) -> Result<StagedCommit> {
        let started = Instant::now();
        if cancelled() {
            bail!("render was cancelled before decode");
        }
        let raf = parse_raf_metadata(input).context("cannot parse RAF metadata")?;
        let multi_raw = parse_raf_multi_raw(input).context("cannot inspect RAF M-RAW container")?;
        let mraw_highlight_treatment = multi_raw
            .as_ref()
            .is_some_and(|container| container.frames.len() == 3);
        let profile = self
            .profiles
            .profile(&request.profile_slug)
            .context("cannot select creative profile")?;
        let inspection = self.decoder.inspect(input).context("cannot inspect RAF")?;
        if inspection.identified_camera.normalized_model != raf.camera_model
            && inspection.identified_camera.model != raf.camera_model
        {
            bail!(
                "RAF camera model {:?} disagrees with LibRaw model {:?}/{:?}",
                raf.camera_model,
                inspection.identified_camera.model,
                inspection.identified_camera.normalized_model
            );
        }
        let (white_balance, correction) = self.resolve_white_balance(
            &raf.camera_model,
            inspection.camera_white_balance,
            &request.settings,
        )?;
        if cancelled() {
            bail!("render was cancelled before decode");
        }
        let decode_options = DecodeOptions {
            half_size: request.render_scale() <= 0.5,
            white_balance,
            preserve_highlight_headroom: true,
        };
        let decoded = self
            .decoder
            .decode(input, decode_options)
            .context("cannot decode full-resolution RAF")?;
        let severe_headroom_fraction =
            if mraw_highlight_treatment && decoded.metadata.headroom.enabled {
                Some(raw_severe_headroom_fraction(&decoded)?)
            } else {
                None
            };
        let full_dimensions = oriented_dimensions(
            decoded.metadata.geometry.target_size,
            decoded.metadata.orientation,
        );
        let render_dimensions = scaled_dimensions(full_dimensions, request.render_scale())
            .context("cannot resolve renderScale dimensions")?;
        let primary_dimensions = [decoded.width, decoded.height];
        let primary_metadata = decoded.metadata.clone();
        let headroom_effective = decoded.metadata.headroom.enabled;
        let lens_models = read_fuji_lens_models(input)
            .context("cannot parse embedded Fujifilm lens corrections")?;
        let lens_plan = LensCorrectionPlan::new(
            &lens_models,
            decoded.width,
            decoded.height,
            lens_orientation(decoded.metadata.orientation),
        )
        .context("cannot prepare embedded Fujifilm lens corrections")?;
        let raw_exposure = raf
            .raw_exposure_correction_ev()
            .context("cannot resolve RAF exposure correction")?;
        let mut primary_source =
            PreparedRawSource::new(decoded, Some(lens_plan), render_dimensions)
                .context("cannot construct prepared RAW source")?;
        let scale_report = primary_source.scale_report();
        let [width, height] = scale_report.destination_dimensions;
        tracing::info!(
            source_width = scale_report.source_dimensions[0],
            source_height = scale_report.source_dimensions[1],
            width,
            height,
            resampled = scale_report.resampled,
            scale_peak_owned_bytes = scale_report.peak_owned_bytes_upper_bound,
            "native pre-develop render scale prepared"
        );
        let iso_speed = camera_iso_speed(input, raf.jpeg);
        let base_highlight_options = HighlightOptions {
            mraw_highlight_treatment,
            fused_chromatic_refinement: false,
            fused_chromatic_refinement_weight: 0.0,
            mraw_severe_headroom_fraction: severe_headroom_fraction,
            ..HighlightOptions::default()
        };
        let (frame, multi_raw_fusion_enabled) = if let Some(container) = multi_raw
            .as_ref()
            .filter(|container| container.frames.len() == 3)
        {
            let bridge = self
                .hdr
                .as_ref()
                .context("three-frame M-RAW requires the hash-pinned OpenCV HDR bridge")?;
            let scratch = TransientDirectory::create(&self.cache_root, "mraw")?;
            let mut primary_cache = materialize_rgb_source(
                &mut primary_source,
                &scratch.path().join("source-frame0.f32"),
                0,
                container.frames[0].exposure_ev,
                &cancelled,
            )
            .context("cannot materialize primary M-RAW frame")?
            .0;
            drop(primary_source);
            let paths = RegistrationScratchPaths::in_directory(scratch.path());
            let exposure_evs = [
                container.frames[0].exposure_ev,
                container.frames[1].exposure_ev,
                container.frames[2].exposure_ev,
            ];
            let registration = analyze_and_register_triplet(
                &mut primary_cache,
                exposure_evs,
                &paths,
                bridge,
                &cancelled,
                |frame_index| {
                    if cancelled() {
                        return Err(HdrError::Cancelled);
                    }
                    self.materialize_mraw_auxiliary(
                        input,
                        container,
                        frame_index,
                        decode_options,
                        render_dimensions,
                        primary_dimensions,
                        &primary_metadata,
                        scratch.path(),
                        &cancelled,
                    )
                    .map_err(|error| {
                        HdrError::RegistrationFailed(format!(
                            "cannot prepare M-RAW auxiliary {frame_index}: {error:#}"
                        ))
                    })
                },
            )
            .context("cannot analyze M-RAW triplet")?;
            let primary_path = primary_cache.path().to_owned();
            let (dark, bright, mode, refinement_span, enabled) = match registration {
                TripletRegistration::Registered(registered) => {
                    let registered = *registered;
                    let scales = registered.analysis.fitted_scales_to_primary;
                    let span = registered
                        .analysis
                        .observed
                        .maximum_central_80_percent_span_ev;
                    let enabled = registered.analysis.fusion_enabled;
                    if enabled {
                        tracing::info!(
                            dark_scale = scales[1],
                            bright_scale = scales[2],
                            exposure_span_ev = span,
                            "native M-RAW static gate passed"
                        );
                        (
                            registered.registered_dark,
                            registered.registered_bright,
                            registered_fusion_mode(enabled, scales),
                            span,
                            enabled,
                        )
                    } else {
                        tracing::warn!(
                            "completed M-RAW analysis disabled fusion; preserving primary"
                        );
                        (
                            FloatFrameReader::open(&primary_path)?,
                            FloatFrameReader::open(&primary_path)?,
                            registered_fusion_mode(enabled, scales),
                            None,
                            enabled,
                        )
                    }
                }
                TripletRegistration::Rejected(rejection) => {
                    let rejection = *rejection;
                    tracing::info!(
                        frame_index = rejection.frame_index,
                        failed_checks = ?rejection.failed_checks,
                        phase_response = rejection.phase_response,
                        ecc_correlation = rejection.ecc_correlation,
                        gradient_rmse_after = rejection.gradient_rmse_after,
                        "native M-RAW static gate rejected fusion"
                    );
                    (
                        FloatFrameReader::open(&primary_path)?,
                        FloatFrameReader::open(&primary_path)?,
                        FusionMode::PrimaryFallback,
                        None,
                        false,
                    )
                }
            };
            let fused = MrawFusionRowSource::new(primary_cache, dark, bright, mode, &cancelled)
                .context("cannot construct M-RAW fusion source")?;
            let refine_chromatic = enabled && !is_monochrome_profile(&request.profile_slug);
            let refinement_weight = if refine_chromatic {
                1.0 - smoothstep(refinement_span.unwrap_or(0.25), 0.05, 0.25)
            } else {
                0.0
            };
            let frame = self.develop_and_render_source(
                fused,
                raw_exposure,
                correction,
                HighlightOptions {
                    fused_chromatic_refinement: refine_chromatic,
                    fused_chromatic_refinement_weight: refinement_weight,
                    ..base_highlight_options
                },
                iso_speed,
                &profile.creative,
                &request.settings,
                &cancelled,
            )?;
            drop(scratch);
            (frame, enabled)
        } else {
            (
                self.develop_and_render_source(
                    primary_source,
                    raw_exposure,
                    correction,
                    base_highlight_options,
                    iso_speed,
                    &profile.creative,
                    &request.settings,
                    &cancelled,
                )?,
                false,
            )
        };
        let frame = apply_request_spatial_edits(frame, &request.spatial_edits)
            .context("cannot apply spatial edits")?;
        if cancelled() {
            bail!("render was cancelled before encoding");
        }

        let mut staged = StagedCommit {
            outputs: BTreeMap::new(),
            camera_model: raf.camera_model,
            profile_slug: request.profile_slug.clone(),
            render_revision: request.render_revision.clone(),
            highlight_headroom_effective: headroom_effective,
            multi_raw_fusion_enabled,
            full_resolution_demosaic: request.render_scale() > 0.5,
            published: false,
        };
        let full_size = self.stage_full_size(&frame, &outputs.full_size)?;
        let staged_full_size_path = full_size.staged.clone();
        staged.outputs.insert("fullSize", full_size);
        if cancelled() {
            bail!("render was cancelled before derivative encoding");
        }

        // The Python compatibility path reopens the staged full-size JPEG and
        // derives both smaller outputs from its decompressed RGB8 pixels. Drop
        // the pre-JPEG frame first so the two full RGB8 frames never coexist.
        drop(frame);
        let encoded_full_size = fs::read(&staged_full_size_path).with_context(|| {
            format!(
                "cannot reopen staged full-size JPEG {}",
                staged_full_size_path.display()
            )
        })?;
        let frame = self
            .jpeg
            .decompress_rgb8(&encoded_full_size)
            .context("cannot decode staged full-size JPEG for derivatives")?;
        drop(encoded_full_size);
        if cancelled() {
            bail!("render was cancelled after derivative source decode");
        }
        staged.outputs.insert(
            "preview",
            self.stage_derivative(&frame, &outputs.preview, &request.image.preview)?,
        );
        if cancelled() {
            bail!("render was cancelled before thumbnail encoding");
        }
        staged.outputs.insert(
            "thumbnail",
            self.stage_derivative(&frame, &outputs.thumbnail, &request.image.thumbnail)?,
        );
        tracing::info!(
            elapsed_ms = started.elapsed().as_millis(),
            width = frame.width(),
            height = frame.height(),
            profile = request.profile_slug,
            "native full-resolution render staged"
        );
        Ok(staged)
    }

    #[allow(clippy::too_many_arguments)]
    fn develop_and_render_source<Source, Cancellation>(
        &self,
        source: Source,
        raw_exposure: f64,
        correction: Option<WhiteBalanceMatrix>,
        highlight_options: HighlightOptions,
        iso_speed: Option<u32>,
        profile: &CreativeProfile,
        settings: &DevelopSettingsRequest,
        cancelled: &Cancellation,
    ) -> Result<Rgb8Frame>
    where
        Source: CacheRowSource,
        Cancellation: Fn() -> bool + Sync,
    {
        let mut source = DevelopedLinearSource::from_source(
            source,
            raw_exposure,
            correction,
            highlight_options,
            self.tile_options.tile_rows(),
        )
        .context("cannot construct developed RAW source")?;
        let [width, height] = source.dimensions();
        let mut collector =
            Rgb8FrameCollector::new(width, height).context("cannot allocate scaled RGB8 output")?;
        if default_chroma_denoise_strength(iso_speed) > 0.0 {
            let reducer = self.noise.as_ref().context(
                "default color-noise reduction is required but the hash-pinned OpenCV bridge is not configured",
            )?;
            let noise_cache_path = self
                .cache_root
                .join(format!("noise-{}.f32", Uuid::new_v4()));
            let _noise_cache_cleanup = TransientFile::new(noise_cache_path.clone());
            let mut denoised = reducer
                .persist_default_from_source(
                    &mut source,
                    &noise_cache_path,
                    iso_speed,
                    ColorNoiseOptions::default(),
                    cancelled,
                )
                .context("default color-noise reduction failed")?;
            tracing::info!(
                iso = iso_speed,
                strips = denoised.report.processed_strips,
                opencv_threads = denoised.report.opencv_thread_count,
                scratch_bytes = denoised.report.peak_authored_scratch_bytes_upper_bound,
                cache_bytes = denoised.storage_bytes,
                "native default color-noise reduction complete"
            );
            render_tiles(
                &mut denoised.cache,
                &mut collector,
                profile,
                develop_settings(settings),
                self.tile_options,
                cancelled,
            )
            .context("native color pipeline failed")?;
        } else {
            render_tiles(
                &mut source,
                &mut collector,
                profile,
                develop_settings(settings),
                self.tile_options,
                cancelled,
            )
            .context("native color pipeline failed")?;
        }
        collector
            .finish()
            .context("native color pipeline produced an incomplete image")
    }

    fn render_profile_source<Source, Cancellation>(
        &self,
        mut source: Source,
        profile: &CreativeProfile,
        settings: &DevelopSettingsRequest,
        cancelled: &Cancellation,
    ) -> Result<Rgb8Frame>
    where
        Source: CacheRowSource,
        Cancellation: Fn() -> bool + Sync,
    {
        let [width, height] = source.dimensions();
        let mut collector = Rgb8FrameCollector::new(width, height)
            .context("cannot allocate preview RGB8 output")?;
        render_tiles(
            &mut source,
            &mut collector,
            profile,
            develop_settings(settings),
            self.tile_options,
            cancelled,
        )
        .context("native cached preview color pipeline failed")?;
        collector
            .finish()
            .context("native cached preview pipeline produced an incomplete image")
    }

    #[allow(clippy::too_many_arguments)]
    fn materialize_mraw_auxiliary<Cancellation>(
        &self,
        input: &Path,
        container: &MultiRawContainer,
        frame_index: u32,
        decode_options: DecodeOptions,
        render_dimensions: [u32; 2],
        primary_dimensions: [u32; 2],
        primary_metadata: &DecodeMetadata,
        scratch_directory: &Path,
        cancelled: &Cancellation,
    ) -> Result<FloatFrameReader>
    where
        Cancellation: Fn() -> bool + Sync,
    {
        if cancelled() {
            bail!("render was cancelled before M-RAW auxiliary materialization");
        }
        let frame = container
            .frames
            .get(frame_index as usize)
            .with_context(|| format!("M-RAW frame {frame_index} is missing"))?;
        if frame.frame_index != frame_index {
            bail!("M-RAW frame order does not match its declared index");
        }
        let plan = container
            .materialization_plan(frame_index)
            .with_context(|| format!("cannot plan M-RAW frame {frame_index}"))?;
        let wrapper_path = scratch_directory.join(format!("frame{frame_index}.raf"));
        let wrapper_cleanup = TransientFile::new(wrapper_path.clone());
        let mut source = File::open(input).context("cannot reopen M-RAW container")?;
        let mut wrapper = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&wrapper_path)
            .with_context(|| format!("cannot create M-RAW frame {frame_index} wrapper"))?;
        let mut copy_scratch = vec![0_u8; 4 * 1024 * 1024];
        plan.execute(&mut source, &mut wrapper, &mut copy_scratch)
            .with_context(|| format!("cannot materialize M-RAW frame {frame_index}"))?;
        wrapper
            .sync_all()
            .with_context(|| format!("cannot sync M-RAW frame {frame_index} wrapper"))?;
        drop(copy_scratch);
        drop(wrapper);
        drop(source);

        let metadata = parse_raf_metadata(&wrapper_path)
            .with_context(|| format!("cannot validate M-RAW frame {frame_index} wrapper"))?;
        if metadata.raw.offset != container.frames[0].raw.offset
            || metadata.raw.length != frame.raw.length
            || metadata.raw_exposure_bias_ev != frame.raw_exposure_bias_ev
        {
            bail!("materialized M-RAW frame {frame_index} metadata does not match its descriptor");
        }
        let decoded = self
            .decoder
            .decode(&wrapper_path, decode_options)
            .with_context(|| format!("cannot decode M-RAW frame {frame_index}"))?;
        validate_mraw_auxiliary_decode_contract(
            &decoded,
            primary_dimensions,
            primary_metadata,
            frame_index,
        )?;
        let lens_models = read_fuji_lens_models(&wrapper_path)
            .with_context(|| format!("cannot parse M-RAW frame {frame_index} lens corrections"))?;
        let lens_plan = LensCorrectionPlan::new(
            &lens_models,
            decoded.width,
            decoded.height,
            lens_orientation(decoded.metadata.orientation),
        )
        .with_context(|| format!("cannot prepare M-RAW frame {frame_index} lens corrections"))?;
        let mut prepared = PreparedRawSource::new(decoded, Some(lens_plan), render_dimensions)
            .with_context(|| format!("cannot prepare linear M-RAW frame {frame_index}"))?;
        let cache_path = scratch_directory.join(format!("source-frame{frame_index}.f32"));
        let cache = materialize_rgb_source(
            &mut prepared,
            &cache_path,
            frame_index,
            frame.exposure_ev,
            cancelled,
        )
        .with_context(|| format!("cannot cache M-RAW frame {frame_index}"))?
        .0;
        drop(prepared);
        drop(wrapper_cleanup);
        Ok(cache)
    }

    fn resolve_white_balance(
        &self,
        camera_model: &str,
        camera_multipliers: [f32; 4],
        settings: &DevelopSettingsRequest,
    ) -> Result<(WhiteBalance, Option<WhiteBalanceMatrix>)> {
        if settings.temperature.is_none() && settings.tint.is_none() {
            return Ok((WhiteBalance::Camera, None));
        }
        let dcp = self
            .profiles
            .adobe_standard(camera_model)
            .context("cannot select white-balance camera profile")?;
        let resolution = resolve_camera_white_balance(
            &dcp,
            camera_multipliers,
            settings.temperature.map(f64::from),
            settings.tint.map(f64::from),
        )
        .context("cannot resolve Temperature/Tint")?;
        // X100VI samples stay in camera-profile coordinates through the DCP
        // stage.  Its requested LibRaw multipliers are still applied before
        // demosaic (or approximated by gain ratios for a warm preview), but
        // the X-T5-specific ProPhoto ForwardMatrix compensation must not be
        // applied afterward.
        let correction = if uses_camera_profile_coordinates(camera_model) {
            None
        } else {
            Some(
                relative_forward_matrix_correction(
                    &dcp,
                    resolution.as_shot_xy,
                    resolution.resolved_xy,
                )
                .context("cannot resolve Temperature/Tint ForwardMatrix")?,
            )
        };
        Ok((
            WhiteBalance::User(resolution.libraw_user_multipliers),
            correction,
        ))
    }

    fn stage_full_size(&self, frame: &Rgb8Frame, final_path: &Path) -> Result<StagedOutput> {
        let staged_path = temporary_sibling(final_path)?;
        let result = (|| {
            let mut file = create_staged_file(&staged_path)?;
            let comment = asset_comment(final_path)?;
            let mut writer = JpegCommentWriter::new(&mut file, &comment)?;
            self.jpeg
                .compress_rgb8(
                    frame.pixels(),
                    frame.width(),
                    frame.height(),
                    JpegOptions {
                        quality: FULL_SIZE_QUALITY,
                        progressive: false,
                    },
                    &mut writer,
                )
                .context("cannot encode full-size JPEG")?;
            writer.finish()?;
            sync_staged_file(&file, &staged_path)?;
            Ok(StagedOutput {
                staged: staged_path.clone(),
                final_path: final_path.to_owned(),
                width: frame.width(),
                height: frame.height(),
            })
        })();
        if result.is_err() {
            let _ = fs::remove_file(&staged_path);
        }
        result
    }

    fn stage_derivative(
        &self,
        frame: &Rgb8Frame,
        final_path: &Path,
        settings: &DerivativeSettings,
    ) -> Result<StagedOutput> {
        let resized = resize_long_edge(frame, settings.size).context("cannot resize derivative")?;
        let staged_path = temporary_sibling(final_path)?;
        let result = (|| {
            let mut file = create_staged_file(&staged_path)?;
            match settings.format {
                ImageFormat::Jpeg => {
                    self.jpeg
                        .compress_rgb8(
                            resized.pixels(),
                            resized.width(),
                            resized.height(),
                            JpegOptions {
                                quality: settings.quality,
                                progressive: settings.progressive,
                            },
                            &mut file,
                        )
                        .context("cannot encode JPEG derivative")?;
                }
                ImageFormat::Webp => {
                    self.webp
                        .compress_rgb8(
                            resized.pixels(),
                            resized.width(),
                            resized.height(),
                            WebPOptions {
                                quality: settings.quality,
                            },
                            &mut file,
                        )
                        .context("cannot encode WebP derivative")?;
                }
            }
            sync_staged_file(&file, &staged_path)?;
            Ok(StagedOutput {
                staged: staged_path.clone(),
                final_path: final_path.to_owned(),
                width: resized.width(),
                height: resized.height(),
            })
        })();
        if result.is_err() {
            let _ = fs::remove_file(&staged_path);
        }
        result
    }
}

fn validate_mraw_auxiliary_decode_contract(
    decoded: &DecodedRaw,
    primary_dimensions: [u32; 2],
    primary_metadata: &DecodeMetadata,
    frame_index: u32,
) -> Result<()> {
    let metadata = &decoded.metadata;
    let mismatch = if [decoded.width, decoded.height] != primary_dimensions {
        Some("dimensions")
    } else if metadata.identified_camera != primary_metadata.identified_camera {
        Some("camera identity")
    } else if metadata.geometry != primary_metadata.geometry {
        Some("active geometry")
    } else if metadata.orientation != primary_metadata.orientation {
        Some("orientation")
    } else if metadata.half_size != primary_metadata.half_size {
        Some("decode scale")
    } else if metadata.applied_white_balance != primary_metadata.applied_white_balance {
        Some("applied white balance")
    } else if metadata.headroom.enabled != primary_metadata.headroom.enabled
        || metadata.headroom.libraw_user_saturation
            != primary_metadata.headroom.libraw_user_saturation
    {
        Some("highlight-headroom policy")
    } else {
        None
    };
    if let Some(field) = mismatch {
        bail!("decoded M-RAW frame {frame_index} {field} differs from the primary decode contract");
    }

    // LibRaw may report a frame-local black level for an auxiliary exposure.
    // Each PreparedRawSource consumes its own validated normalization scale,
    // matching the Python oracle; requiring the complete HeadroomNormalization
    // value to equal frame zero incorrectly rejects valid X100VI M-RAWs.
    Ok(())
}

fn load_noise_reducer_from_env() -> Result<Option<OpenCvColorNoiseReducer>> {
    let path = env::var_os("FUJI_RENDERER_OPENCV_NOISE_BRIDGE");
    let sha256 = env::var("FUJI_RENDERER_OPENCV_NOISE_BRIDGE_SHA256").ok();
    match (path, sha256) {
        (None, None) => Ok(None),
        (Some(path), Some(sha256)) => OpenCvColorNoiseReducer::load(
            Path::new(&path),
            &sha256,
            &env::var("FUJI_RENDERER_OPENCV_VERSION")
                .unwrap_or_else(|_| "4.2.0".to_owned()),
        )
        .map(Some)
        .context("cannot initialize hash-pinned OpenCV color-noise bridge"),
        _ => bail!(
            "FUJI_RENDERER_OPENCV_NOISE_BRIDGE and FUJI_RENDERER_OPENCV_NOISE_BRIDGE_SHA256 must be configured together"
        ),
    }
}

fn load_hdr_bridge_from_env() -> Result<Option<OpenCvBridge>> {
    let path = env::var_os("FUJI_RENDERER_OPENCV_HDR_BRIDGE");
    let sha256 = env::var("FUJI_RENDERER_OPENCV_HDR_BRIDGE_SHA256").ok();
    match (path, sha256) {
        (None, None) => Ok(None),
        (Some(path), Some(sha256)) => {
            let path = PathBuf::from(path);
            if !path.is_absolute() {
                bail!("FUJI_RENDERER_OPENCV_HDR_BRIDGE must be an absolute path");
            }
            OpenCvBridge::load(&path, &sha256)
                .map(Some)
                .context("cannot initialize hash-pinned OpenCV HDR bridge")
        }
        _ => bail!(
            "FUJI_RENDERER_OPENCV_HDR_BRIDGE and FUJI_RENDERER_OPENCV_HDR_BRIDGE_SHA256 must be configured together"
        ),
    }
}

fn raw_severe_headroom_fraction(decoded: &DecodedRaw) -> Result<f64> {
    let scale = decoded.metadata.headroom.uint16_to_linear_scale as f32;
    if !scale.is_finite() || scale <= 0.0 {
        bail!("decoded RGB16 normalization scale must be positive and finite");
    }
    let mut severe = 0_u64;
    for pixel in decoded.pixels.chunks_exact(3) {
        let channels = [
            f32::from(pixel[0]) * scale,
            f32::from(pixel[1]) * scale,
            f32::from(pixel[2]) * scale,
        ];
        let maximum = channels[0].max(channels[1]).max(channels[2]);
        let minimum = channels[0].min(channels[1]).min(channels[2]);
        let middle = channels[0] + channels[1] + channels[2] - maximum - minimum;
        if maximum > 1.02 && maximum - middle > 0.05 {
            severe += 1;
        }
    }
    let pixels = u64::from(decoded.width) * u64::from(decoded.height);
    if pixels == 0 {
        bail!("decoded RAW dimensions must be nonzero");
    }
    Ok(severe as f64 / pixels as f64)
}

#[derive(Debug)]
struct TransientFile {
    path: PathBuf,
}

#[derive(Debug)]
struct TransientDirectory {
    path: PathBuf,
}

impl TransientDirectory {
    fn create(root: &Path, prefix: &str) -> Result<Self> {
        let path = root.join(format!("{prefix}-{}", Uuid::new_v4()));
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&path)
            .with_context(|| format!("cannot create transient directory {}", path.display()))?;
        Ok(Self { path })
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TransientDirectory {
    fn drop(&mut self) {
        if let Err(error) = fs::remove_dir_all(&self.path) {
            if error.kind() != io::ErrorKind::NotFound {
                tracing::warn!(
                    path = %self.path.display(),
                    %error,
                    "cannot remove transient renderer directory"
                );
            }
        }
    }
}

impl TransientFile {
    fn new(path: PathBuf) -> Self {
        Self { path }
    }
}

impl Drop for TransientFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

const fn lens_orientation(orientation: OutputOrientation) -> DecodedOrientation {
    match orientation {
        OutputOrientation::Native => DecodedOrientation::Native,
        OutputOrientation::Rotate180 => DecodedOrientation::Rotate180,
        OutputOrientation::Rotate90CounterClockwise => DecodedOrientation::Rotate90Ccw,
        OutputOrientation::Rotate90Clockwise => DecodedOrientation::Rotate90Cw,
    }
}

const fn oriented_dimensions(
    native_dimensions: [u32; 2],
    orientation: OutputOrientation,
) -> [u32; 2] {
    match orientation {
        OutputOrientation::Native | OutputOrientation::Rotate180 => native_dimensions,
        OutputOrientation::Rotate90CounterClockwise | OutputOrientation::Rotate90Clockwise => {
            [native_dimensions[1], native_dimensions[0]]
        }
    }
}

fn scale_preview_spatial_edits(
    edits: &[SpatialEdit],
    full_dimensions: [u32; 2],
    preview_dimensions: [u32; 2],
) -> Result<Vec<SpatialEdit>> {
    if full_dimensions.contains(&0) || preview_dimensions.contains(&0) {
        bail!("preview spatial-edit dimensions must be nonzero");
    }
    edits
        .iter()
        .map(|edit| match edit {
            SpatialEdit::Crop(crop) => {
                let (x, width) = scale_preview_interval(
                    crop.x,
                    crop.width,
                    full_dimensions[0],
                    preview_dimensions[0],
                    "x",
                )?;
                let (y, height) = scale_preview_interval(
                    crop.y,
                    crop.height,
                    full_dimensions[1],
                    preview_dimensions[1],
                    "y",
                )?;
                Ok(SpatialEdit::Crop(CropParameters {
                    x,
                    y,
                    width,
                    height,
                }))
            }
            SpatialEdit::Rotate(parameters) => Ok(SpatialEdit::Rotate(parameters.clone())),
            SpatialEdit::Mirror(parameters) => Ok(SpatialEdit::Mirror(parameters.clone())),
        })
        .collect()
}

fn scale_preview_interval(
    start: u32,
    length: u32,
    full_length: u32,
    preview_length: u32,
    axis: &str,
) -> Result<(u32, u32)> {
    if length == 0 {
        bail!("preview crop {axis} length must be nonzero");
    }
    let end = start
        .checked_add(length)
        .with_context(|| format!("preview crop {axis} range overflows"))?;
    if end > full_length {
        bail!(
            "preview crop {axis} range {start}..{end} is outside full-resolution length {full_length}"
        );
    }
    let scaled_start = round_scaled_coordinate(start, full_length, preview_length)?;
    let scaled_end = round_scaled_coordinate(end, full_length, preview_length)?;
    if scaled_end > scaled_start {
        return Ok((scaled_start, scaled_end - scaled_start));
    }
    // A valid sub-preview-pixel crop must remain visible. At the far edge,
    // move the one-pixel interval inward rather than creating an out-of-range
    // start equal to the preview dimension.
    Ok((scaled_start.min(preview_length - 1), 1))
}

fn round_scaled_coordinate(value: u32, source: u32, destination: u32) -> Result<u32> {
    if source == 0 || destination == 0 || value > source {
        bail!("invalid preview coordinate scaling domain");
    }
    let numerator = u128::from(value) * u128::from(destination);
    let denominator = u128::from(source);
    let quotient = numerator / denominator;
    let remainder = numerator % denominator;
    let rounded =
        if remainder * 2 > denominator || (remainder * 2 == denominator && quotient % 2 == 1) {
            quotient + 1
        } else {
            quotient
        };
    u32::try_from(rounded).context("scaled preview coordinate overflows u32")
}

fn is_monochrome_profile(slug: &str) -> bool {
    matches!(
        slug,
        "acros"
            | "acros-g-filter"
            | "acros-r-filter"
            | "acros-ye-filter"
            | "monochrome"
            | "monochrome-g-filter"
            | "monochrome-r-filter"
            | "monochrome-ye-filter"
    )
}

fn smoothstep(value: f64, low: f64, high: f64) -> f64 {
    let position = ((value - low) / (high - low)).clamp(0.0, 1.0);
    position * position * (3.0 - 2.0 * position)
}

fn preview_white_balance_gain_ratios(as_shot: [f32; 4], requested: [f32; 4]) -> Result<[f32; 3]> {
    let as_shot = normalized_libraw_gains(as_shot)?;
    let requested = normalized_libraw_gains(requested)?;
    let ratios = [
        requested[0] / as_shot[0],
        requested[1] / as_shot[1],
        requested[2] / as_shot[2],
    ];
    if ratios
        .iter()
        .any(|value| !value.is_finite() || *value <= 0.0)
    {
        bail!("interactive white-balance gain ratio is invalid");
    }
    Ok(ratios)
}

fn normalized_libraw_gains(mut values: [f32; 4]) -> Result<[f32; 3]> {
    if values.iter().any(|value| !value.is_finite())
        || values[..3].iter().any(|value| *value <= 0.0)
        || values[3] < 0.0
    {
        bail!("interactive white-balance multipliers are invalid");
    }
    if values[3] == 0.0 {
        values[3] = values[1];
    }
    let minimum = values.iter().copied().fold(f32::INFINITY, f32::min);
    if !minimum.is_finite() || minimum <= 0.0 {
        bail!("interactive white-balance normalization is invalid");
    }
    Ok([
        values[0] / minimum,
        values[1] / minimum,
        values[2] / minimum,
    ])
}

fn registered_fusion_mode(enabled: bool, scales: [f64; 3]) -> FusionMode {
    if enabled {
        FusionMode::RegisteredMerge {
            fitted_scales_to_primary: scales,
        }
    } else {
        FusionMode::PrimaryFallback
    }
}

fn develop_settings(settings: &DevelopSettingsRequest) -> DevelopSettings {
    DevelopSettings {
        exposure: f64::from(settings.exposure),
        contrast: f64::from(settings.contrast),
        highlights: f64::from(settings.highlights),
        shadows: f64::from(settings.shadows),
        whites: f64::from(settings.whites),
        blacks: f64::from(settings.blacks),
        vibrance: f64::from(settings.vibrance),
        saturation: f64::from(settings.saturation),
    }
}

fn temporary_sibling(final_path: &Path) -> Result<PathBuf> {
    let parent = final_path
        .parent()
        .with_context(|| format!("output has no parent: {}", final_path.display()))?;
    let name = final_path
        .file_name()
        .and_then(|value| value.to_str())
        .with_context(|| format!("output name is not UTF-8: {}", final_path.display()))?;
    Ok(parent.join(format!(".{name}.{}.tmp", Uuid::new_v4())))
}

fn create_staged_file(path: &Path) -> Result<File> {
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .with_context(|| format!("cannot create staged derivative {}", path.display()))
}

fn sync_staged_file(file: &File, path: &Path) -> Result<()> {
    file.set_permissions(fs::Permissions::from_mode(OUTPUT_MODE))
        .with_context(|| format!("cannot set permissions on {}", path.display()))?;
    file.sync_all()
        .with_context(|| format!("cannot sync staged derivative {}", path.display()))
}

fn sync_output_directories<'a>(paths: impl Iterator<Item = &'a PathBuf>) -> Result<()> {
    let mut directories = Vec::<PathBuf>::new();
    for path in paths {
        let parent = path
            .parent()
            .with_context(|| format!("output has no parent: {}", path.display()))?;
        if !directories.iter().any(|existing| existing == parent) {
            directories.push(parent.to_owned());
        }
    }
    for directory in directories {
        File::open(&directory)
            .and_then(|file| file.sync_all())
            .with_context(|| format!("cannot sync output directory {}", directory.display()))?;
    }
    Ok(())
}

fn path_string(path: &Path) -> Result<String> {
    path.to_str()
        .map(str::to_owned)
        .with_context(|| format!("path is not valid UTF-8: {}", path.display()))
}

fn asset_comment(path: &Path) -> Result<Vec<u8>> {
    let name = path
        .file_name()
        .and_then(|value| value.to_str())
        .with_context(|| format!("full-size output name is not UTF-8: {}", path.display()))?;
    let asset = name
        .split_once("_fullsize_fuji_")
        .map(|(asset, _)| asset)
        .context("full-size output does not contain a generated asset identity")?;
    let payload = format!("Immich-Fuji-Edit-ID={asset}").into_bytes();
    if payload.len() > usize::from(u16::MAX) - 2 {
        bail!("full-size JPEG identity comment is too long");
    }
    Ok(payload)
}

/// Inserts one JPEG COM marker after SOI without retaining another encoded
/// JPEG copy. The codec may split its write arbitrarily, so the first two
/// bytes are buffered until they can be validated.
struct JpegCommentWriter<'a, W: Write> {
    output: &'a mut W,
    comment: &'a [u8],
    prefix: [u8; 2],
    prefix_length: usize,
    inserted: bool,
}

impl<'a, W: Write> JpegCommentWriter<'a, W> {
    fn new(output: &'a mut W, comment: &'a [u8]) -> Result<Self> {
        if comment.len() > usize::from(u16::MAX) - 2 {
            bail!("JPEG comment is too long");
        }
        Ok(Self {
            output,
            comment,
            prefix: [0; 2],
            prefix_length: 0,
            inserted: false,
        })
    }

    fn insert(&mut self) -> io::Result<()> {
        if self.prefix != [0xff, 0xd8] {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "TurboJPEG output does not begin with JPEG SOI",
            ));
        }
        self.output.write_all(&self.prefix)?;
        self.output.write_all(&[0xff, 0xfe])?;
        self.output
            .write_all(&((self.comment.len() + 2) as u16).to_be_bytes())?;
        self.output.write_all(self.comment)?;
        self.inserted = true;
        Ok(())
    }

    fn finish(mut self) -> io::Result<()> {
        if !self.inserted {
            if self.prefix_length != 2 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "TurboJPEG output ended before JPEG SOI",
                ));
            }
            self.insert()?;
        }
        self.output.flush()
    }
}

impl<W: Write> Write for JpegCommentWriter<'_, W> {
    fn write(&mut self, mut buffer: &[u8]) -> io::Result<usize> {
        let input_length = buffer.len();
        if !self.inserted {
            let needed = 2 - self.prefix_length;
            let copied = needed.min(buffer.len());
            self.prefix[self.prefix_length..self.prefix_length + copied]
                .copy_from_slice(&buffer[..copied]);
            self.prefix_length += copied;
            buffer = &buffer[copied..];
            if self.prefix_length == 2 {
                self.insert()?;
            }
        }
        self.output.write_all(buffer)?;
        Ok(input_length)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.output.flush()
    }
}

#[cfg(test)]
mod tests {
    use crate::raw::{GeometryPlan, HeadroomNormalization, IdentifiedCamera};

    use super::*;

    fn preview_cache_identity<'a>(
        checksum: &'a str,
        camera_model: &'a str,
        decoder_fingerprint: &'a str,
        color_space: CacheColorSpace,
    ) -> CacheIdentity<'a> {
        CacheIdentity {
            source_checksum: checksum,
            camera_model,
            raw_width: 7_872,
            raw_height: 5_196,
            active_left: 12,
            active_top: 21,
            active_width: 7_728,
            active_height: 5_152,
            max_long_edge: 2_048,
            decoder_fingerprint,
            algorithm_version: WARM_PREVIEW_ALGORITHM_VERSION,
            lens_policy_version: WARM_PREVIEW_LENS_POLICY_VERSION,
            preserve_highlight_headroom: true,
            color_space,
        }
    }

    #[test]
    fn x100vi_camera_color_contract_invalidates_only_its_warm_cache() {
        let checksum = "a".repeat(64);
        let base_fingerprint = "rawpy-0.21.0;libraw-0.21.2;sha256-pinned";
        let old_x100vi = preview_cache_identity(
            &checksum,
            "X100VI",
            base_fingerprint,
            CacheColorSpace::LinearProphotoD50,
        )
        .key()
        .expect("old X100VI key");
        let (x100vi_fingerprint, x100vi_space) =
            warm_preview_decoder_contract("X100VI", base_fingerprint.to_owned());
        let new_x100vi =
            preview_cache_identity(&checksum, "X100VI", &x100vi_fingerprint, x100vi_space)
                .key()
                .expect("new X100VI key");
        assert_eq!(
            x100vi_fingerprint,
            format!("{base_fingerprint};output-color-0")
        );
        assert_eq!(x100vi_space, CacheColorSpace::CameraLinear);
        assert_ne!(old_x100vi, new_x100vi);

        let old_x_t5 = preview_cache_identity(
            &checksum,
            "X-T5",
            base_fingerprint,
            CacheColorSpace::LinearProphotoD50,
        )
        .key()
        .expect("old X-T5 key");
        let (x_t5_fingerprint, x_t5_space) =
            warm_preview_decoder_contract("X-T5", base_fingerprint.to_owned());
        let new_x_t5 = preview_cache_identity(&checksum, "X-T5", &x_t5_fingerprint, x_t5_space)
            .key()
            .expect("new X-T5 key");
        assert_eq!(x_t5_fingerprint, base_fingerprint);
        assert_eq!(x_t5_space, CacheColorSpace::LinearProphotoD50);
        assert_eq!(old_x_t5, new_x_t5);
    }

    #[test]
    fn optionally_validates_mraw_auxiliary_decode_contract() {
        let (Some(raw_path), Some(library_path)) = (
            std::env::var_os("FUJI_TEST_MRAW_CONTRACT_RAW"),
            std::env::var_os("FUJI_TEST_LIBRAW"),
        ) else {
            return;
        };
        let raw_path = PathBuf::from(raw_path);
        let decoder = InstalledLibRaw::load(Path::new(&library_path)).expect("load LibRaw");
        let container = parse_raf_multi_raw(&raw_path)
            .expect("parse M-RAW")
            .expect("M-RAW container");
        let options = DecodeOptions::default();
        let primary = decoder.decode(&raw_path, options).expect("decode primary");
        let temporary = tempfile::tempdir().expect("temporary wrappers");
        let mut observed_frame_local_normalization = false;
        for frame_index in 1..container.frames.len() as u32 {
            let wrapper_path = temporary.path().join(format!("frame{frame_index}.raf"));
            let mut source = File::open(&raw_path).expect("open M-RAW");
            let mut wrapper = OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .open(&wrapper_path)
                .expect("create wrapper");
            container
                .materialization_plan(frame_index)
                .expect("plan wrapper")
                .execute(&mut source, &mut wrapper, &mut vec![0_u8; 1024 * 1024])
                .expect("materialize wrapper");
            wrapper.sync_all().expect("sync wrapper");
            drop(wrapper);
            let decoded = decoder
                .decode(&wrapper_path, options)
                .expect("decode wrapper");
            observed_frame_local_normalization |=
                decoded.metadata.headroom != primary.metadata.headroom;
            validate_mraw_auxiliary_decode_contract(
                &decoded,
                [primary.width, primary.height],
                &primary.metadata,
                frame_index,
            )
            .expect("compatible M-RAW auxiliary contract");
        }
        assert!(
            observed_frame_local_normalization,
            "contract fixture must exercise frame-local headroom normalization"
        );
    }

    fn mraw_contract_fixture() -> DecodedRaw {
        DecodedRaw {
            width: 3_864,
            height: 2_576,
            pixels: Vec::new(),
            metadata: DecodeMetadata {
                source_path: PathBuf::from("fixture.raf"),
                rawpy_version: "0.21.0".to_owned(),
                libraw_version: [0, 21, 2],
                libraw_version_text: "0.21.2".to_owned(),
                libraw_library: PathBuf::from("libraw.so"),
                libraw_library_sha256: "fixture".to_owned(),
                identified_camera: IdentifiedCamera {
                    make: "Fujifilm".to_owned(),
                    model: "X100VI".to_owned(),
                    normalized_model: "X100VI".to_owned(),
                },
                camera_white_balance: [559.0, 302.0, 511.0, 0.0],
                applied_white_balance: [559.0, 302.0, 511.0, 0.0],
                geometry: GeometryPlan {
                    source_origin: [60, 6],
                    source_size: [7_752, 5_184],
                    target_origin: [12, 21],
                    target_size: [7_728, 5_152],
                    full_mosaic_size: [7_872, 5_196],
                    xtrans_phase_shift: [0, 3],
                    shifted_xtrans: [[0; 6]; 6],
                    xtrans_absolute: [[0; 6]; 6],
                },
                orientation: OutputOrientation::Native,
                half_size: true,
                headroom: HeadroomNormalization {
                    enabled: true,
                    libraw_user_saturation: Some(65_535),
                    black_levels: Some([1_031; 4]),
                    white_level: Some(16_383),
                    normalization_divisor: 15_352,
                    uint16_to_linear_scale: 1.0 / 15_352.0,
                },
            },
        }
    }

    #[test]
    fn mraw_contract_accepts_frame_local_headroom_normalization() {
        let primary = mraw_contract_fixture();
        let mut auxiliary = primary.clone();
        auxiliary.metadata.headroom.black_levels = Some([1_025; 4]);
        auxiliary.metadata.headroom.normalization_divisor = 15_358;
        auxiliary.metadata.headroom.uint16_to_linear_scale = 1.0 / 15_358.0;

        assert_ne!(auxiliary.metadata.headroom, primary.metadata.headroom);
        validate_mraw_auxiliary_decode_contract(
            &auxiliary,
            [primary.width, primary.height],
            &primary.metadata,
            1,
        )
        .expect("frame-local normalization must remain compatible");
    }

    #[test]
    fn mraw_contract_still_rejects_headroom_policy_changes() {
        let primary = mraw_contract_fixture();
        let mut disabled = primary.clone();
        disabled.metadata.headroom.enabled = false;
        disabled.metadata.headroom.libraw_user_saturation = None;
        let mut saturation = primary.clone();
        saturation.metadata.headroom.libraw_user_saturation = Some(16_383);

        for auxiliary in [disabled, saturation] {
            let error = validate_mraw_auxiliary_decode_contract(
                &auxiliary,
                [primary.width, primary.height],
                &primary.metadata,
                2,
            )
            .expect_err("headroom policy mismatch must fail");
            assert!(error.to_string().contains("highlight-headroom policy"));
        }
    }

    #[test]
    fn mraw_contract_still_rejects_structural_and_color_changes() {
        let primary = mraw_contract_fixture();

        let mut dimensions = primary.clone();
        dimensions.width -= 1;
        let mut geometry = primary.clone();
        geometry.metadata.geometry.target_origin[0] += 1;
        let mut white_balance = primary.clone();
        white_balance.metadata.applied_white_balance[0] += 1.0;

        for (auxiliary, expected_field) in [
            (dimensions, "dimensions"),
            (geometry, "active geometry"),
            (white_balance, "applied white balance"),
        ] {
            let error = validate_mraw_auxiliary_decode_contract(
                &auxiliary,
                [primary.width, primary.height],
                &primary.metadata,
                1,
            )
            .expect_err("incompatible M-RAW auxiliary must fail");
            assert!(error.to_string().contains(expected_field));
        }
    }

    #[test]
    fn request_settings_are_losslessly_promoted() {
        let request = DevelopSettingsRequest {
            exposure: 1.25,
            contrast: -42.0,
            highlights: 10.0,
            shadows: 20.0,
            whites: 30.0,
            blacks: -40.0,
            temperature: Some(6_500.0),
            tint: Some(2.0),
            vibrance: 50.0,
            saturation: -60.0,
        };
        let settings = develop_settings(&request);
        assert_eq!(settings.exposure, 1.25);
        assert_eq!(settings.contrast, -42.0);
        assert_eq!(settings.saturation, -60.0);
    }

    #[test]
    fn jpeg_comment_writer_handles_split_soi_without_copying_payload() {
        let mut encoded = Vec::new();
        {
            let mut writer = JpegCommentWriter::new(&mut encoded, b"fixture").expect("writer");
            writer.write_all(&[0xff]).expect("first SOI byte");
            writer
                .write_all(&[0xd8, 0xff, 0xdb, 1, 2])
                .expect("remaining JPEG");
            writer.finish().expect("finish");
        }
        assert_eq!(
            encoded,
            [
                &[0xff, 0xd8, 0xff, 0xfe, 0x00, 0x09][..],
                b"fixture",
                &[0xff, 0xdb, 1, 2],
            ]
            .concat()
        );
    }

    #[test]
    fn jpeg_comment_writer_rejects_non_jpeg_prefix() {
        let mut encoded = Vec::new();
        let mut writer = JpegCommentWriter::new(&mut encoded, b"fixture").expect("writer");
        assert!(writer.write_all(b"NO").is_err());
    }

    #[test]
    fn completed_analysis_cannot_force_disabled_fusion() {
        assert_eq!(
            registered_fusion_mode(false, [1.0, 4.0, 0.25]),
            FusionMode::PrimaryFallback
        );
        assert_eq!(
            registered_fusion_mode(true, [1.0, 4.0, 0.25]),
            FusionMode::RegisteredMerge {
                fitted_scales_to_primary: [1.0, 4.0, 0.25]
            }
        );
    }

    #[test]
    fn preview_crop_scales_canonical_full_resolution_edges() {
        let edits = vec![SpatialEdit::Crop(CropParameters {
            x: 2,
            y: 1,
            width: 4,
            height: 6,
        })];
        let scaled = scale_preview_spatial_edits(&edits, [8, 8], [3, 3]).expect("scaled crop");
        assert_eq!(
            scaled,
            vec![SpatialEdit::Crop(CropParameters {
                x: 1,
                y: 0,
                width: 1,
                height: 3,
            })]
        );

        let last_pixel = vec![SpatialEdit::Crop(CropParameters {
            x: 7,
            y: 7,
            width: 1,
            height: 1,
        })];
        assert_eq!(
            scale_preview_spatial_edits(&last_pixel, [8, 8], [3, 3]).expect("edge pixel"),
            vec![SpatialEdit::Crop(CropParameters {
                x: 2,
                y: 2,
                width: 1,
                height: 1,
            })]
        );
    }

    #[test]
    fn preview_crop_rejects_coordinates_outside_canonical_full_resolution() {
        let edits = vec![SpatialEdit::Crop(CropParameters {
            x: 7,
            y: 0,
            width: 2,
            height: 1,
        })];
        assert!(scale_preview_spatial_edits(&edits, [8, 8], [3, 3]).is_err());
    }

    #[test]
    fn staged_preview_can_be_read_without_publication_and_is_cleaned_on_drop() {
        let temporary = tempfile::tempdir().expect("temporary directory");
        let mut outputs = BTreeMap::new();
        for (name, contents) in [
            ("fullSize", b"full".as_slice()),
            ("preview", b"jpeg".as_slice()),
            ("thumbnail", b"thumb".as_slice()),
        ] {
            let staged = temporary.path().join(format!(".{name}.tmp"));
            fs::write(&staged, contents).expect("staged fixture");
            outputs.insert(
                name,
                StagedOutput {
                    staged,
                    final_path: temporary.path().join(format!("{name}.jpeg")),
                    width: 3,
                    height: 2,
                },
            );
        }
        let staged_paths = outputs
            .values()
            .map(|output| output.staged.clone())
            .collect::<Vec<_>>();
        let staged = StagedCommit {
            outputs,
            camera_model: "X-T5".to_owned(),
            profile_slug: "nostalgic-neg".to_owned(),
            render_revision: "a".repeat(64),
            highlight_headroom_effective: true,
            multi_raw_fusion_enabled: false,
            full_resolution_demosaic: false,
            published: false,
        };
        let preview = staged.read_staged_preview().expect("read preview");
        assert_eq!(preview.jpeg, b"jpeg");
        assert_eq!([preview.width, preview.height], [3, 2]);
        drop(staged);
        assert!(staged_paths.iter().all(|path| !path.exists()));
        assert!(["fullSize.jpeg", "preview.jpeg", "thumbnail.jpeg"]
            .iter()
            .all(|name| !temporary.path().join(name).exists()));
    }
}
