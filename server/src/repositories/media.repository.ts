import { Injectable } from '@nestjs/common';
import { ExifDateTime, exiftool, WriteTags } from 'exiftool-vendored';
import ffmpeg, { FfprobeData, FfprobeStream } from 'fluent-ffmpeg';
import _ from 'lodash';
import { Duration } from 'luxon';
import { spawn } from 'node:child_process';
import { randomUUID } from 'node:crypto';
import fs from 'node:fs/promises';
import { Writable } from 'node:stream';
import { setTimeout as delay } from 'node:timers/promises';
import sharp from 'sharp';
import { ORIENTATION_TO_SHARP_ROTATION } from 'src/constants';
import { Exif } from 'src/database';
import {
  AssetEditAction,
  AssetEditActionItem,
  FujiDevelopParameters,
  FujiDevelopProcessModel,
  FujiProfileSlug,
} from 'src/dtos/editing.dto';
import {
  AacProfile,
  Av1Profile,
  ColorMatrix,
  ColorPrimaries,
  Colorspace,
  ColorTransfer,
  DvProfile,
  DvSignalCompatibility,
  H264Profile,
  HevcProfile,
  ImageFormat,
  LogLevel,
  RawExtractedFormat,
} from 'src/enum';
import { LoggingRepository } from 'src/repositories/logging.repository';
import {
  DecodeToBufferOptions,
  GenerateThumbhashOptions,
  GenerateThumbnailOptions,
  ImageDimensions,
  ProbeOptions,
  TranscodeCommand,
  VideoInfo,
  VideoPacketInfo,
} from 'src/types';
import { getSpatialAssetEdits, SpatialAssetEdit } from 'src/utils/editor';
import { handlePromiseError } from 'src/utils/misc';
import { createAffineMatrix } from 'src/utils/transform';

const probe = (input: string, options: string[]): Promise<FfprobeData> =>
  new Promise((resolve, reject) =>
    ffmpeg.ffprobe(input, options, (error, data) => (error ? reject(error) : resolve(data))),
  );

const pascalCase = (str: string) => _.upperFirst(_.camelCase(str.toLowerCase()));

type ProgressEvent = {
  frames: number;
  currentFps: number;
  currentKbps: number;
  targetSize: number;
  timemark: string;
  percent?: number;
};

export type ExtractResult = {
  buffer: Buffer;
  format: RawExtractedFormat;
};

type FujiRenderSettings = Omit<FujiDevelopParameters, 'profileSlug' | 'processModel'>;

type FujiRenderOutputOptions = {
  format: ImageFormat;
  quality: number;
  progressive: boolean;
  size: number;
};

export type FujiRenderRequest = {
  inputPath: string;
  profileSlug: FujiProfileSlug;
  renderRevision: string;
  renderScale: number;
  settings: FujiRenderSettings;
  spatialEdits: SpatialAssetEdit[];
  outputs: {
    fullSizePath: string;
    previewPath: string;
    thumbnailPath: string;
  };
  image: {
    preview: FujiRenderOutputOptions;
    thumbnail: FujiRenderOutputOptions;
  };
};

export type FujiPreviewRequest = {
  requestId: string;
  sourceId: string;
  inputPath: string;
  sourceChecksum: string;
  recipeRevision: string;
  profileSlug: FujiProfileSlug;
  renderScale: number;
  settings: FujiRenderSettings;
  spatialEdits: SpatialAssetEdit[];
  image: {
    format: ImageFormat.Jpeg;
    quality: number;
    size: number;
  };
};

export type FujiPrepareRequest = {
  sourceId: string;
  inputPath: string;
  sourceChecksum: string;
  maxLongEdge: number;
};

export type FujiPrepareResponse = ImageDimensions & {
  cacheKey: string;
  state: 'ready';
  cameraModel: 'X-T5' | 'X100VI';
  cacheHit: boolean;
  elapsedMs: number;
};

export type FujiPreviewResponse = ImageDimensions & {
  data: Buffer;
  requestId: string;
  recipeRevision: string;
};

export const FujiPreviewHeader = {
  RequestId: 'x-fuji-request-id',
  RecipeRevision: 'x-fuji-recipe-revision',
  Width: 'x-fuji-image-width',
  Height: 'x-fuji-image-height',
} as const;

const FUJI_PREVIEW_MAX_BYTES = 16 * 1024 * 1024;
const LOWER_HEX_64 = /^[0-9a-f]{64}$/;

type FujiRenderedFile = ImageDimensions & { path: string };

export type FujiProfileMetadata = {
  /** Canonical value persisted in Immich's asset_exif.filmMode column. */
  filmMode: string;
  /** Raw Fujifilm MakerNote FilmMode (0x1401) value. */
  filmModeCode: number;
  /** Raw Fujifilm MakerNote Saturation (0x1003) value. */
  saturationCode: number;
};

const FUJI_COLOR_SATURATION_CODE = 0x8000;
const FUJI_PROVIA_FILM_MODE_CODE = 0x000;

/**
 * Canonical metadata for every profile the independent Fuji renderer accepts.
 *
 * Fujifilm records colour simulations in MakerNote FilmMode. ACROS,
 * Monochrome, and Sepia instead retain PROVIA in FilmMode and encode their
 * identity in MakerNote Saturation. Keep the human-readable labels aligned
 * with Immich's existing EXIF-to-film-simulation presentation vocabulary.
 */
