import { assetFactory } from '@test-data/factories/asset-factory';
import {
  createFujiDevelopParameters,
  defaultFujiDevelopSettings,
  findFujiDevelopSourceAsset,
  FUJI_DEVELOP_ACTION,
  FUJI_DEVELOP_PROCESS_MODEL,
  isFujiDevelopParameters,
  isSupportedFujiRawAsset,
  mergeFujiDevelopEdit,
  prepareFujiDevelopPreview,
  renderFujiDevelopPreview,
  type StoredAssetEdit,
} from './fuji-develop';

describe('Fuji RAW development utilities', () => {
  afterEach(() => {
    vi.unstubAllGlobals();
  });

  it('validates the versioned renderer parameter contract', () => {
    const parameters = createFujiDevelopParameters('nostalgic-neg', defaultFujiDevelopSettings());

    expect(isFujiDevelopParameters(parameters)).toBe(true);
    expect(isFujiDevelopParameters({ ...parameters, processModel: 'future-model' })).toBe(false);
    expect(isFujiDevelopParameters({ ...parameters, exposure: 5.01 })).toBe(false);
  });

  it('replaces only Fuji development while preserving native edits with crop first', () => {
    const oldParameters = createFujiDevelopParameters('provia-standard', defaultFujiDevelopSettings());
    const newParameters = createFujiDevelopParameters('nostalgic-neg', {
      ...defaultFujiDevelopSettings(),
      highlights: -42,
    });
    const edits: StoredAssetEdit[] = [
      { id: 'rotate-id', action: 'rotate', parameters: { angle: 90 } },
      { id: 'old-fuji-id', action: FUJI_DEVELOP_ACTION, parameters: oldParameters },
      { id: 'crop-id', action: 'crop', parameters: { x: 0.1, y: 0.2, width: 0.7, height: 0.6 } },
      { id: 'mirror-id', action: 'mirror', parameters: { axis: 'horizontal' } },
    ];

    const merged = mergeFujiDevelopEdit(edits, newParameters);

    expect(merged.map(({ action }) => action)).toEqual(['crop', 'rotate', 'mirror', FUJI_DEVELOP_ACTION]);
    expect(merged.at(-1)?.parameters).toEqual(newParameters);
    expect(merged.every((edit) => edit.id === undefined)).toBe(true);
  });

  it('identifies supported Fujifilm RAF assets', () => {
    const asset = assetFactory.build({
      originalFileName: 'DXT51946.RAF',
      originalPath: '/photos/DXT51946.RAF',
      isOffline: false,
      exifInfo: { make: 'FUJIFILM', model: 'X-T5' },
    });

    expect(isSupportedFujiRawAsset(asset)).toBe(true);
    expect(isSupportedFujiRawAsset({ ...asset, exifInfo: { ...asset.exifInfo, model: 'X100VI' } })).toBe(true);
    expect(
      isSupportedFujiRawAsset({ ...asset, originalFileName: 'DXT51946.JPG', originalPath: '/photos/DXT51946.JPG' }),
    ).toBe(false);
    expect(isSupportedFujiRawAsset({ ...asset, exifInfo: { ...asset.exifInfo, model: 'X-T4' } })).toBe(false);
    expect(FUJI_DEVELOP_PROCESS_MODEL).toBe('lightroom-pv2012-independent-v6');
  });

  it('resolves the only supported RAW in a stack without guessing between multiple RAWs', () => {
    const raw = assetFactory.build({
      id: 'raw-id',
      originalFileName: 'DXT51946.RAF',
      originalPath: '/photos/DXT51946.RAF',
      exifInfo: { make: 'FUJIFILM', model: 'X-T5' },
    });
    const jpeg = assetFactory.build({ id: 'jpeg-id', originalFileName: 'DXT51946-edit.jpg' });
    const stack = { id: 'stack-id', primaryAssetId: raw.id, assets: [raw, jpeg] };

    expect(findFujiDevelopSourceAsset(jpeg, stack)).toEqual(raw);
    expect(findFujiDevelopSourceAsset(raw, stack)).toEqual(raw);

    const secondRaw = { ...raw, id: 'second-raw-id' };
    expect(findFujiDevelopSourceAsset(jpeg, { ...stack, assets: [raw, secondRaw, jpeg] })).toBeUndefined();
  });

  it('requests a bounded transient JPEG preview without sending persisted edit IDs', async () => {
    const fetchMock = vi.fn().mockResolvedValue(
      new Response(new Uint8Array([255, 216, 255, 217]), {
        status: 200,
        headers: {
          'content-type': 'image/jpeg',
          'content-length': '4',
          'x-fuji-image-width': '1440',
          'x-fuji-image-height': '960',
          'x-fuji-recipe-revision': 'b'.repeat(64),
        },
      }),
    );
    vi.stubGlobal('fetch', fetchMock);
    const parameters = createFujiDevelopParameters('nostalgic-neg', defaultFujiDevelopSettings());

    const result = await renderFujiDevelopPreview({
      sourceAssetId: 'raw/id',
      edits: [{ id: 'database-only-id', action: FUJI_DEVELOP_ACTION, parameters }],
    });

    expect(fetchMock).toHaveBeenCalledOnce();
    expect(fetchMock.mock.calls[0][0]).toMatch(/\/assets\/raw%2Fid\/edits\/preview$/);
    expect(fetchMock.mock.calls[0][1]).toMatchObject({
      method: 'POST',
      headers: { accept: 'image/jpeg', 'content-type': 'application/json' },
      cache: 'no-store',
    });
    expect(JSON.parse(fetchMock.mock.calls[0][1].body)).toEqual({
      edits: [{ action: FUJI_DEVELOP_ACTION, parameters }],
    });
    expect(result).toMatchObject({ sourceAssetId: 'raw/id', width: 1440, height: 960, recipeRevision: 'b'.repeat(64) });
    expect(result.blob.type).toBe('image/jpeg');
    expect(result.blob.size).toBe(4);
  });

  it('starts a non-publishing source preparation request', async () => {
    const fetchMock = vi.fn().mockResolvedValue(
      Response.json({
        cacheKey: 'c'.repeat(64),
        state: 'ready',
        cameraModel: 'X-T5',
        width: 1449,
        height: 966,
        cacheHit: false,
        elapsedMs: 123,
      }),
    );
    vi.stubGlobal('fetch', fetchMock);

    await prepareFujiDevelopPreview({ sourceAssetId: 'raw/id' });

    expect(fetchMock).toHaveBeenCalledOnce();
    expect(fetchMock.mock.calls[0][0]).toMatch(/\/assets\/raw%2Fid\/edits\/preview\/prepare$/);
    expect(fetchMock.mock.calls[0][1]).toMatchObject({
      method: 'POST',
      headers: { accept: 'application/json' },
      cache: 'no-store',
    });
  });

  it('rejects preview responses that do not satisfy the binary response contract', async () => {
    vi.stubGlobal(
      'fetch',
      vi.fn().mockResolvedValue(
        new Response('not a jpeg', {
          status: 200,
          headers: {
            'content-type': 'text/plain',
            'x-fuji-image-width': '1440',
            'x-fuji-image-height': '960',
            'x-fuji-recipe-revision': 'b'.repeat(64),
          },
        }),
      ),
    );

    await expect(
      renderFujiDevelopPreview({
        sourceAssetId: 'raw-id',
        edits: [
          {
            action: FUJI_DEVELOP_ACTION,
            parameters: createFujiDevelopParameters('nostalgic-neg', defaultFujiDevelopSettings()),
          },
        ],
      }),
    ).rejects.toThrow('not a JPEG');
  });
});
