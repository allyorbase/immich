import type { Pixels } from '@immich/native-core';
import { exiftool } from 'exiftool-vendored';
import ffmpeg, { FfprobeData } from 'fluent-ffmpeg';
import { mkdtempDisposableSync, readFileSync, readdirSync, statSync, writeFileSync } from 'node:fs';
import fs from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import {
  AssetEditAction,
  AssetEditActionItem,
  FujiDevelopProcessModel,
  FujiProfileSlug,
  MirrorAxis,
} from 'src/dtos/editing.dto.js';
import { Colorspace, ImageEffort, ImageFormat } from 'src/enum.js';
import { LoggingRepository } from 'src/repositories/logging.repository.js';
import {
  FUJI_PROFILE_METADATA,
  FujiPrepareRequest,
  FujiPreviewHeader,
  FujiPreviewQueueFullError,
  FujiPreviewRequest,
  FujiRenderRequest,
  FujiRenderSupersededError,
  MediaRepository,
} from 'src/repositories/media.repository.js';
import type { GenerateThumbnailOptions } from 'src/types.js';
import { automock } from 'test/utils.js';

const getPixelColor = ({ data, width }: Pixels, x: number, y: number) => {
  const idx = (y * width + x) * 4;
  return {
    r: data[idx],
    g: data[idx + 1],
    b: data[idx + 2],
  };
};

type Color = [number, number, number];

const buildTestImage = (width: number, height: number, color: (x: number, y: number) => Color) => {
  const pixels = Buffer.alloc(width * height * 3);
  for (let y = 0; y < height; y++) {
    for (let x = 0; x < width; x++) {
      pixels.set(color(x, y), (y * width + x) * 3);
    }
  }
  return Buffer.concat([Buffer.from(`P6 ${width} ${height} 255\n`), pixels]);
};

// a 4 quadrant image for testing mirroring: red, green, blue and yellow
const buildTestQuadImage = () =>
  buildTestImage(1000, 1000, (x, y) =>
    y < 500 ? (x < 500 ? [255, 0, 0] : [0, 255, 0]) : x < 500 ? [0, 0, 255] : [255, 255, 0],
  );