export const FUJI_PROFILE_METADATA: Record<FujiProfileSlug, FujiProfileMetadata> = {
  [FujiProfileSlug.ProviaStandard]: {
    filmMode: 'PROVIA/Standard',
    filmModeCode: 0x000,
    saturationCode: FUJI_COLOR_SATURATION_CODE,
  },
  [FujiProfileSlug.VelviaVivid]: {
    filmMode: 'Velvia/Vivid',
    filmModeCode: 0x200,
    saturationCode: FUJI_COLOR_SATURATION_CODE,
  },
  [FujiProfileSlug.AstiaSoft]: {
    filmMode: 'ASTIA/Soft',
    filmModeCode: 0x120,
    saturationCode: FUJI_COLOR_SATURATION_CODE,
  },
  [FujiProfileSlug.ClassicChrome]: {
    filmMode: 'CLASSIC CHROME',
    filmModeCode: 0x600,
    saturationCode: FUJI_COLOR_SATURATION_CODE,
  },
  [FujiProfileSlug.RealaAceV2]: {
    filmMode: 'REALA ACE',
    filmModeCode: 0xb00,
    saturationCode: FUJI_COLOR_SATURATION_CODE,
  },
  [FujiProfileSlug.ProNegHi]: {
    filmMode: 'PRO Neg. Hi',
    filmModeCode: 0x501,
    saturationCode: FUJI_COLOR_SATURATION_CODE,
  },
  [FujiProfileSlug.ProNegStd]: {
    filmMode: 'PRO Neg. Std',
    filmModeCode: 0x500,
    saturationCode: FUJI_COLOR_SATURATION_CODE,
  },
  [FujiProfileSlug.ClassicNeg]: {
    filmMode: 'Classic Neg.',
    filmModeCode: 0x800,
    saturationCode: FUJI_COLOR_SATURATION_CODE,
  },
  [FujiProfileSlug.NostalgicNeg]: {
    filmMode: 'Nostalgic Neg.',
    filmModeCode: 0xa00,
    saturationCode: FUJI_COLOR_SATURATION_CODE,
  },
  [FujiProfileSlug.EternaCinema]: {
    filmMode: 'ETERNA/Cinema',
    filmModeCode: 0x700,
    saturationCode: FUJI_COLOR_SATURATION_CODE,
  },
  [FujiProfileSlug.BleachBypass]: {
    filmMode: 'ETERNA BLEACH BYPASS',
    filmModeCode: 0x900,
    saturationCode: FUJI_COLOR_SATURATION_CODE,
  },
  [FujiProfileSlug.Acros]: { filmMode: 'ACROS', filmModeCode: FUJI_PROVIA_FILM_MODE_CODE, saturationCode: 0x500 },
  [FujiProfileSlug.AcrosGFilter]: {
    filmMode: 'ACROS+G Filter',
    filmModeCode: FUJI_PROVIA_FILM_MODE_CODE,
    saturationCode: 0x503,
  },
  [FujiProfileSlug.AcrosRFilter]: {
    filmMode: 'ACROS+R Filter',
    filmModeCode: FUJI_PROVIA_FILM_MODE_CODE,
    saturationCode: 0x501,
  },
  [FujiProfileSlug.AcrosYeFilter]: {
    filmMode: 'ACROS+Ye Filter',
    filmModeCode: FUJI_PROVIA_FILM_MODE_CODE,
    saturationCode: 0x502,
  },
  [FujiProfileSlug.Monochrome]: {
    filmMode: 'MONOCHROME',
    filmModeCode: FUJI_PROVIA_FILM_MODE_CODE,
    saturationCode: 0x300,
  },
  [FujiProfileSlug.MonochromeGFilter]: {
    filmMode: 'MONOCHROME+G Filter',
    filmModeCode: FUJI_PROVIA_FILM_MODE_CODE,
    saturationCode: 0x303,
  },
  [FujiProfileSlug.MonochromeRFilter]: {
    filmMode: 'MONOCHROME+R Filter',
    filmModeCode: FUJI_PROVIA_FILM_MODE_CODE,
    saturationCode: 0x301,
  },
  [FujiProfileSlug.MonochromeYeFilter]: {
    filmMode: 'MONOCHROME+Ye Filter',
    filmModeCode: FUJI_PROVIA_FILM_MODE_CODE,
    saturationCode: 0x302,
  },
  [FujiProfileSlug.Sepia]: {
    filmMode: 'SEPIA',
    filmModeCode: FUJI_PROVIA_FILM_MODE_CODE,
    saturationCode: 0x310,
  },
};

export const getFujiProfileMetadata = (profileSlug: FujiProfileSlug): FujiProfileMetadata =>
  FUJI_PROFILE_METADATA[profileSlug];

export type FujiRenderResponse = ImageDimensions & {
  outputPath: string;
  profileSlug: FujiProfileSlug;
  rendererVersion: FujiDevelopProcessModel;
  rendererRelease: string;
  renderRevision: string;
  outputs: {
    fullSize: FujiRenderedFile;
    preview: FujiRenderedFile;
    thumbnail: FujiRenderedFile;
  };
  renderSummary: {
    processModel: FujiDevelopProcessModel;
    cameraModel: 'X-T5' | 'X100VI';
    fullResolutionDemosaic: boolean;
    rawHighlightHeadroomEffective: boolean;
    multiRawFusionEnabled: boolean;
  };
};

const supportedFujiCameraModels = new Set(['X-T5', 'X100VI']);

export class FujiRenderSupersededError extends Error {
  constructor() {
    super('Fuji render was superseded by a newer edit revision');
    this.name = FujiRenderSupersededError.name;
  }
}

export class FujiPreviewQueueFullError extends Error {
  constructor() {
    super('Fuji preview render queue is full');
    this.name = FujiPreviewQueueFullError.name;
  }
}

const isObject = (value: unknown): value is Record<string, unknown> =>
  typeof value === 'object' && value !== null && !Array.isArray(value);

const isRenderedFile = (value: unknown, expectedPath: string): value is FujiRenderedFile =>
  isObject(value) &&
  value.path === expectedPath &&
  Number.isSafeInteger(value.width) &&
  Number(value.width) > 0 &&
  Number.isSafeInteger(value.height) &&
  Number(value.height) > 0;

