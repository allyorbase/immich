import { AssetTypeEnum, AssetVisibility } from '@immich/sdk';
import { assetFactory } from '@test-data/factories/asset-factory';
import { getLightroomAsset, getLightroomUrl, isLightroomDesktop, openInLightroom } from './lightroom';

const assetId = 'a478ed96-9ef8-4452-847a-864e784b59b7';

describe('Lightroom RAW preference', () => {
  const jpeg = assetFactory.build({
    originalFileName: 'photo.jpg',
    originalPath: '/photos/photo.jpg',
    type: AssetTypeEnum.Image,
    isOffline: false,
  });
  const raw = assetFactory.build({
    originalFileName: 'photo.RAF',
    originalPath: '/photos/photo.RAF',
    type: AssetTypeEnum.Image,
    isOffline: false,
  });
  const stack = { id: 'stack-id', primaryAssetId: jpeg.id, assets: [jpeg, raw] };

  it('prefers the RAW while viewing a JPEG primary', () => {
    expect(getLightroomAsset(jpeg, stack)).toBe(raw);
  });

  it('keeps the currently selected RAW even if there are other RAWs', () => {
    expect(getLightroomAsset(raw, { ...stack, assets: [jpeg, { ...raw, id: 'other-raw' }, raw] })).toBe(raw);
  });

  it.each(['RAF', 'dng', 'CR3', 'nef', 'ARW', 'rw2'])('recognizes %s originals', (extension) => {
    const cameraRaw = { ...raw, originalFileName: `photo.${extension}`, originalPath: `/photos/photo.${extension}` };
    expect(getLightroomAsset(jpeg, { ...stack, assets: [jpeg, cameraRaw] })).toBe(cameraRaw);
  });

  it('opens the viewed original when there is no RAW or no stack', () => {
    expect(getLightroomAsset(jpeg)).toBe(jpeg);
    expect(getLightroomAsset(jpeg, { ...stack, assets: [jpeg] })).toBe(jpeg);
  });

  it('does not treat a Photoshop document as a camera RAW', () => {
    const psd = { ...raw, originalFileName: 'photo.psd', originalPath: '/photos/photo.psd' };
    expect(getLightroomAsset(jpeg, { ...stack, assets: [jpeg, psd] })).toBe(jpeg);
  });

  it('does not silently fall back while the stack is loading or stale', () => {
    const stacked = { ...jpeg, stack: { id: stack.id, primaryAssetId: jpeg.id, assetCount: 2 } };
    expect(getLightroomAsset(stacked)).toBe('lightroom_stack_loading');
    expect(getLightroomAsset(stacked, { ...stack, id: 'previous-stack' })).toBe('lightroom_stack_loading');
    expect(getLightroomAsset(stacked, { ...stack, assets: [raw] })).toBe('lightroom_stack_loading');
    expect(getLightroomAsset(stacked, stack)).toBe(raw);
  });

  it('ignores a previous photo stack for an unstacked image', () => {
    expect(getLightroomAsset(jpeg, { ...stack, assets: [raw] })).toBe(jpeg);
  });

  it('asks the user to select a member when multiple RAWs exist', () => {
    expect(getLightroomAsset(jpeg, { ...stack, assets: [jpeg, raw, { ...raw, id: 'other-raw' }] })).toBe(
      'lightroom_multiple_raws',
    );
  });

  it.each([{ isOffline: true }, { isTrashed: true }, { visibility: AssetVisibility.Locked }])(
    'does not silently open a JPEG when its RAW is unavailable (%s)',
    (unavailable) => {
      expect(getLightroomAsset(jpeg, { ...stack, assets: [jpeg, { ...raw, ...unavailable }] })).toBe(
        'lightroom_raw_unavailable',
      );
    },
  );
});

afterEach(() => {
  document.querySelector('iframe[data-lightroom-launcher]')?.remove();
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
});

