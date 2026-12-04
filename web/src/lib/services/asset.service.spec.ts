import { authManager } from '#lib/managers/auth-manager.svelte.ts';
import { queryClient } from '#lib/queries/client.ts';
import { getUserConfigQuery } from '#lib/queries/config-user.query.ts';
import { getAssetActions, handleDownloadAsset } from '#lib/services/asset.service.ts';
import { getAssetCacheKey, setSharedLink } from '#lib/utils.ts';
import { downloadArchive } from '#lib/utils/asset-utils.ts';
import { payload } from '#test/common/payloads.ts';
import { factory } from '#test/unit/factories.ts';
import { test } from '#test/unit/fixtures.ts';
import { setPage } from '#test/unit/mocks/app-state.svelte.ts';
import { modalManager, toastManager } from '@immich/ui';

describe('AssetService', () => {
  beforeEach(() => {
    queryClient.setQueryData(getUserConfigQuery().queryKey, payload.userConfig());
  });

  afterEach(() => {
    setSharedLink(undefined);
    vi.unstubAllGlobals();
    vi.restoreAllMocks();
  });

  test.each([
    { owns: true, allowDownload: false, expected: true },
    { owns: false, allowDownload: false, expected: false },
    { owns: false, allowDownload: true, expected: true },
  ])(
    'allows shared-link downloads according to ownership and link permissions (%s)',
    ({ owns, allowDownload, expected }) => {
      authManager.setUser(factory.user({ id: owns ? 'owner' : 'non-owner' }));
      authManager.setPreferences(factory.preferences());
      setSharedLink(factory.sharedLink({ allowDownload }));
      const actions = getAssetActions(() => '', factory.asset({ ownerId: 'owner' }));
      expect(actions.SharedLinkDownload.$if?.()).toBe(expected);
    },
  );

  test('uses the browser download link for the original on desktop', async () => {
    vi.stubGlobal('navigator', { userAgent: 'Macintosh', maxTouchPoints: 0 });
    const activateLink = vi.spyOn(HTMLAnchorElement.prototype, 'click').mockImplementation(() => {});
    const showModal = vi.spyOn(modalManager, 'show');
    const asset = factory.asset({ originalFileName: 'photo.jpg' });

    await handleDownloadAsset(asset, { edited: false });

    expect(activateLink).toHaveBeenCalledOnce();
    const link = activateLink.mock.contexts[0] as HTMLAnchorElement;
    expect(link.download).toBe('photo.jpg');
    expect(new URL(link.href).pathname).toBe(`/api/assets/${asset.id}/original`);
    expect(new URL(link.href).searchParams.get('edited')).toBe('false');
    expect(showModal).not.toHaveBeenCalled();
  });

  test('passes edited URLs and shared-link authorization to the in-app iOS dialog', async () => {
    vi.stubGlobal('navigator', { userAgent: 'iPhone', maxTouchPoints: 5 });
    const key = 'download-test-key';
    setSharedLink(factory.sharedLink({ key, allowDownload: true }));
    setPage({ route: { id: '/(user)/share/[key]/[[photos=photos]]/[[assetId=id]]' }, params: { key } });
    const activateLink = vi.spyOn(HTMLAnchorElement.prototype, 'click').mockImplementation(() => {});
    const showModal = vi.spyOn(modalManager, 'show').mockImplementation(() => Promise.resolve(undefined as never));
    const asset = factory.asset({ originalFileName: 'photo.jpg' });

    await handleDownloadAsset(asset, { edited: true });

    expect(activateLink).not.toHaveBeenCalled();
    expect(showModal).toHaveBeenCalledOnce();
    const props = showModal.mock.calls[0][1] as unknown as { loadFiles: (signal: AbortSignal) => Promise<File[]> };
    const request = vi
      .spyOn(globalThis, 'fetch')
      .mockResolvedValue(new Response('original', { headers: { 'Content-Type': 'image/jpeg' } }));
    const signal = new AbortController().signal;
    const files = await props.loadFiles(signal);
    const url = new URL(String(request.mock.calls[0][0]), 'https://immich.test');
    expect(url.pathname).toBe(`/api/assets/${asset.id}/original`);
    expect(url.searchParams.get('edited')).toBe('true');
    expect(url.searchParams.get('key')).toBe(key);
    expect(url.searchParams.get('c')).toBe(getAssetCacheKey(asset));
    expect(request.mock.calls[0][1]).toEqual({ signal });
    expect(await files[0].text()).toBe('original');
  });

  test('shares an edited archive on iOS without submitting a download form', async ({ api, data }) => {
    vi.stubGlobal('navigator', { userAgent: 'iPhone', maxTouchPoints: 5 });
    const key = 'archive-test-key';
    setPage({ route: { id: '/(user)/share/[key]/[[photos=photos]]/[[assetId=id]]' }, params: { key } });
    const image = factory.asset();
    data.addAssets(image);
    const submitForm = vi.spyOn(HTMLFormElement.prototype, 'submit').mockImplementation(() => {});
    const showModal = vi.spyOn(modalManager, 'show').mockImplementation(() => Promise.resolve(undefined as never));

    await downloadArchive('assets', { assetIds: [image.id] });

    await vi.waitFor(() => expect(showModal).toHaveBeenCalledOnce());
    expect(submitForm).not.toHaveBeenCalled();
    const props = showModal.mock.calls[0][1] as unknown as { loadFiles: (signal: AbortSignal) => Promise<File[]> };
    const [file] = await props.loadFiles(new AbortController().signal);
    expect(api.getDownloadInfo).toHaveBeenCalledWith({ params: { key }, body: { assetIds: [image.id] } });
    expect(api.downloadArchive).toHaveBeenCalledWith({
      params: { key },
      body: { assetIds: [image.id], archiveName: file.name.slice(0, -4), edited: true },
    });
    expect(file.name).toMatch(/^assets-.*\.zip$/);
    expect(file.type).toBe('application/zip');
  });

  test('uses original filenames for the image and motion video downloads and toasts', async ({ data }) => {
    const activateLink = vi.spyOn(HTMLAnchorElement.prototype, 'click').mockImplementation(() => {});
    const toast = vi.spyOn(toastManager, 'primary');
    const motion = factory.asset({ originalFileName: 'asset.mov' });
    const image = factory.asset({ originalFileName: 'asset.heic', livePhotoVideoId: motion.id });
    data.addAssets([image, motion]);

    await handleDownloadAsset(image, { edited: false });

    expect(activateLink.mock.contexts.map((link) => (link as HTMLAnchorElement).download)).toEqual([
      'asset.heic',
      'asset-motion.mov',
    ]);
    expect(toast).toHaveBeenCalledTimes(2);
  });
});