const parsePreviewDimension = (value: string | null, name: string, maximum: number) => {
  if (!value || !/^[1-9][0-9]*$/.test(value)) {
    throw new Error(`Fuji preview response has an invalid ${name} header`);
  }

  const dimension = Number(value);
  if (!Number.isSafeInteger(dimension) || dimension > maximum) {
    throw new Error(`Fuji preview response has an invalid ${name} header`);
  }
  return dimension;
};

const readBoundedResponse = async (response: Response, maximumBytes: number): Promise<Buffer> => {
  const contentLength = response.headers.get('content-length');
  let declaredLength: number | undefined;
  if (contentLength !== null) {
    if (!/^(?:0|[1-9][0-9]*)$/.test(contentLength)) {
      throw new Error('Fuji preview response has an invalid content-length header');
    }
    declaredLength = Number(contentLength);
    if (!Number.isSafeInteger(declaredLength) || declaredLength > maximumBytes) {
      throw new Error('Fuji preview response exceeds the size limit');
    }
  }

  if (!response.body) {
    throw new Error('Fuji preview response has no body');
  }

  const reader = response.body.getReader();
  const chunks: Uint8Array[] = [];
  let total = 0;
  try {
    while (true) {
      const { done, value } = await reader.read();
      if (done) {
        break;
      }
      total += value.byteLength;
      if (total > maximumBytes) {
        await reader.cancel();
        throw new Error('Fuji preview response exceeds the size limit');
      }
      chunks.push(value);
    }
  } finally {
    reader.releaseLock();
  }

  if (declaredLength !== undefined && total !== declaredLength) {
    throw new Error('Fuji preview response content-length does not match its body');
  }
  return Buffer.concat(chunks, total);
};

export const getFujiRendererTimeout = () => {
  const configured = Number(process.env.IMMICH_FUJI_RENDERER_TIMEOUT_MS ?? '');
  return Number.isSafeInteger(configured) && configured > 0 ? configured : 30 * 60 * 1000;
};

const getFujiRendererBaseUrl = () => {
  if (process.env.IMMICH_FUJI_RENDERER_ENABLED !== 'true') {
    throw new Error('Fuji RAW renderer is not enabled');
  }
  const baseUrl = process.env.IMMICH_FUJI_RENDERER_URL?.trim();
  if (!baseUrl) {
    throw new Error('IMMICH_FUJI_RENDERER_URL is not configured');
  }
  return baseUrl;
};

const getFujiRendererCleanupBaseUrl = () => {
  const baseUrl = process.env.IMMICH_FUJI_RENDERER_URL?.trim();
  if (!baseUrl) {
    throw new Error('IMMICH_FUJI_RENDERER_URL is not configured for pending Fuji cleanup');
  }
  return baseUrl;
};

@Injectable()
export class MediaRepository {
  constructor(private logger: LoggingRepository) {
    this.logger.setContext(MediaRepository.name);
    sharp.concurrency(0);
    sharp.cache({ files: 0 });
  }

  async renderFujiRaw(request: FujiRenderRequest): Promise<FujiRenderResponse> {
    const baseUrl = getFujiRendererBaseUrl();

    if (!Number.isFinite(request.renderScale) || request.renderScale <= 0 || request.renderScale > 1) {
      throw new Error('Fuji render scale must be greater than zero and at most one');
    }

    const endpoint = new URL('render', baseUrl.endsWith('/') ? baseUrl : `${baseUrl}/`);
    const response = await fetch(endpoint, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify(request),
      signal: AbortSignal.timeout(getFujiRendererTimeout()),
    });

    if (response.status === 409) {
      throw new FujiRenderSupersededError();
    }

    if (!response.ok) {
      const responseText = await response.text();
      const detail = responseText.slice(0, 500);
      throw new Error(`Fuji renderer request failed with status ${response.status}${detail ? `: ${detail}` : ''}`);
    }

    const result: unknown = await response.json();
    const expectedFullResolutionDemosaic = request.renderScale > 0.5;
    if (
      !isObject(result) ||
      result.outputPath !== request.outputs.fullSizePath ||
      result.profileSlug !== request.profileSlug ||
      result.renderRevision !== request.renderRevision ||
      result.rendererVersion !== FujiDevelopProcessModel.LightroomPv2012IndependentV6 ||
      typeof result.rendererRelease !== 'string' ||
      result.rendererRelease.trim().length === 0 ||
      !Number.isSafeInteger(result.width) ||
      Number(result.width) <= 0 ||
      !Number.isSafeInteger(result.height) ||
      Number(result.height) <= 0 ||
      !isObject(result.outputs) ||
      !isRenderedFile(result.outputs.fullSize, request.outputs.fullSizePath) ||
      result.width !== result.outputs.fullSize.width ||
      result.height !== result.outputs.fullSize.height ||
      !isRenderedFile(result.outputs.preview, request.outputs.previewPath) ||
      !isRenderedFile(result.outputs.thumbnail, request.outputs.thumbnailPath) ||
      !isObject(result.renderSummary) ||
      result.renderSummary.processModel !== FujiDevelopProcessModel.LightroomPv2012IndependentV6 ||
      typeof result.renderSummary.cameraModel !== 'string' ||
      !supportedFujiCameraModels.has(result.renderSummary.cameraModel) ||
      result.renderSummary.fullResolutionDemosaic !== expectedFullResolutionDemosaic ||
      typeof result.renderSummary.rawHighlightHeadroomEffective !== 'boolean' ||
      typeof result.renderSummary.multiRawFusionEnabled !== 'boolean'
    ) {
      throw new Error('Fuji renderer returned an invalid response');
    }