describe(MediaRepository.name, () => {
  let sut: MediaRepository;

  beforeEach(() => {
    // eslint-disable-next-line no-sparse-arrays
    sut = new MediaRepository(automock(LoggingRepository, { args: [, { getEnv: () => ({}) }], strict: false }));
  });

  describe('Fuji renderer client', () => {
    it('defines canonical EXIF metadata for every supported Fuji profile', () => {
      expect(FUJI_PROFILE_METADATA).toEqual({
        [FujiProfileSlug.ProviaStandard]: {
          filmMode: 'PROVIA/Standard',
          filmModeCode: 0x0_00,
          saturationCode: 0x80_00,
        },
        [FujiProfileSlug.VelviaVivid]: {
          filmMode: 'Velvia/Vivid',
          filmModeCode: 0x2_00,
          saturationCode: 0x80_00,
        },
        [FujiProfileSlug.AstiaSoft]: { filmMode: 'ASTIA/Soft', filmModeCode: 0x1_20, saturationCode: 0x80_00 },
        [FujiProfileSlug.ClassicChrome]: {
          filmMode: 'CLASSIC CHROME',
          filmModeCode: 0x6_00,
          saturationCode: 0x80_00,
        },
        [FujiProfileSlug.RealaAceV2]: { filmMode: 'REALA ACE', filmModeCode: 0xb_00, saturationCode: 0x80_00 },
        [FujiProfileSlug.ProNegHi]: { filmMode: 'PRO Neg. Hi', filmModeCode: 0x5_01, saturationCode: 0x80_00 },
        [FujiProfileSlug.ProNegStd]: { filmMode: 'PRO Neg. Std', filmModeCode: 0x5_00, saturationCode: 0x80_00 },
        [FujiProfileSlug.ClassicNeg]: { filmMode: 'Classic Neg.', filmModeCode: 0x8_00, saturationCode: 0x80_00 },
        [FujiProfileSlug.NostalgicNeg]: {
          filmMode: 'Nostalgic Neg.',
          filmModeCode: 0xa_00,
          saturationCode: 0x80_00,
        },
        [FujiProfileSlug.EternaCinema]: {
          filmMode: 'ETERNA/Cinema',
          filmModeCode: 0x7_00,
          saturationCode: 0x80_00,
        },
        [FujiProfileSlug.BleachBypass]: {
          filmMode: 'ETERNA BLEACH BYPASS',
          filmModeCode: 0x9_00,
          saturationCode: 0x80_00,
        },
        [FujiProfileSlug.Acros]: { filmMode: 'ACROS', filmModeCode: 0x0_00, saturationCode: 0x5_00 },
        [FujiProfileSlug.AcrosGFilter]: {
          filmMode: 'ACROS+G Filter',
          filmModeCode: 0x0_00,
          saturationCode: 0x5_03,
        },
        [FujiProfileSlug.AcrosRFilter]: {
          filmMode: 'ACROS+R Filter',
          filmModeCode: 0x0_00,
          saturationCode: 0x5_01,
        },
        [FujiProfileSlug.AcrosYeFilter]: {
          filmMode: 'ACROS+Ye Filter',
          filmModeCode: 0x0_00,
          saturationCode: 0x5_02,
        },
        [FujiProfileSlug.Monochrome]: { filmMode: 'MONOCHROME', filmModeCode: 0x0_00, saturationCode: 0x3_00 },
        [FujiProfileSlug.MonochromeGFilter]: {
          filmMode: 'MONOCHROME+G Filter',
          filmModeCode: 0x0_00,
          saturationCode: 0x3_03,
        },
        [FujiProfileSlug.MonochromeRFilter]: {
          filmMode: 'MONOCHROME+R Filter',
          filmModeCode: 0x0_00,
          saturationCode: 0x3_01,
        },
        [FujiProfileSlug.MonochromeYeFilter]: {
          filmMode: 'MONOCHROME+Ye Filter',
          filmModeCode: 0x0_00,
          saturationCode: 0x3_02,
        },
        [FujiProfileSlug.Sepia]: { filmMode: 'SEPIA', filmModeCode: 0x0_00, saturationCode: 0x3_10 },
      });
      expect(Object.keys(FUJI_PROFILE_METADATA).sort()).toEqual(Object.values(FujiProfileSlug).sort());
    });

    it('copies source metadata before patching rendered Fuji metadata in a separate write', async () => {
      const sourcePath = '/data/library/DXT00001.RAF';
      const outputPath = `/data/thumbs/01234567-89ab-4cde-8fab-0123456789ab_fullsize_fuji_${'a'.repeat(64)}_edited.jpeg`;
      const write = vi.spyOn(exiftool, 'write').mockResolvedValue({} as never);

      await sut.writeFujiRenderMetadata({
        sourcePath,
        outputPath,
        assetId: '01234567-89ab-4cde-8fab-0123456789ab',
        profileSlug: FujiProfileSlug.AcrosRFilter,
        width: 7728,
        height: 5152,
      });

      expect(write).toHaveBeenNthCalledWith(
        1,
        outputPath,
        {},
        {
          ignoreMinorErrors: true,
          writeArgs: ['-TagsFromFile', sourcePath, '-all:all', '--Comment', '--ICC_Profile', '-overwrite_original'],
        },
      );
      expect(write).toHaveBeenNthCalledWith(
        2,
        outputPath,
        {},
        {
          ignoreMinorErrors: true,
          writeArgs: [
            '-FujiFilm:FilmMode#=0',
            '-FujiFilm:Saturation#=1281',
            '-IFD0:Orientation#=1',
            '-IFD1:Orientation#=1',
            '-ExifIFD:ExifImageWidth=7728',
            '-ExifIFD:ExifImageHeight=5152',
            '-ExifIFD:ColorSpace#=1',
            '-overwrite_original',
          ],
        },
      );
      expect(write).toHaveBeenCalledTimes(2);
      write.mockRestore();
    });

    it('rejects the render when the metadata patch fails', async () => {
      const outputPath = `/data/thumbs/01234567-89ab-4cde-8fab-0123456789ab_fullsize_fuji_${'a'.repeat(64)}_edited.jpeg`;
      const write = vi
        .spyOn(exiftool, 'write')
        .mockResolvedValueOnce({} as never)
        .mockRejectedValueOnce(new Error('metadata patch failed'));

      await expect(
        sut.writeFujiRenderMetadata({
          sourcePath: '/data/library/DXT00001.RAF',
          outputPath,
          assetId: '01234567-89ab-4cde-8fab-0123456789ab',
          profileSlug: FujiProfileSlug.NostalgicNeg,
          width: 7728,
          height: 5152,
        }),
      ).rejects.toThrow('metadata patch failed');
      expect(write).toHaveBeenCalledTimes(2);
      write.mockRestore();
    });

    const request: FujiRenderRequest = {
      inputPath: '/data/library/DXT00001.RAF',
      profileSlug: FujiProfileSlug.NostalgicNeg,
      renderRevision: 'a'.repeat(64),
      renderScale: 1,
      settings: {
        exposure: 0,
        contrast: 0,
        highlights: -25,
        shadows: 0,
        whites: 0,
        blacks: 0,
        temperature: null,
        tint: null,
        vibrance: 0,
        saturation: 0,
      },
      spatialEdits: [],
      outputs: {
        fullSizePath: `/data/thumbs/01234567-89ab-4cde-8fab-0123456789ab_fullsize_fuji_${'a'.repeat(64)}_edited.jpeg`,
        previewPath: `/data/thumbs/01234567-89ab-4cde-8fab-0123456789ab_preview_fuji_${'a'.repeat(64)}_edited.jpeg`,
        thumbnailPath: `/data/thumbs/01234567-89ab-4cde-8fab-0123456789ab_thumbnail_fuji_${'a'.repeat(64)}_edited.webp`,
      },
      image: {
        preview: { format: ImageFormat.Jpeg, quality: 80, progressive: false, size: 1440 },
        thumbnail: { format: ImageFormat.Webp, quality: 80, progressive: false, size: 250 },
      },
    };

    const previewRequest: FujiPreviewRequest = {
      requestId: '01234567-89ab-4cde-8fab-0123456789ab',
      sourceId: '11234567-89ab-4cde-8fab-0123456789ab',
      inputPath: '/data/library/DXT00001.RAF',
      sourceChecksum: 'b'.repeat(40),
      recipeRevision: 'c'.repeat(64),
      profileSlug: FujiProfileSlug.NostalgicNeg,
      renderScale: 0.1875,
      settings: request.settings,
      spatialEdits: [],
      image: { format: ImageFormat.Jpeg, quality: 85, size: 1440 },
    };

    const prepareRequest: FujiPrepareRequest = {
      sourceId: previewRequest.sourceId,
      inputPath: previewRequest.inputPath,
      sourceChecksum: previewRequest.sourceChecksum,
      maxLongEdge: 1449,
    };

    const previewHeaders = (overrides: Record<string, string> = {}) => ({
      'content-type': 'image/jpeg',
      [FujiPreviewHeader.RequestId]: previewRequest.requestId,
      [FujiPreviewHeader.RecipeRevision]: previewRequest.recipeRevision,
      [FujiPreviewHeader.Width]: '960',
      [FujiPreviewHeader.Height]: '1440',
      ...overrides,
    });

    it('posts the strict JSON path contract to a base URL without a trailing slash', async () => {
      process.env.IMMICH_FUJI_RENDERER_ENABLED = 'true';
      process.env.IMMICH_FUJI_RENDERER_URL = 'http://fuji-renderer:8000';
      const body = {
        outputPath: request.outputs.fullSizePath,
        profileSlug: request.profileSlug,
        renderRevision: request.renderRevision,
        rendererVersion: FujiDevelopProcessModel.LightroomPv2012IndependentV6,
        rendererRelease: 'film-simulation-baseline-v2',
        width: 7728,
        height: 5152,
        outputs: {
          fullSize: { path: request.outputs.fullSizePath, width: 7728, height: 5152 },
          preview: { path: request.outputs.previewPath, width: 1440, height: 960 },
          thumbnail: { path: request.outputs.thumbnailPath, width: 250, height: 167 },
        },
        renderSummary: {
          processModel: FujiDevelopProcessModel.LightroomPv2012IndependentV6,
          cameraModel: 'X-T5',
          fullResolutionDemosaic: true,
          rawHighlightHeadroomEffective: true,
          multiRawFusionEnabled: false,
        },
      };
      const fetchMock = vi.fn().mockResolvedValue(Response.json(body));
      vi.stubGlobal('fetch', fetchMock);

      try {
        await expect(sut.renderFujiRaw(request)).resolves.toEqual(body);
        expect(fetchMock).toHaveBeenCalledWith(
          new URL('http://fuji-renderer:8000/render'),
          expect.objectContaining({ method: 'POST', body: JSON.stringify(request) }),
        );
      } finally {
        delete process.env.IMMICH_FUJI_RENDERER_ENABLED;
        delete process.env.IMMICH_FUJI_RENDERER_URL;
        vi.unstubAllGlobals();
      }
    });

    it('reports a superseded render distinctly', async () => {
      process.env.IMMICH_FUJI_RENDERER_ENABLED = 'true';
      process.env.IMMICH_FUJI_RENDERER_URL = 'http://fuji-renderer:8000/';
      vi.stubGlobal('fetch', vi.fn().mockResolvedValue(new Response(null, { status: 409 })));

      try {
        await expect(sut.renderFujiRaw(request)).rejects.toBeInstanceOf(FujiRenderSupersededError);
      } finally {
        delete process.env.IMMICH_FUJI_RENDERER_ENABLED;
        delete process.env.IMMICH_FUJI_RENDERER_URL;
        vi.unstubAllGlobals();
      }
    });

    it('prepares and strictly validates the exact interactive source geometry', async () => {
      process.env.IMMICH_FUJI_RENDERER_ENABLED = 'true';
      process.env.IMMICH_FUJI_RENDERER_URL = 'http://fuji-renderer:8000';
      const body = {
        cacheKey: 'd'.repeat(64),
        state: 'ready',
        cameraModel: 'X-T5',
        width: 1449,
        height: 966,
        cacheHit: false,
        elapsedMs: 123,
      };
      const fetchMock = vi.fn().mockResolvedValue(Response.json(body));
      vi.stubGlobal('fetch', fetchMock);

      try {
        await expect(sut.prepareFujiPreview(prepareRequest)).resolves.toEqual(body);
        expect(fetchMock).toHaveBeenCalledWith(
          new URL('http://fuji-renderer:8000/prepare'),
          expect.objectContaining({ method: 'POST', body: JSON.stringify(prepareRequest) }),
        );
      } finally {
        delete process.env.IMMICH_FUJI_RENDERER_ENABLED;
        delete process.env.IMMICH_FUJI_RENDERER_URL;
        vi.unstubAllGlobals();
      }
    });

    it('rejects malformed interactive preparation identity', async () => {
      process.env.IMMICH_FUJI_RENDERER_ENABLED = 'true';
      process.env.IMMICH_FUJI_RENDERER_URL = 'http://fuji-renderer:8000';
      vi.stubGlobal(
        'fetch',
        vi.fn().mockResolvedValue(
          Response.json({
            cacheKey: 'not-a-cache-key',
            state: 'ready',
            cameraModel: 'X-T5',
            width: 1449,
            height: 966,
            cacheHit: false,
            elapsedMs: 123,
          }),
        ),
      );

      try {
        await expect(sut.prepareFujiPreview(prepareRequest)).rejects.toThrow();
      } finally {
        delete process.env.IMMICH_FUJI_RENDERER_ENABLED;
        delete process.env.IMMICH_FUJI_RENDERER_URL;
        vi.unstubAllGlobals();
      }
    });

    it('returns a strictly validated bounded JPEG preview', async () => {
      process.env.IMMICH_FUJI_RENDERER_ENABLED = 'true';
      process.env.IMMICH_FUJI_RENDERER_URL = 'http://fuji-renderer:8000';
      const jpeg = Buffer.from([0xff, 0xd8, 0x00, 0xff, 0xd9]);
      const fetchMock = vi.fn().mockResolvedValue(new Response(jpeg, { status: 200, headers: previewHeaders() }));
      vi.stubGlobal('fetch', fetchMock);

      try {
        await expect(sut.renderFujiPreview(previewRequest)).resolves.toEqual({
          data: jpeg,
          requestId: previewRequest.requestId,
          recipeRevision: previewRequest.recipeRevision,
          width: 960,
          height: 1440,
        });
        expect(fetchMock).toHaveBeenCalledWith(
          new URL('http://fuji-renderer:8000/preview'),
          expect.objectContaining({ method: 'POST', body: JSON.stringify(previewRequest) }),
        );
      } finally {
        delete process.env.IMMICH_FUJI_RENDERER_ENABLED;
        delete process.env.IMMICH_FUJI_RENDERER_URL;
        vi.unstubAllGlobals();
      }
    });

    it.each([
      { status: 409, errorType: FujiRenderSupersededError },
      { status: 429, errorType: FujiPreviewQueueFullError },
    ])('reports preview status $status distinctly', async ({ status, errorType }) => {
      process.env.IMMICH_FUJI_RENDERER_ENABLED = 'true';
      process.env.IMMICH_FUJI_RENDERER_URL = 'http://fuji-renderer:8000';
      vi.stubGlobal('fetch', vi.fn().mockResolvedValue(new Response(null, { status })));

      try {
        await expect(sut.renderFujiPreview(previewRequest)).rejects.toBeInstanceOf(errorType);
      } finally {
        delete process.env.IMMICH_FUJI_RENDERER_ENABLED;
        delete process.env.IMMICH_FUJI_RENDERER_URL;
        vi.unstubAllGlobals();
      }
    });

    it.each<{ name: string; headerOverrides: Record<string, string> }>([
      {
        name: 'wrong request identity',
        headerOverrides: { [FujiPreviewHeader.RequestId]: '21234567-89ab-4cde-8fab-0123456789ab' },
      },
      { name: 'invalid dimensions', headerOverrides: { [FujiPreviewHeader.Width]: '1441' } },
      {
        name: 'oversized body declaration',
        headerOverrides: { 'content-length': String(16 * 1024 * 1024 + 1) },
      },
    ])('rejects a preview with $name', async ({ headerOverrides }) => {
      process.env.IMMICH_FUJI_RENDERER_ENABLED = 'true';
      process.env.IMMICH_FUJI_RENDERER_URL = 'http://fuji-renderer:8000';
      const jpeg = Buffer.from([0xff, 0xd8, 0x00, 0xff, 0xd9]);
      vi.stubGlobal(
        'fetch',
        vi.fn().mockResolvedValue(new Response(jpeg, { status: 200, headers: previewHeaders(headerOverrides) })),
      );

      try {
        await expect(sut.renderFujiPreview(previewRequest)).rejects.toThrow();
      } finally {
        delete process.env.IMMICH_FUJI_RENDERER_ENABLED;
        delete process.env.IMMICH_FUJI_RENDERER_URL;
        vi.unstubAllGlobals();
      }
    });

    it('validates cleanup accounting from the renderer', async () => {
      delete process.env.IMMICH_FUJI_RENDERER_ENABLED;
      process.env.IMMICH_FUJI_RENDERER_URL = 'http://fuji-renderer:8000';
      const paths = [request.outputs.previewPath, request.outputs.thumbnailPath];
      const fetchMock = vi
        .fn()
        .mockResolvedValue(Response.json({ removedPaths: [paths[0]], missingPaths: [paths[1]] }));
      vi.stubGlobal('fetch', fetchMock);

      try {
        await expect(sut.cleanupFujiRenderedFiles(paths)).resolves.toBeUndefined();
        expect(fetchMock).toHaveBeenCalledWith(
          new URL('http://fuji-renderer:8000/cleanup'),
          expect.objectContaining({ method: 'POST', body: JSON.stringify({ paths }) }),
        );
      } finally {
        delete process.env.IMMICH_FUJI_RENDERER_ENABLED;
        delete process.env.IMMICH_FUJI_RENDERER_URL;
        vi.unstubAllGlobals();
      }
    });
  });

  const applyEdits = async (input: Buffer, edits: AssetEditActionItem[]) => {
    using decoded = await sut.decodeImage(input, { profile: Colorspace.Srgb, strict: true });
    return decoded.pixels(sut['transform']({ edits }));
  };

  describe('edit (single actions)', () => {
    it('should apply crop edit correctly', async () => {
      const result = await applyEdits(
        buildTestImage(1000, 900, () => [255, 0, 0]),
        [
          {
            action: AssetEditAction.Crop,
            parameters: {
              x: 100,
              y: 200,
              width: 700,
              height: 300,
            },
          },
        ],
      );
      expect(result.width).toBe(700);
      expect(result.height).toBe(300);
    });
    it('should apply rotate edit correctly', async () => {
      const result = await applyEdits(
        buildTestImage(500, 1000, () => [255, 0, 0]),
        [
          {
            action: AssetEditAction.Rotate,
            parameters: {
              angle: 90,
            },
          },
        ],
      );
      expect(result.width).toBe(1000);
      expect(result.height).toBe(500);
    });

    it('should apply mirror edit correctly', async () => {
      const resultHorizontal = await applyEdits(buildTestQuadImage(), [
        {
          action: AssetEditAction.Mirror,
          parameters: {
            axis: MirrorAxis.Horizontal,
          },
        },
      ]);
      expect(resultHorizontal.width).toBe(1000);
      expect(resultHorizontal.height).toBe(1000);

      expect(getPixelColor(resultHorizontal, 10, 10)).toEqual({ r: 0, g: 255, b: 0 });
      expect(getPixelColor(resultHorizontal, 990, 10)).toEqual({ r: 255, g: 0, b: 0 });
      expect(getPixelColor(resultHorizontal, 10, 990)).toEqual({ r: 255, g: 255, b: 0 });
      expect(getPixelColor(resultHorizontal, 990, 990)).toEqual({ r: 0, g: 0, b: 255 });

      const resultVertical = await applyEdits(buildTestQuadImage(), [
        {
          action: AssetEditAction.Mirror,
          parameters: {
            axis: MirrorAxis.Vertical,
          },
        },
      ]);
      expect(resultVertical.width).toBe(1000);
      expect(resultVertical.height).toBe(1000);

      // top-left should now be bottom-left (blue)
      expect(getPixelColor(resultVertical, 10, 10)).toEqual({ r: 0, g: 0, b: 255 });
      // top-right should now be bottom-right (yellow)
      expect(getPixelColor(resultVertical, 990, 10)).toEqual({ r: 255, g: 255, b: 0 });
      // bottom-left should now be top-left (red)
      expect(getPixelColor(resultVertical, 10, 990)).toEqual({ r: 255, g: 0, b: 0 });
      // bottom-right should now be top-right (blue)
      expect(getPixelColor(resultVertical, 990, 990)).toEqual({ r: 0, g: 255, b: 0 });
    });
  });

  describe('edit (multiple sequential edits)', () => {
    it('should apply horizontal mirror then vertical mirror (equivalent to 180° rotation)', async () => {
      const imageBuffer = buildTestQuadImage();
      const result = await applyEdits(imageBuffer, [
        { action: AssetEditAction.Mirror, parameters: { axis: MirrorAxis.Horizontal } },
        { action: AssetEditAction.Mirror, parameters: { axis: MirrorAxis.Vertical } },
      ]);
      expect(result.width).toBe(1000);
      expect(result.height).toBe(1000);

      expect(getPixelColor(result, 10, 10)).toEqual({ r: 255, g: 255, b: 0 });
      expect(getPixelColor(result, 990, 10)).toEqual({ r: 0, g: 0, b: 255 });
      expect(getPixelColor(result, 10, 990)).toEqual({ r: 0, g: 255, b: 0 });
      expect(getPixelColor(result, 990, 990)).toEqual({ r: 255, g: 0, b: 0 });
    });

    it('should apply rotate 90° then horizontal mirror', async () => {
      const imageBuffer = buildTestQuadImage();
      const result = await applyEdits(imageBuffer, [
        { action: AssetEditAction.Rotate, parameters: { angle: 90 } },
        { action: AssetEditAction.Mirror, parameters: { axis: MirrorAxis.Horizontal } },
      ]);
      expect(result.width).toBe(1000);
      expect(result.height).toBe(1000);

      expect(getPixelColor(result, 10, 10)).toEqual({ r: 255, g: 0, b: 0 });
      expect(getPixelColor(result, 990, 10)).toEqual({ r: 0, g: 0, b: 255 });
      expect(getPixelColor(result, 10, 990)).toEqual({ r: 0, g: 255, b: 0 });
      expect(getPixelColor(result, 990, 990)).toEqual({ r: 255, g: 255, b: 0 });
    });

    it('should apply 180° rotation', async () => {
      const imageBuffer = buildTestQuadImage();
      const result = await applyEdits(imageBuffer, [{ action: AssetEditAction.Rotate, parameters: { angle: 180 } }]);
      expect(result.width).toBe(1000);
      expect(result.height).toBe(1000);

      expect(getPixelColor(result, 10, 10)).toEqual({ r: 255, g: 255, b: 0 });
      expect(getPixelColor(result, 990, 10)).toEqual({ r: 0, g: 0, b: 255 });
      expect(getPixelColor(result, 10, 990)).toEqual({ r: 0, g: 255, b: 0 });
      expect(getPixelColor(result, 990, 990)).toEqual({ r: 255, g: 0, b: 0 });
    });

    it('should apply 270° rotations', async () => {
      const imageBuffer = buildTestQuadImage();
      const result = await applyEdits(imageBuffer, [{ action: AssetEditAction.Rotate, parameters: { angle: 270 } }]);
      expect(result.width).toBe(1000);
      expect(result.height).toBe(1000);

      expect(getPixelColor(result, 10, 10)).toEqual({ r: 0, g: 255, b: 0 });
      expect(getPixelColor(result, 990, 10)).toEqual({ r: 255, g: 255, b: 0 });
      expect(getPixelColor(result, 10, 990)).toEqual({ r: 255, g: 0, b: 0 });
      expect(getPixelColor(result, 990, 990)).toEqual({ r: 0, g: 0, b: 255 });
    });

    it('should apply crop then rotate 90°', async () => {
      const imageBuffer = buildTestQuadImage();
      const result = await applyEdits(imageBuffer, [
        { action: AssetEditAction.Crop, parameters: { x: 0, y: 0, width: 1000, height: 500 } },
        { action: AssetEditAction.Rotate, parameters: { angle: 90 } },
      ]);
      expect(result.width).toBe(500);
      expect(result.height).toBe(1000);

      expect(getPixelColor(result, 10, 10)).toEqual({ r: 255, g: 0, b: 0 });
      expect(getPixelColor(result, 10, 990)).toEqual({ r: 0, g: 255, b: 0 });
    });

    it('should apply rotate 90° then crop', async () => {
      const imageBuffer = buildTestQuadImage();
      const result = await applyEdits(imageBuffer, [
        { action: AssetEditAction.Crop, parameters: { x: 0, y: 0, width: 500, height: 1000 } },
        { action: AssetEditAction.Rotate, parameters: { angle: 90 } },
      ]);
      expect(result.width).toBe(1000);
      expect(result.height).toBe(500);

      expect(getPixelColor(result, 10, 10)).toEqual({ r: 0, g: 0, b: 255 });
      expect(getPixelColor(result, 990, 10)).toEqual({ r: 255, g: 0, b: 0 });
    });

    it('should apply vertical mirror then horizontal mirror then rotate 90°', async () => {
      const imageBuffer = buildTestQuadImage();
      const result = await applyEdits(imageBuffer, [
        { action: AssetEditAction.Mirror, parameters: { axis: MirrorAxis.Vertical } },
        { action: AssetEditAction.Mirror, parameters: { axis: MirrorAxis.Horizontal } },
        { action: AssetEditAction.Rotate, parameters: { angle: 90 } },
      ]);
      expect(result.width).toBe(1000);
      expect(result.height).toBe(1000);

      expect(getPixelColor(result, 10, 10)).toEqual({ r: 0, g: 255, b: 0 });
      expect(getPixelColor(result, 990, 10)).toEqual({ r: 255, g: 255, b: 0 });
      expect(getPixelColor(result, 10, 990)).toEqual({ r: 255, g: 0, b: 0 });
      expect(getPixelColor(result, 990, 990)).toEqual({ r: 0, g: 0, b: 255 });
    });

    it('should apply crop to single quadrant then mirror', async () => {
      const imageBuffer = buildTestQuadImage();
      const result = await applyEdits(imageBuffer, [
        { action: AssetEditAction.Crop, parameters: { x: 0, y: 0, width: 500, height: 500 } },
        { action: AssetEditAction.Mirror, parameters: { axis: MirrorAxis.Horizontal } },
      ]);
      expect(result.width).toBe(500);
      expect(result.height).toBe(500);

      expect(getPixelColor(result, 10, 10)).toEqual({ r: 255, g: 0, b: 0 });
      expect(getPixelColor(result, 490, 10)).toEqual({ r: 255, g: 0, b: 0 });
      expect(getPixelColor(result, 10, 490)).toEqual({ r: 255, g: 0, b: 0 });
      expect(getPixelColor(result, 490, 490)).toEqual({ r: 255, g: 0, b: 0 });
    });

    it('should apply all operations: crop, rotate, mirror', async () => {
      const imageBuffer = buildTestQuadImage();
      const result = await applyEdits(imageBuffer, [
        { action: AssetEditAction.Crop, parameters: { x: 0, y: 0, width: 500, height: 1000 } },
        { action: AssetEditAction.Rotate, parameters: { angle: 90 } },
        { action: AssetEditAction.Mirror, parameters: { axis: MirrorAxis.Horizontal } },
      ]);
      expect(result.width).toBe(1000);
      expect(result.height).toBe(500);

      expect(getPixelColor(result, 10, 10)).toEqual({ r: 255, g: 0, b: 0 });
      expect(getPixelColor(result, 990, 10)).toEqual({ r: 0, g: 0, b: 255 });
    });
  });

  describe('probe', () => {
    it.each([
      { formatLongName: 'QuickTime / MOV', nbFrames: 'N/A', isFragmented: true },
      { formatLongName: 'QuickTime / MOV', nbFrames: '557', isFragmented: false },
      { formatLongName: 'Matroska / WebM', nbFrames: 'N/A', isFragmented: false },
    ])('should detect fragmentation for $formatLongName with $nbFrames frames', async (testCase) => {
      const data = {
        format: { format_name: 'test', format_long_name: testCase.formatLongName },
        streams: [{ index: 0, codec_type: 'video', codec_name: 'h264', nb_frames: testCase.nbFrames }],
      } as FfprobeData;
      vi.spyOn(ffmpeg, 'ffprobe').mockImplementation((...args: unknown[]) =>
        (args.at(-1) as (error: null, data: FfprobeData) => void)(null, data),
      );

      const { format } = await sut.probe('/path/to/video');

      expect(format.isFragmented).toBe(testCase.isFragmented);
    });
  });

  describe('generateThumbnail', () => {
    const options: GenerateThumbnailOptions = {
      quality: 80,
      format: ImageFormat.Webp,
      effort: ImageEffort.Medium,
      progressive: false,
      decodingTier: 0,
    };

    it('keeps the old derivative when encoding fails after writing partial bytes', async () => {
      using dir = mkdtempDisposableSync(join(tmpdir(), 'media-repository-'));
      const output = join(dir.path, 'test.webp');
      writeFileSync(output, 'published derivative');
      const input = buildTestImage(30, 20, () => [255, 0, 0]);
      using image = await sut.decodeImage(input, { profile: Colorspace.Srgb, strict: true });
      vi.spyOn(image, 'save').mockImplementation(async (path) => {
        await fs.writeFile(path, 'partial bytes');
        throw new Error('Encoding failed');
      });

      await expect(sut.generateThumbnail(image, options, output)).rejects.toThrow('Encoding failed');
      expect(readFileSync(output, 'utf8')).toBe('published derivative');
      expect(readdirSync(dir.path)).toEqual(['test.webp']);
    });

    it('waits for the renamed derivative to become visible on a separate file handle', async () => {
      using dir = mkdtempDisposableSync(join(tmpdir(), 'media-repository-'));
      const output = join(dir.path, 'test.webp');
      const input = buildTestImage(30, 20, () => [255, 0, 0]);
      using image = await sut.decodeImage(input, { profile: Colorspace.Srgb, strict: true });
      const open = fs.open.bind(fs);
      let firstPublicationLookup = true;
      const openSpy = vi.spyOn(fs, 'open').mockImplementation((path, ...args) => {
        if (path === output && firstPublicationLookup) {
          firstPublicationLookup = false;
          return Promise.reject(Object.assign(new Error('File not yet visible'), { code: 'ENOENT' }));
        }
        return open(path, ...args);
      });
      try {
        await expect(sut.generateThumbnail(image, options, output)).resolves.toBeUndefined();
        expect(openSpy.mock.calls.filter(([path]) => path === output)).toHaveLength(2);
        await expect(sut.getImageMetadata(output)).resolves.toEqual({ width: 30, height: 20 });
        expect(readdirSync(dir.path)).toEqual(['test.webp']);
      } finally {
        openSpy.mockRestore();
      }
    });

    it('should process random Authentik thumbnail image', async () => {
      const response = await fetch(
        'data:image/svg+xml;base64,PHN2ZyB4bWxucz0iaHR0cDovL3d3dy53My5vcmcvMjAwMC9zdmciIHdpZHRoPSI2NHB4IiBoZWlnaHQ9IjY0cHgiIHZpZXdCb3g9IjAgMCA2NCA2NCIgdmVyc2lvbj0iMS4xIj48cmVjdCBmaWxsPSIjMzc3YjM3IiBjeD0iMzIiIGN5PSIzMiIgd2lkdGg9IjY0IiBoZWlnaHQ9IjY0IiByPSIzMiIvPjx0ZXh0IHg9IjUwJSIgeT0iNTAlIiBzdHlsZT0iY29sb3I6ICNmZmY7IGxpbmUtaGVpZ2h0OiAxOyBmb250LWZhbWlseTogJ1JlZEhhdFRleHQnLCdPdmVycGFzcycsb3ZlcnBhc3MsaGVsdmV0aWNhLGFyaWFsLHNhbnMtc2VyaWY7ICIgZmlsbD0iI2ZmZiIgYWxpZ25tZW50LWJhc2VsaW5lPSJtaWRkbGUiIGRvbWluYW50LWJhc2VsaW5lPSJtaWRkbGUiIHRleHQtYW5jaG9yPSJtaWRkbGUiIGZvbnQtc2l6ZT0iMjgiIGZvbnQtd2VpZ2h0PSI0MDAiIGR5PSIuMWVtIj5BQTwvdGV4dD48L3N2Zz4=',
      );
      const buffer = Buffer.from(await response.arrayBuffer());
      using dir = mkdtempDisposableSync(join(tmpdir(), 'media-repository-'));
      const file = join(dir.path, 'test.webp');
      using decoded = await sut.decodeImage(buffer, { profile: Colorspace.P3, strict: true });
      await sut.generateThumbnail(decoded, options, file);

      expect(statSync(file).blksize).toBeGreaterThan(0);
    });
  });
});