describe('Lightroom protocol helper', () => {
  beforeEach(() => {
    // Exercise the DOM handoff without launching a real desktop application.
    vi.spyOn(HTMLIFrameElement.prototype, 'src', 'set').mockImplementation(() => {});
  });

  it('uses exactly the documented URI with no credentials, paths or extra parameters', () => {
    expect(getLightroomUrl(assetId)).toBe(`immich-lightroom://open?asset=${assetId}`);
  });

  it.each(['', '../photo.raf', 'https://example.com', `${assetId}&path=C:/photo.raf`, `${assetId}#secret`])(
    'rejects invalid asset identifiers (%s)',
    (value) => {
      expect(() => getLightroomUrl(value)).toThrow('asset UUID');
    },
  );

  it('launches synchronously inside a hidden frame, not a visible tab or the Immich page', () => {
    const setSource = vi.spyOn(HTMLIFrameElement.prototype, 'src', 'set');
    const openWindow = vi.spyOn(globalThis, 'open').mockImplementation(() => null);
    const clickLink = vi.spyOn(HTMLAnchorElement.prototype, 'click').mockImplementation(() => {});
    const originalUrl = location.href;
    openInLightroom(assetId);
    const frame = document.querySelector<HTMLIFrameElement>('iframe[data-lightroom-launcher]');
    expect(setSource).toHaveBeenCalledExactlyOnceWith(`immich-lightroom://open?asset=${assetId}`);
    expect(setSource.mock.contexts[0]).toBe(frame);
    expect(frame?.isConnected).toBe(true);
    expect(frame?.hidden).toBe(true);
    expect(frame?.tabIndex).toBe(-1);
    expect(frame).toHaveAttribute('aria-hidden', 'true');
    expect(openWindow).not.toHaveBeenCalled();
    expect(clickLink).not.toHaveBeenCalled();
    expect(location.href).toBe(originalUrl);
    expect(document.querySelector('a[href^="immich-lightroom:"]')).toBeNull();
  });

  it('reuses the same frame for repeated clicks and different assets', () => {
    const setSource = vi.spyOn(HTMLIFrameElement.prototype, 'src', 'set');
    const secondId = '0321c3f4-9292-4549-ad5d-a6f60b7c59bc';
    openInLightroom(assetId);
    const frame = document.querySelector('iframe[data-lightroom-launcher]');
    openInLightroom(assetId);
    openInLightroom(secondId);
    expect(document.querySelectorAll('iframe[data-lightroom-launcher]')).toHaveLength(1);
    expect(setSource.mock.contexts).toEqual([frame, frame, frame]);
    expect(setSource).toHaveBeenNthCalledWith(2, `immich-lightroom://open?asset=${assetId}`);
    expect(setSource).toHaveBeenLastCalledWith(`immich-lightroom://open?asset=${secondId}`);
  });

  it('does not tear down a pending protocol confirmation on a timer', () => {
    vi.useFakeTimers();
    try {
      openInLightroom(assetId);
      vi.advanceTimersByTime(120_000);
      expect(document.querySelector('iframe[data-lightroom-launcher]')).not.toBeNull();
    } finally {
      vi.useRealTimers();
    }
  });

  it('does not create a frame for invalid identifiers', () => {
    expect(() => openInLightroom('invalid')).toThrow('asset UUID');
    expect(document.querySelector('iframe[data-lightroom-launcher]')).toBeNull();
  });

  it('does not fall back to a new tab if the browser rejects the handoff', () => {
    const openWindow = vi.spyOn(globalThis, 'open').mockImplementation(() => null);
    vi.spyOn(HTMLIFrameElement.prototype, 'src', 'set').mockImplementation(() => {
      throw new Error('Blocked');
    });
    expect(() => openInLightroom(assetId)).toThrow('Blocked');
    expect(openWindow).not.toHaveBeenCalled();
    expect(document.querySelector('a[href^="immich-lightroom:"]')).toBeNull();
  });

  it.each([
    ['Mozilla/5.0 (Windows NT 10.0; Win64; x64)', 0, true],
    ['Mozilla/5.0 (Windows NT 10.0; Win64; x64)', 10, true],
    ['Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7)', 0, true],
    ['Mozilla/5.0 (X11; Linux x86_64)', 0, true],
    ['Mozilla/5.0 (iPhone; CPU iPhone OS 18_0 like Mac OS X)', 5, false],
    ['Mozilla/5.0 (iPad; CPU OS 18_0 like Mac OS X)', 5, false],
    ['Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7)', 5, false],
    ['Mozilla/5.0 (Linux; Android 15)', 5, false],
  ])('detects desktop eligibility for %s (%i touch points)', (userAgent, maxTouchPoints, expected) => {
    vi.stubGlobal('navigator', { userAgent, maxTouchPoints });
    expect(isLightroomDesktop()).toBe(expected);
  });

  it('does not show the action during server rendering', () => {
    vi.stubGlobal('navigator', undefined);
    expect(isLightroomDesktop()).toBe(false);
  });
});
