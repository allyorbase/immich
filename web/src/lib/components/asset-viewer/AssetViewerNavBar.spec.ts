import AssetViewerNavBar from '#lib/components/asset-viewer/AssetViewerNavBar.svelte';
import { lightroomIcon } from '#lib/icons/lightroom.ts';
import { authManager } from '#lib/managers/auth-manager.svelte.ts';
import { queryClient } from '#lib/queries/client.ts';
import { getUserConfigQuery } from '#lib/queries/config-user.query.ts';
import { getMyUserQuery } from '#lib/queries/user.query.ts';
import { setSharedLink } from '#lib/utils.ts';
import { payload } from '#test/common/payloads.ts';
import { factory } from '#test/unit/factories.ts';
import { test } from '#test/unit/fixtures.ts';
import { AssetTypeEnum, AssetVisibility } from '@immich/sdk';
import { TooltipProvider } from '@immich/ui';
import { render } from 'vitest-browser-svelte';
import { page } from 'vitest/browser';

describe('AssetViewerNavBar', () => {
  const props = {
    onClose: () => {},
    isPlayingOriginalVideo: false,
    setPlayOriginalVideo: () => {},
  };
  const ownerId = 'lightroom-owner';
  const jpeg = factory.asset({ ownerId, originalFileName: 'photo.jpg' });
  const raw = factory.asset({ ownerId, originalFileName: 'photo.RAF' });
  const stack = { id: 'stack-id', primaryAssetId: jpeg.id, assets: [jpeg, raw] };
  const button = () => page.getByRole('button', { name: 'open_in_lightroom' });
  const openViewer = (overrides: Partial<Parameters<typeof AssetViewerNavBar>[1]> = {}) =>
    render(AssetViewerNavBar, { asset: jpeg, ...props, ...overrides }, { wrapper: TooltipProvider });

  beforeEach(() => {
    vi.stubGlobal('navigator', { userAgent: 'Mozilla/5.0 (Windows NT 10.0; Win64; x64)', maxTouchPoints: 0 });
    authManager.setUser(factory.user({ id: ownerId }));
    authManager.setPreferences(factory.preferences({ cast: { gCastEnabled: false } }));
    queryClient.setQueryData(getUserConfigQuery().queryKey, payload.userConfig());
  });

  afterEach(() => {
    document.querySelector('iframe[data-lightroom-launcher]')?.remove();
    setSharedLink(undefined);
    vi.unstubAllGlobals();
    vi.restoreAllMocks();
  });

  test('shows back and delete buttons', async () => {
    await openViewer();
    await expect.element(page.getByRole('button', { name: 'go_back' })).toBeInTheDocument();
    await expect.element(page.getByRole('button', { name: 'delete' })).toBeInTheDocument();
  });

  test('shows a desktop button that launches the RAW from the viewed JPEG stack', async () => {
    const setSource = vi.spyOn(HTMLIFrameElement.prototype, 'src', 'set').mockImplementation(() => {});
    await openViewer({ stack });
    await expect.element(button()).toHaveAttribute('aria-label', 'open_in_lightroom');
    await expect.element(button()).not.toHaveTextContent('open_in_lightroom');
    expect(button().element().querySelector(':scope svg path')?.getAttribute('d')).toBe(lightroomIcon);
    await button().click();
    expect(setSource).toHaveBeenCalledExactlyOnceWith(`immich-lightroom://open?asset=${raw.id}`);
  });

  test('falls back to the viewed original when there is no RAW', async () => {
    const setSource = vi.spyOn(HTMLIFrameElement.prototype, 'src', 'set').mockImplementation(() => {});
    await openViewer();
    await button().click();
    expect(setSource).toHaveBeenCalledExactlyOnceWith(`immich-lightroom://open?asset=${jpeg.id}`);
  });

  test.each([
    ['iPhone', 5],
    ['iPad', 5],
    ['Macintosh', 5],
    ['Linux; Android 15', 5],
  ])('hides the button on mobile (%s)', async (userAgent, maxTouchPoints) => {
    vi.stubGlobal('navigator', { userAgent, maxTouchPoints });
    await openViewer();
    await expect.element(button()).not.toBeInTheDocument();
  });

  test('hides the button on shared links, even for the owner', async () => {
    setSharedLink(factory.sharedLink({ allowDownload: false }));
    await openViewer();
    await expect.element(button()).not.toBeInTheDocument();
  });

  test('hides the button when signed out', async () => {
    queryClient.removeQueries({ queryKey: getMyUserQuery().queryKey });
    await openViewer();
    await expect.element(button()).not.toBeInTheDocument();
  });

  test.each([
    { type: AssetTypeEnum.Video },
    { isOffline: true },
    { isTrashed: true },
    { visibility: AssetVisibility.Locked },
    { ownerId: 'someone-else' },
  ])('hides the button for ineligible assets (%s)', async (properties) => {
    await openViewer({ asset: { ...jpeg, ...properties } });
    await expect.element(button()).not.toBeInTheDocument();
  });
});