    return result as unknown as FujiRenderResponse;
  }

  /**
   * Attach the immutable source metadata to a completed full-size Fuji JPEG,
   * then patch fields whose meaning changed during development.
   *
   * Both ExifTool operations are intentionally fatal. The caller invokes this
   * before hashing or publication, so a partial or rejected metadata write can
   * never produce a published asset whose bytes and database recipe disagree.
   */
  async writeFujiRenderMetadata({
    sourcePath,
    outputPath,
    assetId,
    profileSlug,
    width,
    height,
  }: {
    sourcePath: string;
    outputPath: string;
    assetId: string;
    profileSlug: FujiProfileSlug;
    width: number;
    height: number;
  }): Promise<void> {
    if (!Number.isSafeInteger(width) || width <= 0 || !Number.isSafeInteger(height) || height <= 0) {
      throw new Error('Fuji metadata dimensions must be positive integers');
    }
    const escapedAssetId = assetId.replaceAll(/[.*+?^${}()|[\]\\]/g, '\\$&');
    const expectedName = new RegExp(`(?:^|/)${escapedAssetId}_fullsize_fuji_[0-9a-f]{64}_edited\\.jpeg$`);
    if (!expectedName.test(outputPath)) {
      throw new Error('Fuji metadata output path does not match the generated asset UUID');
    }

    const metadata = getFujiProfileMetadata(profileSlug);

    // Keep original groups (including the Fujifilm MakerNote block) instead of
    // flattening the RAF metadata into ExifTool's preferred JPEG groups.
    await exiftool.write(
      outputPath,
      {},
      {
        ignoreMinorErrors: true,
        writeArgs: [
          '-TagsFromFile',
          sourcePath,
          '-all:all',
          // The rendered JPEG's COM marker binds otherwise identical pixels to
          // their generated Immich asset. Never replace it with a source comment.
          '--Comment',
          // The renderer emits sRGB; retaining a source profile would make the
          // copied metadata contradict the output pixels.
          '--ICC_Profile',
          '-overwrite_original',
        ],
      },
    );

    // Use fully qualified raw tag names. A combined copy-and-override command
    // leaves the source MakerNote value in place, so this must remain a second
    // ExifTool write after the source metadata has landed.
    await exiftool.write(
      outputPath,
      {},
      {
        ignoreMinorErrors: true,
        writeArgs: [
          `-FujiFilm:FilmMode#=${metadata.filmModeCode}`,
          `-FujiFilm:Saturation#=${metadata.saturationCode}`,
          '-IFD0:Orientation#=1',
          '-IFD1:Orientation#=1',
          `-ExifIFD:ExifImageWidth=${width}`,
          `-ExifIFD:ExifImageHeight=${height}`,
          '-ExifIFD:ColorSpace#=1',
          '-overwrite_original',
        ],
      },
    );
  }

  async prepareFujiPreview(request: FujiPrepareRequest, cancellation?: AbortSignal): Promise<FujiPrepareResponse> {
    const baseUrl = getFujiRendererBaseUrl();
    if (!Number.isSafeInteger(request.maxLongEdge) || request.maxLongEdge <= 0 || request.maxLongEdge > 16_384) {
      throw new Error('Fuji preview cache long edge must be an integer between 1 and 16384');
    }
    const endpoint = new URL('prepare', baseUrl.endsWith('/') ? baseUrl : `${baseUrl}/`);
    const response = await fetch(endpoint, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify(request),
      signal: cancellation
        ? AbortSignal.any([cancellation, AbortSignal.timeout(getFujiRendererTimeout())])
        : AbortSignal.timeout(getFujiRendererTimeout()),
    });

    if (response.status === 409) {
      throw new FujiRenderSupersededError();
    }
    if (response.status === 429) {
      throw new FujiPreviewQueueFullError();
    }
    if (!response.ok) {
      const responseText = await response.text();
      const detail = responseText.slice(0, 500);
      throw new Error(`Fuji preview preparation failed with status ${response.status}${detail ? `: ${detail}` : ''}`);
    }

    const result: unknown = await response.json();
    if (
      !isObject(result) ||
      typeof result.cacheKey !== 'string' ||
      !LOWER_HEX_64.test(result.cacheKey) ||
      result.state !== 'ready' ||
      typeof result.cameraModel !== 'string' ||
      !supportedFujiCameraModels.has(result.cameraModel) ||
      !Number.isSafeInteger(result.width) ||
      Number(result.width) <= 0 ||
      Number(result.width) > request.maxLongEdge ||
      !Number.isSafeInteger(result.height) ||
      Number(result.height) <= 0 ||
      Number(result.height) > request.maxLongEdge ||
      typeof result.cacheHit !== 'boolean' ||
      !Number.isSafeInteger(result.elapsedMs) ||
      Number(result.elapsedMs) < 0
    ) {
      throw new Error('Fuji preview preparation returned an invalid response');
    }
    return result as unknown as FujiPrepareResponse;
  }

  async renderFujiPreview(request: FujiPreviewRequest, cancellation?: AbortSignal): Promise<FujiPreviewResponse> {
    const baseUrl = getFujiRendererBaseUrl();
    if (!Number.isFinite(request.renderScale) || request.renderScale <= 0 || request.renderScale > 0.5) {
      throw new Error('Fuji preview render scale must be greater than zero and at most one half');
    }
    const endpoint = new URL('preview', baseUrl.endsWith('/') ? baseUrl : `${baseUrl}/`);
    const response = await fetch(endpoint, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify(request),
      signal: cancellation
        ? AbortSignal.any([cancellation, AbortSignal.timeout(getFujiRendererTimeout())])
        : AbortSignal.timeout(getFujiRendererTimeout()),
    });

    if (response.status === 409) {
      throw new FujiRenderSupersededError();
    }
    if (response.status === 429) {
      throw new FujiPreviewQueueFullError();
    }
    if (!response.ok) {
      const responseText = await response.text();
      const detail = responseText.slice(0, 500);
      throw new Error(`Fuji preview request failed with status ${response.status}${detail ? `: ${detail}` : ''}`);
    }

    if (response.headers.get('content-type')?.split(';', 1)[0].trim().toLowerCase() !== 'image/jpeg') {
      throw new Error('Fuji preview response is not a JPEG');
    }
    const requestId = response.headers.get(FujiPreviewHeader.RequestId);
    const recipeRevision = response.headers.get(FujiPreviewHeader.RecipeRevision);
    if (requestId !== request.requestId || recipeRevision !== request.recipeRevision) {
      throw new Error('Fuji preview response does not match the request');
    }
    const width = parsePreviewDimension(response.headers.get(FujiPreviewHeader.Width), 'width', request.image.size);
    const height = parsePreviewDimension(response.headers.get(FujiPreviewHeader.Height), 'height', request.image.size);
    const data = await readBoundedResponse(response, FUJI_PREVIEW_MAX_BYTES);
    if (data.length < 4 || data[0] !== 0xff || data[1] !== 0xd8 || data.at(-2) !== 0xff || data.at(-1) !== 0xd9) {
      throw new Error('Fuji preview response has invalid JPEG framing');
    }

    return { data, requestId, recipeRevision, width, height };
  }

  async cleanupFujiRenderedFiles(paths: string[]): Promise<void> {
    const requestedPaths = [...new Set(paths)];
    if (requestedPaths.length === 0) {
      return;
    }
    if (requestedPaths.length > 64) {
      throw new Error('Fuji renderer cleanup accepts at most 64 paths');
    }

    const baseUrl = getFujiRendererCleanupBaseUrl();

    const endpoint = new URL('cleanup', baseUrl.endsWith('/') ? baseUrl : `${baseUrl}/`);
    const response = await fetch(endpoint, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ paths: requestedPaths }),
      signal: AbortSignal.timeout(getFujiRendererTimeout()),
    });

    if (!response.ok) {
      const responseText = await response.text();
      const detail = responseText.slice(0, 500);
      throw new Error(`Fuji renderer cleanup failed with status ${response.status}${detail ? `: ${detail}` : ''}`);
    }

    const result: unknown = await response.json();
    if (
      !isObject(result) ||
      !Array.isArray(result.removedPaths) ||
      result.removedPaths.some((path) => typeof path !== 'string') ||
      !Array.isArray(result.missingPaths) ||
      result.missingPaths.some((path) => typeof path !== 'string')
    ) {
      throw new Error('Fuji renderer returned an invalid cleanup response');
    }

    const handledPaths = [...result.removedPaths, ...result.missingPaths];
    if (
      handledPaths.length !== requestedPaths.length ||
      new Set(handledPaths).size !== requestedPaths.length ||
      requestedPaths.some((path) => !handledPaths.includes(path))
    ) {
      throw new Error('Fuji renderer cleanup response did not account for every requested path');
    }
  }

  /**
   *
   * @param input file path to the input image
   * @returns ExtractResult if succeeded, or null if failed
   */
  async extract(input: string): Promise<ExtractResult | null> {
    for (const { tag, format } of [
      { tag: 'JpgFromRaw2', format: RawExtractedFormat.Jpeg },
      { tag: 'JpgFromRaw', format: RawExtractedFormat.Jpeg },
      { tag: 'PreviewJXL', format: RawExtractedFormat.Jxl },
      { tag: 'PreviewImage', format: RawExtractedFormat.Jpeg },
    ]) {
      try {
        const buffer = await exiftool.extractBinaryTagToBuffer(tag, input);
        this.logger.debug(`Successfully extracted ${tag} buffer from image`);
        return { buffer, format };
      } catch (error: any) {
        this.logger.debug(`Could not extract ${tag} buffer from image: ${error}`);
      }
    }
    return null;
  }

  async writeExif(tags: Partial<Exif>, output: string): Promise<boolean> {
    try {
      const tagsToWrite: WriteTags = {
        ExifImageWidth: tags.exifImageWidth,
        ExifImageHeight: tags.exifImageHeight,
        DateTimeOriginal: tags.dateTimeOriginal && ExifDateTime.fromMillis(tags.dateTimeOriginal.getTime()),
        ModifyDate: tags.modifyDate && ExifDateTime.fromMillis(tags.modifyDate.getTime()),
        TimeZone: tags.timeZone,
        GPSLatitude: tags.latitude,
        GPSLongitude: tags.longitude,
        ProjectionType: tags.projectionType,
        City: tags.city,
        Country: tags.country,
        Make: tags.make,
        Model: tags.model,
        LensModel: tags.lensModel,
        Fnumber: tags.fNumber?.toFixed(1),
        FocalLength: tags.focalLength?.toFixed(1),
        ISO: tags.iso,
        ExposureTime: tags.exposureTime,
        ProfileDescription: tags.profileDescription,
        ColorSpace: tags.colorspace,
        Rating: tags.rating === null ? 0 : tags.rating,
        // specially convert Orientation to numeric Orientation# for exiftool
        'Orientation#': tags.orientation ? Number(tags.orientation) : undefined,
      };

      await exiftool.write(output, tagsToWrite, {
        ignoreMinorErrors: true,
        writeArgs: ['-overwrite_original'],
      });
      return true;
    } catch (error: any) {
      this.logger.warn(`Could not write exif data to image: ${error.message}`);
      return false;
    }
  }

  async copyTagGroup(tagGroup: string, source: string, target: string): Promise<boolean> {
    try {
      await exiftool.write(
        target,
        {},
        {
          ignoreMinorErrors: true,
          writeArgs: ['-TagsFromFile', source, `-${tagGroup}:all>${tagGroup}:all`, '-overwrite_original'],
        },
      );
      return true;
    } catch (error: any) {
      this.logger.warn(`Could not copy tag data to image: ${error.message}`);
      return false;
    }
  }

  decodeImage(input: string | Buffer, options: DecodeToBufferOptions) {
    return this.getImageDecodingPipeline(input, options).raw().toBuffer({ resolveWithObject: true });
  }

  private applyEdits(pipeline: sharp.Sharp, edits: AssetEditActionItem[]): sharp.Sharp {
    edits = getSpatialAssetEdits(edits);
    const crop = edits.find((edit) => edit.action === 'crop');
    if (crop) {
      pipeline = pipeline.extract({
        left: Math.round(crop.parameters.x),
        top: Math.round(crop.parameters.y),
        width: Math.round(crop.parameters.width),
        height: Math.round(crop.parameters.height),
      });
    }

    const affineEditOperations = edits.filter(
      (edit) => edit.action === AssetEditAction.Rotate || edit.action === AssetEditAction.Mirror,
    );
    if (affineEditOperations.length > 0) {
      const { a, b, c, d } = createAffineMatrix(affineEditOperations);
      pipeline = pipeline.affine([
        [a, b],
        [c, d],
      ]);
    }

    return pipeline;
  }

  async generateThumbnail(input: string | Buffer, options: GenerateThumbnailOptions, output: string): Promise<void> {
    // Finish encoding before opening any destination file. In particular, a
    // failed retry must never truncate the currently published derivative.
    const encoded = await this.getImageDecodingPipeline(input, options)
      .toFormat(options.format, {
        quality: options.quality,
        // this is default in libvips (except the threshold is 90), but we need to set it manually in sharp
        chromaSubsampling: options.quality >= 80 ? '4:4:4' : '4:2:0',
        progressive: options.progressive,
      })
      .toBuffer();

    const temporary = `${output}.${randomUUID()}.tmp`;
    try {
      const file = await fs.open(temporary, 'wx+');
      try {
        await file.writeFile(encoded);
        await file.sync();
        const verified = Buffer.alloc(encoded.length);
        let offset = 0;
        while (offset < verified.length) {
          const { bytesRead } = await file.read(verified, offset, verified.length - offset, offset);
          if (bytesRead === 0) {
            break;
          }
          offset += bytesRead;
        }
        if (offset !== encoded.length || !verified.equals(encoded)) {
          throw new Error(`Generated image failed write verification: ${output}`);
        }
      } finally {
        await file.close();
      }
      await fs.rename(temporary, output);
      // The shared filesystem must expose the complete file before clients or
      // downstream workers can be told it is ready.
      for (let attempt = 0; ; attempt++) {
        try {
          if (!(await fs.readFile(output)).equals(encoded)) {
            throw new Error(`Generated image failed publication verification: ${output}`);
          }
          return;
        } catch (error) {
          // A successful rename on the host's shared filesystem can precede
          // visibility through a new file handle. Retry only that transient
          // lookup failure; never publish an unreadable or partial image.
          if (attempt >= 5 || (error as NodeJS.ErrnoException).code !== 'ENOENT') {
            throw error;
          }
          await delay(100 * 2 ** attempt);
        }
      }
    } finally {
      await fs.unlink(temporary).catch((error: NodeJS.ErrnoException) => {
        if (error.code !== 'ENOENT') {
          this.logger.warn(`Unable to remove unpublished image ${temporary}: ${error.message}`);
        }
      });
    }
  }

  private getImageDecodingPipeline(input: string | Buffer, options: DecodeToBufferOptions) {
    let pipeline = sharp(input, {
      // some invalid images can still be processed by sharp, but we want to fail on them by default to avoid crashes
      failOn: options.processInvalidImages ? 'none' : 'error',
      limitInputPixels: false,
      raw: options.raw,
      unlimited: true,
    })
      .pipelineColorspace(options.colorspace === Colorspace.Srgb ? 'srgb' : 'rgb16')
      .withIccProfile(options.colorspace);

    if (!options.raw) {
      const { angle, flip, flop } = options.orientation ? ORIENTATION_TO_SHARP_ROTATION[options.orientation] : {};
      pipeline = pipeline.rotate(angle);
      if (flip) {
        pipeline = pipeline.flip();
      }

      if (flop) {
        pipeline = pipeline.flop();
      }
    }

    if (options.edits && options.edits.length > 0) {
      pipeline = this.applyEdits(pipeline, options.edits);
    }

    if (options.size !== undefined) {
      pipeline = pipeline.resize(options.size, options.size, { fit: 'outside', withoutEnlargement: true });
    }
    return pipeline;
  }

  async generateThumbhash(input: string | Buffer, options: GenerateThumbhashOptions): Promise<Buffer> {
    const { rgbaToThumbHash } = await import('thumbhash');

    const { data, info } = await this.getImageDecodingPipeline(input, {
      colorspace: options.colorspace,
      processInvalidImages: options.processInvalidImages,
      raw: options.raw,
      edits: options.edits,
    })
      .resize(100, 100, { fit: 'inside', withoutEnlargement: true })
      .raw()
      .ensureAlpha()
      .toBuffer({ resolveWithObject: true });

    return Buffer.from(rgbaToThumbHash(info.width, info.height, data));
  }

  async probe(input: string, options?: ProbeOptions): Promise<VideoInfo> {
    const results = await probe(input, options?.countFrames ? ['-count_packets'] : []); // gets frame count quickly: https://stackoverflow.com/a/28376817
    return {
      format: {
        formatName: results.format.format_name,
        formatLongName: results.format.format_long_name,
        duration: this.parseFloat(results.format.duration),
        bitrate: this.parseInt(results.format.bit_rate),
      },
      videoStreams: results.streams
        .filter((stream) => stream.codec_type === 'video' && !stream.disposition?.attached_pic)
        .sort((a, b) => this.compareStreams(a, b))
        .map((stream) => {
          const height = this.parseInt(stream.height);
          const dar = this.getDar(stream.display_aspect_ratio);
          return {
            index: stream.index,
            height,
            width: dar ? Math.round(height * dar) : this.parseInt(stream.width),
            codecName: stream.codec_name === 'h265' ? 'hevc' : (stream.codec_name ?? null),
            profile: this.parseVideoProfile(stream.codec_name, stream.profile as string | undefined) ?? null,
            level: this.parseOptionalInt(stream.level),
            frameCount: this.parseInt(options?.countFrames ? stream.nb_read_packets : stream.nb_frames),
            frameRate: this.parseFrameRate(stream.avg_frame_rate ?? stream.r_frame_rate),
            timeBase: this.parseRational(stream.time_base)?.den ?? null,
            rotation: this.parseInt(stream.rotation),
            bitrate: this.parseInt(stream.bit_rate),
            pixelFormat: stream.pix_fmt || 'yuv420p',
            colorPrimaries: this.parseEnum(ColorPrimaries, stream.color_primaries) ?? ColorPrimaries.Unknown,
            colorMatrix: this.parseEnum(ColorMatrix, stream.color_space) ?? ColorMatrix.Unknown,
            colorTransfer: this.parseEnum(ColorTransfer, stream.color_transfer) ?? ColorTransfer.Unknown,
            dvProfile: this.parseOptionalInt(stream.dv_profile) as DvProfile | null,
            dvLevel: this.parseOptionalInt(stream.dv_level),
            dvBlSignalCompatibilityId: this.parseOptionalInt(
              stream.dv_bl_signal_compatibility_id,
            ) as DvSignalCompatibility | null,
          };
        }),
      audioStreams: results.streams
        .filter((stream) => stream.codec_type === 'audio')
        .sort((a, b) => this.compareStreams(a, b))
        .map((stream) => ({
          index: stream.index,
          codecName: stream.codec_name ?? null,
          profile:
            stream.codec_name === 'aac' ? this.parseEnum(AacProfile, stream.profile as string | undefined) : null,
          bitrate: this.parseInt(stream.bit_rate),
        })),
    };
  }

  /**
   * Needed for accurate segments, especially when remuxing, seeking and/or VFR is involved.
   * Scanning packets for keyframes in JS is much faster than -skip_frame nokey since it avoids decoding the video.
   */
  probePackets(input: string, streamIndex: number): Promise<VideoPacketInfo | null> {
    const ffprobe = spawn(
      'ffprobe',
      [
        '-v',
        'error',
        '-select_streams',
        String(streamIndex),
        '-show_entries',
        'packet=pts,duration,flags',
        '-of',
        'csv=p=0',
        input,
      ],
      { stdio: ['ignore', 'pipe', 'pipe'] },
    );

    let totalDuration = 0;
    const keyframePts: number[] = [];
    const keyframeAccDuration: number[] = [];
    const keyframeOwnDuration: number[] = [];
    const postDiscard: { pts: number; duration: number }[] = [];
    const parseLine = (line: string) => {
      if (!line) {
        return;
      }
      const [ptsStr, durationStr, flags] = line.split(',', 3);
      const pts = Number.parseInt(ptsStr);
      const duration = Number.parseInt(durationStr);
      if (Number.isNaN(pts) || Number.isNaN(duration) || !flags) {
        return;
      }
      // Discarded packets don't contribute to packet count, but still contribute to video duration
      totalDuration += duration;
      if (flags[1] !== 'D') {
        postDiscard.push({ pts, duration });
      }
      if (flags[0] === 'K') {
        keyframePts.push(pts);
        keyframeAccDuration.push(totalDuration);
        // VFR content can have variable duration keyframes,
        // so we need to track their duration separately for accurate segment boundaries.
        // Non-keyframes are accounted for in totalDuration.
        keyframeOwnDuration.push(duration);
      }
    };

    let stderr = '';
    let remainder = '';
    ffprobe.stderr.setEncoding('utf8');
    ffprobe.stderr.on('data', (chunk: string) => (stderr += chunk));
    ffprobe.stdout.setEncoding('utf8');
    ffprobe.stdout.on('data', (chunk: string) => {
      const lines = chunk.split('\n');
      lines[0] = remainder + lines[0];
      remainder = lines.pop() as string;
      for (const line of lines) {
        parseLine(line);
      }
    });

    return new Promise<VideoPacketInfo | null>((resolve, reject) => {
      ffprobe.on('error', reject);
      ffprobe.on('close', (code) => {
        if (code !== 0) {
          return reject(new Error(`ffprobe exited with code ${code}: ${stderr.trim()}`));
        }
        parseLine(remainder);
        if (postDiscard.length === 0) {
          return resolve(null);
        }

        resolve({
          totalDuration,
          packetCount: postDiscard.length,
          outputFrames: this.cfrOutputFrames(postDiscard, postDiscard.length / totalDuration),
          keyframePts,
          keyframeAccDuration,
          keyframeOwnDuration,
        });
      });
    });
  }

  transcode(input: string, output: string | Writable, options: TranscodeCommand): Promise<void> {
    if (!options.twoPass) {
      return new Promise((resolve, reject) => {
        this.configureFfmpegCall(input, output, options)
          .on('error', reject)
          .on('end', () => resolve())
          .run();
      });
    }

    if (typeof output !== 'string') {
      throw new TypeError('Two-pass transcoding does not support writing to a stream');
    }

    // two-pass allows for precise control of bitrate at the cost of running twice
    // recommended for vp9 for better quality and compression
    return new Promise((resolve, reject) => {
      // first pass output is not saved as only the .log file is needed
      this.configureFfmpegCall(input, '/dev/null', options)
        .addOptions('-pass', '1')
        .addOptions('-passlogfile', output)
        .addOptions('-f null')
        .on('error', reject)
        .on('end', () => {
          // second pass
          this.configureFfmpegCall(input, output, options)
            .addOptions('-pass', '2')
            .addOptions('-passlogfile', output)
            .on('error', reject)
            .on('end', () => handlePromiseError(fs.unlink(`${output}-0.log`), this.logger))
            .on('end', () => handlePromiseError(fs.rm(`${output}-0.log.mbtree`, { force: true }), this.logger))
            .on('end', () => resolve())
            .run();
        })
        .run();
    });
  }

  async getImageMetadata(input: string | Buffer): Promise<ImageDimensions & { isTransparent: boolean }> {
    const { width = 0, height = 0, hasAlpha = false } = await sharp(input, { unlimited: true }).metadata();
    return { width, height, isTransparent: hasAlpha };
  }

  private configureFfmpegCall(input: string, output: string | Writable, options: TranscodeCommand) {
    const ffmpegCall = ffmpeg(input, { niceness: 10 })
      .inputOptions(options.inputOptions)
      .outputOptions(options.outputOptions)
      .output(output)
      .on('start', (command: string) => this.logger.debug(command))
      .on('error', (error, _, stderr) => this.logger.error(stderr || error));

    const { frameCount, percentInterval } = options.progress;
    const frameInterval = Math.ceil(frameCount / (100 / percentInterval));
    if (this.logger.isLevelEnabled(LogLevel.Debug) && frameCount && frameInterval) {
      let lastProgressFrame: number = 0;
      ffmpegCall.on('progress', (progress: ProgressEvent) => {
        if (progress.frames - lastProgressFrame < frameInterval) {
          return;
        }

        lastProgressFrame = progress.frames;
        const percent = ((progress.frames / frameCount) * 100).toFixed(2);
        const ms = progress.currentFps ? Math.floor((frameCount - progress.frames) / progress.currentFps) * 1000 : 0;
        const duration = ms ? Duration.fromMillis(ms).rescale().toHuman({ unitDisplay: 'narrow' }) : '';
        const outputText = output instanceof Writable ? 'stream' : output.split('/').pop();
        this.logger.debug(
          `Transcoding ${percent}% done${duration ? `, estimated ${duration} remaining` : ''} for output ${outputText}`,
        );
      });
    }

    return ffmpegCall;
  }

  private parseInt(value: string | number | undefined): number {
    return Number.parseInt(value as string) || 0;
  }

  private parseFloat(value: string | number | undefined): number {
    // eslint-disable-next-line unicorn/prefer-number-coercion
    return Number.parseFloat(value as string) || 0;
  }

  private parseOptionalInt(value: string | number | undefined): number | null {
    const parsed = Number.parseInt(value as string);
    return Number.isNaN(parsed) ? null : parsed;
  }

  private parseEnum<E extends Record<string, number | string>>(enumObj: E, value?: string) {
    return value ? ((enumObj[pascalCase(value)] as Extract<E[keyof E], number> | undefined) ?? null) : null;
  }

  /** Parse a rational like "60000/1001" or "1/600" into `{ num, den }`. */
  private parseRational(value: string | undefined): { num: number; den: number } | null {
    if (value) {
      const [num, den = 1] = value.split('/').map(Number);
      if (num && den) {
        return { num, den };
      }
    }
    return null;
  }

  private parseFrameRate(value: string | undefined): number | null {
    const r = this.parseRational(value);
    return r ? r.num / r.den : null;
  }

  private getDar(dar: string | undefined): number {
    if (dar) {
      const [darW, darH] = dar.split(':').map(Number);
      if (darW && darH) {
        return darW / darH;
      }
    }

    return 0;
  }

  private parseVideoProfile(codec?: string, profile?: string) {
    switch (codec) {
      case 'h264': {
        return this.parseEnum(H264Profile, profile);
      }
      case 'h265':
      case 'hevc': {
        return this.parseEnum(HevcProfile, profile);
      }
      case 'av1': {
        return this.parseEnum(Av1Profile, profile);
      }
      default: {
        return null;
      }
    }
  }

  private compareStreams(a: FfprobeStream, b: FfprobeStream): number {
    const d = (b.disposition?.default ?? 0) - (a.disposition?.default ?? 0);
    if (d !== 0) {
      return d;
    }
    return this.parseInt(b.bit_rate) - this.parseInt(a.bit_rate);
  }

  /* Ported from https://code.ffmpeg.org/FFmpeg/FFmpeg/src/commit/5c44245878e235ae64fe87fb9877644856d33d1d/fftools/ffmpeg_filter.c
   * SPDX-License-Identifier: LGPL-2.1-or-later
   * Copyright (c) FFmpeg authors and contributors — https://ffmpeg.org/
   * Modifications: TS port operating on probe-derived packet metadata rather than decoded AVFrames. */
  private cfrOutputFrames(packets: { pts: number; duration: number }[], slotsPerTick: number) {
    packets.sort((a, b) => a.pts - b.pts);
    const firstPts = packets[0].pts;
    let outputFrames = 0;
    let nextPts = 0;
    const history = [0, 0, 0];
    for (const pkt of packets) {
      const syncIpts = (pkt.pts - firstPts) * slotsPerTick;
      const duration = pkt.duration * slotsPerTick;
      let delta0 = syncIpts - nextPts;
      const delta = delta0 + duration;

      if (delta0 < 0 && delta > 0) {
        delta0 = 0;
      }

      let nb = 1;
      let nbPrev = 0;
      if (delta < -1.1) {
        nb = 0;
      } else if (delta > 1.1) {
        nb = Math.round(delta);
        if (delta0 > 1.1) {
          nbPrev = Math.round(delta0 - 0.6);
        }
      }
      outputFrames += nb;
      nextPts += nb;
      history[2] = history[1];
      history[1] = history[0];
      history[0] = nbPrev;
    }
    const median = history.sort((a, b) => a - b)[1];
    return outputFrames + median;
  }
}
