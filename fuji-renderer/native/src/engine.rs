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

use crate::codec::{JpegOptions, TurboJpeg, WebP, WebPOptions};
use crate::color::CreativeProfile;
use crate::config::RendererConfig;
use crate::develop::DevelopSettings;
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
    DerivativeSettings, DevelopSettingsRequest, ImageFormat, OutputResult, RenderRequest,
    RenderResponse, RenderSummary,
};
use crate::noise::iso::camera_iso_speed;
use crate::noise::{default_chroma_denoise_strength, ColorNoiseOptions, OpenCvColorNoiseReducer};
use crate::path_policy::CanonicalRenderOutputs;
use crate::pipeline::{render_tiles, CacheRowSource, TileRenderOptions};
use crate::profiles::ProfileBundle;
use crate::raf::{parse_raf_metadata, parse_raf_multi_raw, MultiRawContainer};
use crate::raw::{
    DecodeMetadata, DecodeOptions, DecodedRaw, InstalledLibRaw, OutputOrientation, WhiteBalance,
};
use crate::source::{DevelopedLinearSource, PreparedRawSource};
use crate::white_balance::{
    relative_forward_matrix_correction, resolve_camera_white_balance, WhiteBalanceMatrix,
};

const FULL_SIZE_QUALITY: u8 = 95;
const OUTPUT_MODE: u32 = 0o664;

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
        Ok(Self {
            decoder: Arc::new(decoder),
            profiles: Arc::new(profiles),
            jpeg,
            webp,
            noise,
            hdr,
            cache_root: config.cache_root.clone(),
            tile_options,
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
        if [decoded.width, decoded.height] != primary_dimensions
            || decoded.metadata.identified_camera != primary_metadata.identified_camera
            || decoded.metadata.geometry != primary_metadata.geometry
            || decoded.metadata.orientation != primary_metadata.orientation
            || decoded.metadata.half_size != primary_metadata.half_size
            || decoded.metadata.applied_white_balance != primary_metadata.applied_white_balance
            || decoded.metadata.headroom != primary_metadata.headroom
        {
            bail!("decoded M-RAW frame {frame_index} differs from the primary decode contract");
        }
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
        let correction =
            relative_forward_matrix_correction(&dcp, resolution.as_shot_xy, resolution.resolved_xy)
                .context("cannot resolve Temperature/Tint ForwardMatrix")?;
        Ok((
            WhiteBalance::User(resolution.libraw_user_multipliers),
            Some(correction),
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
                    "cannot remove transient M-RAW directory"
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
    use super::*;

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
}
