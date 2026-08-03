import { exiftool } from 'exiftool-vendored';
import sharp from 'sharp';
import { AssetFace } from 'src/database';
import { AssetEditAction, FujiDevelopProcessModel, FujiProfileSlug, MirrorAxis } from 'src/dtos/editing.dto';
import { AssetOcrResponseDto } from 'src/dtos/ocr.dto';
import { ImageFormat, SourceType } from 'src/enum';
import { LoggingRepository } from 'src/repositories/logging.repository';
import { BoundingBox } from 'src/repositories/machine-learning.repository';
import {
  FujiPrepareRequest,
  FujiPreviewHeader,
  FujiPreviewQueueFullError,
  FujiPreviewRequest,
  FujiRenderRequest,
  FujiRenderSupersededError,
  FUJI_PROFILE_METADATA,
  MediaRepository,
} from 'src/repositories/media.repository';
import { checkFaceVisibility, checkOcrVisibility } from 'src/utils/editor';
import { automock } from 'test/utils';

const getPixelColor = async (buffer: Buffer, x: number, y: number) => {
  const metadata = await sharp(buffer).metadata();
  const width = metadata.width!;
  const { data } = await sharp(buffer).raw().toBuffer({ resolveWithObject: true });
  const idx = (y * width + x) * 4;
  return {
    r: data[idx],
    g: data[idx + 1],
    b: data[idx + 2],
  };
};

