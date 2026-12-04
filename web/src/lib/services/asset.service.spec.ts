import { getAssetInfo } from '@immich/sdk';
import { modalManager, toastManager } from '@immich/ui';
import { vitest } from 'vitest';
import { authManager } from '$lib/managers/auth-manager.svelte';
import { getAssetActions, handleDownloadAsset } from '$lib/services/asset.service';
import { downloadUrl, getAssetMediaUrl, setSharedLink } from '$lib/utils';
import { getFormatter } from '$lib/utils/i18n';
import { assetFactory } from '@test-data/factories/asset-factory';
import { preferencesFactory } from '@test-data/factories/preferences-factory';
import { sharedLinkFactory } from '@test-data/factories/shared-link-factory';
import { userAdminFactory } from '@test-data/factories/user-factory';

vitest.mock('@immich/ui', () => ({
  modalManager: { show: vitest.fn() },
  toastManager: {
    primary: vitest.fn(),
  },
}));

vitest.mock('$lib/utils/i18n', () => ({
  getFormatter: vitest.fn(),
  getPreferredLocale: vitest.fn(),
}));

vitest.mock('@immich/sdk');

vitest.mock('$lib/utils', async () => {
  const originalModule = await vitest.importActual('$lib/utils');
  return {
    ...originalModule,
    sleep: vitest.fn(),
    downloadUrl: vitest.fn(),
    getAssetMediaUrl: vitest.fn(),
  };
});

vi.mock(import('$lib/managers/feature-flags-manager.svelte'), function () {
  return {
    featureFlagsManager: { init: vi.fn(), loadFeatureFlags: vi.fn(), value: {} } as never,
  };
});

describe('AssetService', () => {
  describe('getAssetActions', () => {
    beforeEach(() => {
      authManager.setPreferences(preferencesFactory.build());
    });

    it('should allow shared link downloads if the user owns the asset and shared link downloads are disabled', () => {
      const ownerId = 'owner';
      const user = userAdminFactory.build({ id: ownerId });
      const asset = assetFactory.build({ ownerId });
      authManager.setUser(user);
      setSharedLink(sharedLinkFactory.build({ allowDownload: false }));
      const assetActions = getAssetActions(() => '', asset);
      expect(assetActions.SharedLinkDownload.$if?.()).toStrictEqual(true);
    });

    it('should not allow shared link downloads if the user does not own the asset and shared link downloads are disabled', () => {
      const ownerId = 'owner';
      const user = userAdminFactory.build({ id: 'non-owner' });
      const asset = assetFactory.build({ ownerId });
      authManager.setUser(user);
      setSharedLink(sharedLinkFactory.build({ allowDownload: false }));
      const assetActions = getAssetActions(() => '', asset);
      expect(assetActions.SharedLinkDownload.$if?.()).toStrictEqual(false);
    });

    it('should allow shared link downloads if shared link downloads are enabled regardless of user', () => {
      const asset = assetFactory.build();
      setSharedLink(sharedLinkFactory.build({ allowDownload: true }));
      const assetActions = getAssetActions(() => '', asset);
      expect(assetActions.SharedLinkDownload.$if?.()).toStrictEqual(true);
    });
  });

  describe('handleDownloadAsset', () => {
    beforeEach(() => {
      vi.clearAllMocks();
      vi.mocked(getAssetMediaUrl).mockImplementation(
        ({ id, edited }) => `/api/assets/${id}/original?edited=${edited}&key=download-test-key`,
      );
    });

    afterEach(() => vi.unstubAllGlobals());

    it('uses the existing download link on desktop', async () => {
      vi.stubGlobal('navigator', { userAgent: 'Macintosh', maxTouchPoints: 0 });
      vitest.mocked(getFormatter).mockResolvedValue(() => 'Downloading');
      const asset = assetFactory.build({ originalFileName: 'photo.jpg' });
      await handleDownloadAsset(asset, { edited: false });
      expect(downloadUrl).toHaveBeenCalledWith(expect.stringContaining(asset.id), 'photo.jpg');
      expect(modalManager.show).not.toHaveBeenCalled();
    });

    it('opens the in-app iOS dialog and preserves edited URLs and shared-link authorization', async () => {
      vi.stubGlobal('navigator', { userAgent: 'iPhone', maxTouchPoints: 5 });
      vitest.mocked(getFormatter).mockResolvedValue(() => 'Downloading');
      setSharedLink(sharedLinkFactory.build({ key: 'download-test-key', allowDownload: true }));
      const fetch = vi.fn().mockResolvedValue(new Response('original', { headers: { 'Content-Type': 'image/jpeg' } }));
      vi.stubGlobal('fetch', fetch);
      const asset = assetFactory.build({ originalFileName: 'photo.jpg' });
      await handleDownloadAsset(asset, { edited: true });
      expect(downloadUrl).not.toHaveBeenCalled();
      expect(modalManager.show).toHaveBeenCalledOnce();
      const props = vi.mocked(modalManager.show).mock.calls[0][1] as unknown as {
        loadFiles: (signal: AbortSignal) => Promise<File[]>;
      };
      const signal = new AbortController().signal;
      const files = await props.loadFiles(signal);
      expect(getAssetMediaUrl).toHaveBeenCalledWith({
        id: asset.id,
        size: 'original',
        edited: true,
        cacheKey: asset.thumbhash,
      });
      const url = new URL(fetch.mock.calls[0][0], 'https://immich.test');
      expect(url.pathname).toBe(`/api/assets/${asset.id}/original`);
      expect(url.searchParams.get('edited')).toBe('true');
      expect(url.searchParams.get('key')).toBe('download-test-key');
      expect(fetch.mock.calls[0][1]).toEqual({ signal });
      expect(await files[0].text()).toBe('original');
    });

    it('should use the asset originalFileName when showing toasts', async () => {
      const $t = vitest.fn().mockReturnValue('formatter');
      vitest.mocked(getFormatter).mockResolvedValue($t);
      const asset = assetFactory.build({ originalFileName: 'asset.heic' });
      await handleDownloadAsset(asset, { edited: false });
      expect($t).toHaveBeenNthCalledWith(1, 'downloading_asset_filename', { values: { filename: 'asset.heic' } });
      expect(toastManager.primary).toHaveBeenCalledWith('formatter');
    });

    it('should use the motion asset originalFileName when showing toasts', async () => {
      const $t = vitest.fn().mockReturnValue('formatter');
      vitest.mocked(getFormatter).mockResolvedValue($t);
      const motionAsset = assetFactory.build({ originalFileName: 'asset.mov' });
      vitest.mocked(getAssetInfo).mockResolvedValue(motionAsset);
      const asset = assetFactory.build({ originalFileName: 'asset.heic', livePhotoVideoId: '1' });
      await handleDownloadAsset(asset, { edited: false });
      expect($t).toHaveBeenNthCalledWith(1, 'downloading_asset_filename', { values: { filename: 'asset.heic' } });
      expect($t).toHaveBeenNthCalledWith(2, 'downloading_asset_filename', { values: { filename: 'asset-motion.mov' } });
      expect(toastManager.primary).toHaveBeenCalledWith('formatter');
    });
  });
});