const buildTestQuadImage = async () => {
  // build a 4 quadrant image for testing mirroring
  const base = sharp({
    create: { width: 1000, height: 1000, channels: 3, background: { r: 0, g: 0, b: 0 } },
  }).png();

  const tl = await sharp({
    create: { width: 500, height: 500, channels: 3, background: { r: 255, g: 0, b: 0 } },
  })
    .png()
    .toBuffer();

  const tr = await sharp({
    create: { width: 500, height: 500, channels: 3, background: { r: 0, g: 255, b: 0 } },
  })
    .png()
    .toBuffer();

  const bl = await sharp({
    create: { width: 500, height: 500, channels: 3, background: { r: 0, g: 0, b: 255 } },
  })
    .png()
    .toBuffer();

  const br = await sharp({
    create: { width: 500, height: 500, channels: 3, background: { r: 255, g: 255, b: 0 } },
  })
    .png()
    .toBuffer();

  const image = base.composite([
    { input: tl, left: 0, top: 0 }, // top-left
    { input: tr, left: 500, top: 0 }, // top-right
    { input: bl, left: 0, top: 500 }, // bottom-left
    { input: br, left: 500, top: 500 }, // bottom-right
  ]);

  return image.png().toBuffer();
};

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
          filmModeCode: 0x000,
          saturationCode: 0x8000,
        },
        [FujiProfileSlug.VelviaVivid]: {
          filmMode: 'Velvia/Vivid',
          filmModeCode: 0x200,
          saturationCode: 0x8000,
        },
        [FujiProfileSlug.AstiaSoft]: { filmMode: 'ASTIA/Soft', filmModeCode: 0x120, saturationCode: 0x8000 },
        [FujiProfileSlug.ClassicChrome]: {
          filmMode: 'CLASSIC CHROME',
          filmModeCode: 0x600,
          saturationCode: 0x8000,
        },
        [FujiProfileSlug.RealaAceV2]: { filmMode: 'REALA ACE', filmModeCode: 0xb00, saturationCode: 0x8000 },
        [FujiProfileSlug.ProNegHi]: { filmMode: 'PRO Neg. Hi', filmModeCode: 0x501, saturationCode: 0x8000 },
        [FujiProfileSlug.ProNegStd]: { filmMode: 'PRO Neg. Std', filmModeCode: 0x500, saturationCode: 0x8000 },
        [FujiProfileSlug.ClassicNeg]: { filmMode: 'Classic Neg.', filmModeCode: 0x800, saturationCode: 0x8000 },
        [FujiProfileSlug.NostalgicNeg]: {
          filmMode: 'Nostalgic Neg.',
          filmModeCode: 0xa00,
          saturationCode: 0x8000,
        },
        [FujiProfileSlug.EternaCinema]: {
          filmMode: 'ETERNA/Cinema',
          filmModeCode: 0x700,
          saturationCode: 0x8000,
        },
        [FujiProfileSlug.BleachBypass]: {
          filmMode: 'ETERNA BLEACH BYPASS',
          filmModeCode: 0x900,
          saturationCode: 0x8000,
        },
        [FujiProfileSlug.Acros]: { filmMode: 'ACROS', filmModeCode: 0x000, saturationCode: 0x500 },
        [FujiProfileSlug.AcrosGFilter]: {
          filmMode: 'ACROS+G Filter',
          filmModeCode: 0x000,
          saturationCode: 0x503,
        },
        [FujiProfileSlug.AcrosRFilter]: {
          filmMode: 'ACROS+R Filter',
          filmModeCode: 0x000,
          saturationCode: 0x501,
        },
        [FujiProfileSlug.AcrosYeFilter]: {
          filmMode: 'ACROS+Ye Filter',
          filmModeCode: 0x000,
          saturationCode: 0x502,
        },
        [FujiProfileSlug.Monochrome]: { filmMode: 'MONOCHROME', filmModeCode: 0x000, saturationCode: 0x300 },
        [FujiProfileSlug.MonochromeGFilter]: {
          filmMode: 'MONOCHROME+G Filter',
          filmModeCode: 0x000,
          saturationCode: 0x303,
        },
        [FujiProfileSlug.MonochromeRFilter]: {
          filmMode: 'MONOCHROME+R Filter',
          filmModeCode: 0x000,
          saturationCode: 0x301,
        },
        [FujiProfileSlug.MonochromeYeFilter]: {
          filmMode: 'MONOCHROME+Ye Filter',
          filmModeCode: 0x000,
          saturationCode: 0x302,
        },
        [FujiProfileSlug.Sepia]: { filmMode: 'SEPIA', filmModeCode: 0x000, saturationCode: 0x310 },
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

      expect(write).toHaveBeenNthCalledWith(1, outputPath, {}, {
        ignoreMinorErrors: true,
        writeArgs: [
          '-TagsFromFile',
          sourcePath,
          '-all:all',
          '--Comment',
          '--ICC_Profile',
          '-overwrite_original',
        ],
      });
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

  describe('applyEdits (single actions)', () => {
    it('should apply crop edit correctly', async () => {
      const result = sut['applyEdits'](
        sharp({
          create: {
            width: 1000,
            height: 1000,
            channels: 4,
            background: { r: 255, g: 0, b: 0, alpha: 0.5 },
          },
        }).png(),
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

      const metadata = await result.toBuffer().then((buf) => sharp(buf).metadata());
      expect(metadata.width).toBe(700);
      expect(metadata.height).toBe(300);
    });
    it('should apply rotate edit correctly', async () => {
      const result = sut['applyEdits'](
        sharp({
          create: {
            width: 500,
            height: 1000,
            channels: 4,
            background: { r: 255, g: 0, b: 0, alpha: 0.5 },
          },
        }).png(),
        [
          {
            action: AssetEditAction.Rotate,
            parameters: {
              angle: 90,
            },
          },
        ],
      );

      const metadata = await result.toBuffer().then((buf) => sharp(buf).metadata());
      expect(metadata.width).toBe(1000);
      expect(metadata.height).toBe(500);
    });

    it('should apply mirror edit correctly', async () => {
      const resultHorizontal = sut['applyEdits'](sharp(await buildTestQuadImage()), [
        {
          action: AssetEditAction.Mirror,
          parameters: {
            axis: MirrorAxis.Horizontal,
          },
        },
      ]);

      const bufferHorizontal = await resultHorizontal.toBuffer();
      const metadataHorizontal = await resultHorizontal.metadata();
      expect(metadataHorizontal.width).toBe(1000);
      expect(metadataHorizontal.height).toBe(1000);

      expect(await getPixelColor(bufferHorizontal, 10, 10)).toEqual({ r: 0, g: 255, b: 0 });
      expect(await getPixelColor(bufferHorizontal, 990, 10)).toEqual({ r: 255, g: 0, b: 0 });
      expect(await getPixelColor(bufferHorizontal, 10, 990)).toEqual({ r: 255, g: 255, b: 0 });
      expect(await getPixelColor(bufferHorizontal, 990, 990)).toEqual({ r: 0, g: 0, b: 255 });

      const resultVertical = sut['applyEdits'](sharp(await buildTestQuadImage()), [
        {
          action: AssetEditAction.Mirror,
          parameters: {
            axis: MirrorAxis.Vertical,
          },
        },
      ]);

      const bufferVertical = await resultVertical.toBuffer();
      const metadataVertical = await resultVertical.metadata();
      expect(metadataVertical.width).toBe(1000);
      expect(metadataVertical.height).toBe(1000);

      // top-left should now be bottom-left (blue)
      expect(await getPixelColor(bufferVertical, 10, 10)).toEqual({ r: 0, g: 0, b: 255 });
      // top-right should now be bottom-right (yellow)
      expect(await getPixelColor(bufferVertical, 990, 10)).toEqual({ r: 255, g: 255, b: 0 });
      // bottom-left should now be top-left (red)
      expect(await getPixelColor(bufferVertical, 10, 990)).toEqual({ r: 255, g: 0, b: 0 });
      // bottom-right should now be top-right (blue)
      expect(await getPixelColor(bufferVertical, 990, 990)).toEqual({ r: 0, g: 255, b: 0 });
    });
  });

  describe('applyEdits (multiple sequential edits)', () => {
    it('should apply horizontal mirror then vertical mirror (equivalent to 180° rotation)', async () => {
      const imageBuffer = await buildTestQuadImage();
      const result = sut['applyEdits'](sharp(imageBuffer), [
        { action: AssetEditAction.Mirror, parameters: { axis: MirrorAxis.Horizontal } },
        { action: AssetEditAction.Mirror, parameters: { axis: MirrorAxis.Vertical } },
      ]);

      const buffer = await result.png().toBuffer();
      const metadata = await sharp(buffer).metadata();
      expect(metadata.width).toBe(1000);
      expect(metadata.height).toBe(1000);

      expect(await getPixelColor(buffer, 10, 10)).toEqual({ r: 255, g: 255, b: 0 });
      expect(await getPixelColor(buffer, 990, 10)).toEqual({ r: 0, g: 0, b: 255 });
      expect(await getPixelColor(buffer, 10, 990)).toEqual({ r: 0, g: 255, b: 0 });
      expect(await getPixelColor(buffer, 990, 990)).toEqual({ r: 255, g: 0, b: 0 });
    });

    it('should apply rotate 90° then horizontal mirror', async () => {
      const imageBuffer = await buildTestQuadImage();
      const result = sut['applyEdits'](sharp(imageBuffer), [
        { action: AssetEditAction.Rotate, parameters: { angle: 90 } },
        { action: AssetEditAction.Mirror, parameters: { axis: MirrorAxis.Horizontal } },
      ]);

      const buffer = await result.png().toBuffer();
      const metadata = await sharp(buffer).metadata();
      expect(metadata.width).toBe(1000);
      expect(metadata.height).toBe(1000);

      expect(await getPixelColor(buffer, 10, 10)).toEqual({ r: 255, g: 0, b: 0 });
      expect(await getPixelColor(buffer, 990, 10)).toEqual({ r: 0, g: 0, b: 255 });
      expect(await getPixelColor(buffer, 10, 990)).toEqual({ r: 0, g: 255, b: 0 });
      expect(await getPixelColor(buffer, 990, 990)).toEqual({ r: 255, g: 255, b: 0 });
    });

    it('should apply 180° rotation', async () => {
      const imageBuffer = await buildTestQuadImage();
      const result = sut['applyEdits'](sharp(imageBuffer), [
        { action: AssetEditAction.Rotate, parameters: { angle: 180 } },
      ]);

      const buffer = await result.png().toBuffer();
      const metadata = await sharp(buffer).metadata();
      expect(metadata.width).toBe(1000);
      expect(metadata.height).toBe(1000);

      expect(await getPixelColor(buffer, 10, 10)).toEqual({ r: 255, g: 255, b: 0 });
      expect(await getPixelColor(buffer, 990, 10)).toEqual({ r: 0, g: 0, b: 255 });
      expect(await getPixelColor(buffer, 10, 990)).toEqual({ r: 0, g: 255, b: 0 });
      expect(await getPixelColor(buffer, 990, 990)).toEqual({ r: 255, g: 0, b: 0 });
    });

    it('should apply 270° rotations', async () => {
      const imageBuffer = await buildTestQuadImage();
      const result = sut['applyEdits'](sharp(imageBuffer), [
        { action: AssetEditAction.Rotate, parameters: { angle: 270 } },
      ]);

      const buffer = await result.png().toBuffer();
      const metadata = await sharp(buffer).metadata();
      expect(metadata.width).toBe(1000);
      expect(metadata.height).toBe(1000);

      expect(await getPixelColor(buffer, 10, 10)).toEqual({ r: 0, g: 255, b: 0 });
      expect(await getPixelColor(buffer, 990, 10)).toEqual({ r: 255, g: 255, b: 0 });
      expect(await getPixelColor(buffer, 10, 990)).toEqual({ r: 255, g: 0, b: 0 });
      expect(await getPixelColor(buffer, 990, 990)).toEqual({ r: 0, g: 0, b: 255 });
    });

    it('should apply crop then rotate 90°', async () => {
      const imageBuffer = await buildTestQuadImage();
      const result = sut['applyEdits'](sharp(imageBuffer), [
        { action: AssetEditAction.Crop, parameters: { x: 0, y: 0, width: 1000, height: 500 } },
        { action: AssetEditAction.Rotate, parameters: { angle: 90 } },
      ]);

      const buffer = await result.png().toBuffer();
      const metadata = await sharp(buffer).metadata();
      expect(metadata.width).toBe(500);
      expect(metadata.height).toBe(1000);

      expect(await getPixelColor(buffer, 10, 10)).toEqual({ r: 255, g: 0, b: 0 });
      expect(await getPixelColor(buffer, 10, 990)).toEqual({ r: 0, g: 255, b: 0 });
    });

    it('should apply rotate 90° then crop', async () => {
      const imageBuffer = await buildTestQuadImage();
      const result = sut['applyEdits'](sharp(imageBuffer), [
        { action: AssetEditAction.Crop, parameters: { x: 0, y: 0, width: 500, height: 1000 } },
        { action: AssetEditAction.Rotate, parameters: { angle: 90 } },
      ]);

      const buffer = await result.png().toBuffer();
      const metadata = await sharp(buffer).metadata();
      expect(metadata.width).toBe(1000);
      expect(metadata.height).toBe(500);

      expect(await getPixelColor(buffer, 10, 10)).toEqual({ r: 0, g: 0, b: 255 });
      expect(await getPixelColor(buffer, 990, 10)).toEqual({ r: 255, g: 0, b: 0 });
    });

    it('should apply vertical mirror then horizontal mirror then rotate 90°', async () => {
      const imageBuffer = await buildTestQuadImage();
      const result = sut['applyEdits'](sharp(imageBuffer), [
        { action: AssetEditAction.Mirror, parameters: { axis: MirrorAxis.Vertical } },
        { action: AssetEditAction.Mirror, parameters: { axis: MirrorAxis.Horizontal } },
        { action: AssetEditAction.Rotate, parameters: { angle: 90 } },
      ]);

      const buffer = await result.png().toBuffer();
      const metadata = await sharp(buffer).metadata();
      expect(metadata.width).toBe(1000);
      expect(metadata.height).toBe(1000);

      expect(await getPixelColor(buffer, 10, 10)).toEqual({ r: 0, g: 255, b: 0 });
      expect(await getPixelColor(buffer, 990, 10)).toEqual({ r: 255, g: 255, b: 0 });
      expect(await getPixelColor(buffer, 10, 990)).toEqual({ r: 255, g: 0, b: 0 });
      expect(await getPixelColor(buffer, 990, 990)).toEqual({ r: 0, g: 0, b: 255 });
    });

    it('should apply crop to single quadrant then mirror', async () => {
      const imageBuffer = await buildTestQuadImage();
      const result = sut['applyEdits'](sharp(imageBuffer), [
        { action: AssetEditAction.Crop, parameters: { x: 0, y: 0, width: 500, height: 500 } },
        { action: AssetEditAction.Mirror, parameters: { axis: MirrorAxis.Horizontal } },
      ]);

      const buffer = await result.png().toBuffer();
      const metadata = await sharp(buffer).metadata();
      expect(metadata.width).toBe(500);
      expect(metadata.height).toBe(500);

      expect(await getPixelColor(buffer, 10, 10)).toEqual({ r: 255, g: 0, b: 0 });
      expect(await getPixelColor(buffer, 490, 10)).toEqual({ r: 255, g: 0, b: 0 });
      expect(await getPixelColor(buffer, 10, 490)).toEqual({ r: 255, g: 0, b: 0 });
      expect(await getPixelColor(buffer, 490, 490)).toEqual({ r: 255, g: 0, b: 0 });
    });

    it('should apply all operations: crop, rotate, mirror', async () => {
      const imageBuffer = await buildTestQuadImage();
      const result = sut['applyEdits'](sharp(imageBuffer), [
        { action: AssetEditAction.Crop, parameters: { x: 0, y: 0, width: 500, height: 1000 } },
        { action: AssetEditAction.Rotate, parameters: { angle: 90 } },
        { action: AssetEditAction.Mirror, parameters: { axis: MirrorAxis.Horizontal } },
      ]);

      const buffer = await result.png().toBuffer();
      const metadata = await sharp(buffer).metadata();
      expect(metadata.width).toBe(1000);
      expect(metadata.height).toBe(500);

      expect(await getPixelColor(buffer, 10, 10)).toEqual({ r: 255, g: 0, b: 0 });
      expect(await getPixelColor(buffer, 990, 10)).toEqual({ r: 0, g: 0, b: 255 });
    });
  });

  describe('checkFaceVisibility', () => {
    const baseFace: AssetFace = {
      id: 'face-1',
      assetId: 'asset-1',
      personId: 'person-1',
      boundingBoxX1: 100,
      boundingBoxY1: 100,
      boundingBoxX2: 200,
      boundingBoxY2: 200,
      imageWidth: 1000,
      imageHeight: 800,
      sourceType: SourceType.MachineLearning,
      isVisible: true,
      updatedAt: new Date(),
      deletedAt: null,
      updateId: '',
    };

    const assetDimensions = { width: 1000, height: 800 };

    describe('with no crop edit', () => {
      it('should return only currently invisible faces when no crop is provided', () => {
        const visibleFace = { ...baseFace, id: 'face-visible', isVisible: true };
        const invisibleFace = { ...baseFace, id: 'face-invisible', isVisible: false };
        const faces = [visibleFace, invisibleFace];
        const result = checkFaceVisibility(faces, assetDimensions);

        expect(result.visible).toEqual([invisibleFace]);
        expect(result.hidden).toEqual([]);
      });

      it('should return empty arrays when all faces are already visible and no crop is provided', () => {
        const faces = [baseFace];
        const result = checkFaceVisibility(faces, assetDimensions);

        expect(result.visible).toEqual([]);
        expect(result.hidden).toEqual([]);
      });

      it('should return all faces when all are invisible and no crop is provided', () => {
        const face1 = { ...baseFace, id: 'face-1', isVisible: false };
        const face2 = { ...baseFace, id: 'face-2', isVisible: false };
        const faces = [face1, face2];
        const result = checkFaceVisibility(faces, assetDimensions);

        expect(result.visible).toEqual([face1, face2]);
        expect(result.hidden).toEqual([]);
      });
    });

    describe('with crop edit', () => {
      it('should mark face as visible when fully inside crop area', () => {
        const crop: BoundingBox = { x1: 0, y1: 0, x2: 500, y2: 400 };
        const faces = [baseFace];
        const result = checkFaceVisibility(faces, assetDimensions, crop);

        expect(result.visible).toEqual(faces);
        expect(result.hidden).toEqual([]);
      });

      it('should mark face as visible when more than 50% inside crop area', () => {
        const crop: BoundingBox = { x1: 150, y1: 150, x2: 650, y2: 550 };
        // Face at (100,100)-(200,200), crop starts at (150,150)
        // Overlap: (150,150)-(200,200) = 50x50 = 2500
        // Face area: 100x100 = 10000
        // Overlap percentage: 25% - should be hidden
        const faces = [baseFace];
        const result = checkFaceVisibility(faces, assetDimensions, crop);

        expect(result.visible).toEqual([]);
        expect(result.hidden).toEqual(faces);
      });

      it('should mark face as hidden when less than 50% inside crop area', () => {
        const crop: BoundingBox = { x1: 250, y1: 250, x2: 750, y2: 650 };
        // Face completely outside crop area
        const faces = [baseFace];
        const result = checkFaceVisibility(faces, assetDimensions, crop);

        expect(result.visible).toEqual([]);
        expect(result.hidden).toEqual(faces);
      });

      it('should mark face as hidden when completely outside crop area', () => {
        const crop: BoundingBox = { x1: 500, y1: 500, x2: 700, y2: 700 };
        const faces = [baseFace];
        const result = checkFaceVisibility(faces, assetDimensions, crop);

        expect(result.visible).toEqual([]);
        expect(result.hidden).toEqual(faces);
      });

      it('should handle multiple faces with mixed visibility', () => {
        const crop: BoundingBox = { x1: 0, y1: 0, x2: 300, y2: 300 };
        const faceInside: AssetFace = {
          ...baseFace,
          id: 'face-inside',
          boundingBoxX1: 50,
          boundingBoxY1: 50,
          boundingBoxX2: 150,
          boundingBoxY2: 150,
        };
        const faceOutside: AssetFace = {
          ...baseFace,
          id: 'face-outside',
          boundingBoxX1: 400,
          boundingBoxY1: 400,
          boundingBoxX2: 500,
          boundingBoxY2: 500,
        };
        const faces = [faceInside, faceOutside];
        const result = checkFaceVisibility(faces, assetDimensions, crop);

        expect(result.visible).toEqual([faceInside]);
        expect(result.hidden).toEqual([faceOutside]);
      });

      it('should handle face at exactly 50% overlap threshold', () => {
        // Face at (0,0)-(100,100), crop at (50,0)-(150,100)
        // Overlap: (50,0)-(100,100) = 50x100 = 5000
        // Face area: 100x100 = 10000
        // Overlap percentage: 50% - exactly at threshold, should be visible
        const faceAtEdge: AssetFace = {
          ...baseFace,
          id: 'face-edge',
          boundingBoxX1: 0,
          boundingBoxY1: 0,
          boundingBoxX2: 100,
          boundingBoxY2: 100,
        };
        const crop: BoundingBox = { x1: 50, y1: 0, x2: 150, y2: 100 };
        const faces = [faceAtEdge];
        const result = checkFaceVisibility(faces, assetDimensions, crop);

        expect(result.visible).toEqual([faceAtEdge]);
        expect(result.hidden).toEqual([]);
      });
    });

    describe('with scaled dimensions', () => {
      it('should handle faces when asset dimensions differ from face image dimensions', () => {
        // Face stored at 1000x800 resolution, but displaying at 500x400
        const scaledDimensions = { width: 500, height: 400 };
        const crop: BoundingBox = { x1: 0, y1: 0, x2: 250, y2: 200 };
        // Face at (100,100)-(200,200) on 1000x800
        // Scaled to 500x400: (50,50)-(100,100)
        // Crop at (0,0)-(250,200) - face is fully inside
        const faces = [baseFace];
        const result = checkFaceVisibility(faces, scaledDimensions, crop);

        expect(result.visible).toEqual(faces);
        expect(result.hidden).toEqual([]);
      });
    });
  });

  describe('checkOcrVisibility', () => {
    const baseOcr: AssetOcrResponseDto & { isVisible: boolean } = {
      id: 'ocr-1',
      assetId: 'asset-1',
      x1: 0.1,
      y1: 0.1,
      x2: 0.2,
      y2: 0.1,
      x3: 0.2,
      y3: 0.2,
      x4: 0.1,
      y4: 0.2,
      boxScore: 0.9,
      textScore: 0.85,
      text: 'Test OCR',
      isVisible: false,
    };

    const assetDimensions = { width: 1000, height: 800 };

    describe('with no crop edit', () => {
      it('should return only currently invisible OCR items when no crop is provided', () => {
        const visibleOcr = { ...baseOcr, id: 'ocr-visible', isVisible: true };
        const invisibleOcr = { ...baseOcr, id: 'ocr-invisible', isVisible: false };
        const ocrs = [visibleOcr, invisibleOcr];
        const result = checkOcrVisibility(ocrs, assetDimensions);

        expect(result.visible).toEqual([invisibleOcr]);
        expect(result.hidden).toEqual([]);
      });

      it('should return empty arrays when all OCR items are already visible and no crop is provided', () => {
        const visibleOcr = { ...baseOcr, isVisible: true };
        const ocrs = [visibleOcr];
        const result = checkOcrVisibility(ocrs, assetDimensions);

        expect(result.visible).toEqual([]);
        expect(result.hidden).toEqual([]);
      });

      it('should return all OCR items when all are invisible and no crop is provided', () => {
        const ocr1 = { ...baseOcr, id: 'ocr-1', isVisible: false };
        const ocr2 = { ...baseOcr, id: 'ocr-2', isVisible: false };
        const ocrs = [ocr1, ocr2];
        const result = checkOcrVisibility(ocrs, assetDimensions);

        expect(result.visible).toEqual([ocr1, ocr2]);
        expect(result.hidden).toEqual([]);
      });
    });

    describe('with crop edit', () => {
      it('should mark OCR as visible when fully inside crop area', () => {
        const crop: BoundingBox = { x1: 0, y1: 0, x2: 500, y2: 400 };
        // OCR box: (0.1,0.1)-(0.2,0.2) on 1000x800 = (100,80)-(200,160)
        // Crop: (0,0)-(500,400) - OCR fully inside
        const ocrs = [baseOcr];
        const result = checkOcrVisibility(ocrs, assetDimensions, crop);

        expect(result.visible).toEqual(ocrs);
        expect(result.hidden).toEqual([]);
      });

      it('should mark OCR as hidden when completely outside crop area', () => {
        const crop: BoundingBox = { x1: 500, y1: 500, x2: 700, y2: 700 };
        // OCR box: (100,80)-(200,160) - completely outside crop
        const ocrs = [baseOcr];
        const result = checkOcrVisibility(ocrs, assetDimensions, crop);

        expect(result.visible).toEqual([]);
        expect(result.hidden).toEqual(ocrs);
      });

      it('should mark OCR as hidden when less than 50% inside crop area', () => {
        const crop: BoundingBox = { x1: 150, y1: 120, x2: 650, y2: 520 };
        // OCR box: (100,80)-(200,160)
        // Crop: (150,120)-(650,520)
        // Overlap: (150,120)-(200,160) = 50x40 = 2000
        // OCR area: 100x80 = 8000
        // Overlap percentage: 25% - should be hidden
        const ocrs = [baseOcr];
        const result = checkOcrVisibility(ocrs, assetDimensions, crop);

        expect(result.visible).toEqual([]);
        expect(result.hidden).toEqual(ocrs);
      });

      it('should handle multiple OCR items with mixed visibility', () => {
        const crop: BoundingBox = { x1: 0, y1: 0, x2: 300, y2: 300 };
        const ocrInside = {
          ...baseOcr,
          id: 'ocr-inside',
        };
        const ocrOutside = {
          ...baseOcr,
          id: 'ocr-outside',
          x1: 0.5,
          y1: 0.5,
          x2: 0.6,
          y2: 0.5,
          x3: 0.6,
          y3: 0.6,
          x4: 0.5,
          y4: 0.6,
        };
        const ocrs = [ocrInside, ocrOutside];
        const result = checkOcrVisibility(ocrs, assetDimensions, crop);

        expect(result.visible).toEqual([ocrInside]);
        expect(result.hidden).toEqual([ocrOutside]);
      });

      it('should handle OCR boxes with rotated/skewed polygons', () => {
        // OCR with a rotated bounding box (not axis-aligned)
        const rotatedOcr = {
          ...baseOcr,
          id: 'ocr-rotated',
          x1: 0.15,
          y1: 0.1,
          x2: 0.25,
          y2: 0.15,
          x3: 0.2,
          y3: 0.25,
          x4: 0.1,
          y4: 0.2,
        };
        const crop: BoundingBox = { x1: 0, y1: 0, x2: 300, y2: 300 };
        const ocrs = [rotatedOcr];
        const result = checkOcrVisibility(ocrs, assetDimensions, crop);

        expect(result.visible).toEqual([rotatedOcr]);
        expect(result.hidden).toEqual([]);
      });
    });

    describe('visibility is only affected by crop (not rotate or mirror)', () => {
      it('should keep all OCR items visible when there is no crop regardless of other transforms', () => {
        // Rotate and mirror edits don't affect visibility - only crop does
        // The visibility functions only take an optional crop parameter
        const ocrs = [baseOcr];

        // Without any crop, all OCR items remain visible
        const result = checkOcrVisibility(ocrs, assetDimensions);

        expect(result.visible).toEqual(ocrs);
        expect(result.hidden).toEqual([]);
      });

      it('should only consider crop for visibility calculation', () => {
        // Even if the image will be rotated/mirrored, visibility is determined
        // solely by whether the OCR box overlaps with the crop area
        const crop: BoundingBox = { x1: 0, y1: 0, x2: 300, y2: 300 };

        const ocrInsideCrop = {
          ...baseOcr,
          id: 'ocr-inside',
          // OCR at (0.1,0.1)-(0.2,0.2) = (100,80)-(200,160) on 1000x800, inside crop
        };

        const ocrOutsideCrop = {
          ...baseOcr,
          id: 'ocr-outside',
          x1: 0.5,
          y1: 0.5,
          x2: 0.6,
          y2: 0.5,
          x3: 0.6,
          y3: 0.6,
          x4: 0.5,
          y4: 0.6,
          // OCR at (500,400)-(600,480) on 1000x800, outside crop
        };

        const ocrs = [ocrInsideCrop, ocrOutsideCrop];
        const result = checkOcrVisibility(ocrs, assetDimensions, crop);

        // OCR inside crop area is visible, OCR outside is hidden
        // This is true regardless of any subsequent rotate/mirror operations
        expect(result.visible).toEqual([ocrInsideCrop]);
        expect(result.hidden).toEqual([ocrOutsideCrop]);
      });
    });
  });
});
