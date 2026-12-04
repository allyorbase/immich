import { AssetTypeEnum, AssetVisibility } from '@immich/sdk';
import '@testing-library/jest-dom';
import { fireEvent } from '@testing-library/svelte';
import { getResizeObserverMock } from '$lib/__mocks__/resize-observer.mock';
import { lightroomIcon } from '$lib/icons/lightroom';
import { authManager } from '$lib/managers/auth-manager.svelte';
import { setSharedLink } from '$lib/utils';
import { renderWithTooltips } from '$tests/helpers';
import { assetFactory } from '@test-data/factories/asset-factory';
import { preferencesFactory } from '@test-data/factories/preferences-factory';
import { sharedLinkFactory } from '@test-data/factories/shared-link-factory';
import { userAdminFactory } from '@test-data/factories/user-factory';
import AssetViewerNavBar from './AssetViewerNavBar.svelte';

vi.mock(import('$lib/managers/feature-flags-manager.svelte'), function () {
  return {
    featureFlagsManager: {
      init: vi.fn(),
      loadFeatureFlags: vi.fn(),
      value: { smartSearch: true, trash: true },
    } as never,
  };
});

describe('AssetViewerNavBar component', () => {
  const additionalProps = {
    preAction: () => {},
    onAction: () => {},
    onPlaySlideshow: () => {},
    onClose: () => {},
    playOriginalVideo: false,
    setPlayOriginalVideo: () => Promise.resolve(),
  };

  beforeEach(() => {
    Element.prototype.animate = vi.fn().mockImplementation(function () {
      return {
        cancel: () => {},
      };
    });
    vi.stubGlobal('ResizeObserver', getResizeObserverMock());
  });

  afterEach(() => {
    document.querySelector('iframe[data-lightroom-launcher]')?.remove();
    authManager.reset();
    setSharedLink(undefined);
    vi.unstubAllGlobals();
    vi.restoreAllMocks();
  });

  afterAll(() => {
    vi.restoreAllMocks();
  });

  it('shows back button', () => {
    const preferences = preferencesFactory.build({ cast: { gCastEnabled: false } });
    authManager.setPreferences(preferences);

    const asset = assetFactory.build({ isTrashed: false });
    const { getByLabelText } = renderWithTooltips(AssetViewerNavBar, { asset, ...additionalProps });
    expect(getByLabelText('go_back')).toBeInTheDocument();
  });

  describe('Open in Lightroom', () => {
    const ownerId = 'lightroom-owner';
    const jpeg = assetFactory.build({
      ownerId,
      type: AssetTypeEnum.Image,
      originalFileName: 'photo.jpg',
      originalPath: '/photos/photo.jpg',
      isOffline: false,
    });
    const raw = assetFactory.build({
      ownerId,
      type: AssetTypeEnum.Image,
      originalFileName: 'photo.RAF',
      originalPath: '/photos/photo.RAF',
      isOffline: false,
    });
    const stack = { id: 'stack-id', primaryAssetId: jpeg.id, assets: [jpeg, raw] };

    beforeEach(() => {
      vi.stubGlobal('navigator', { userAgent: 'Mozilla/5.0 (Windows NT 10.0; Win64; x64)', maxTouchPoints: 0 });
      authManager.setUser(userAdminFactory.build({ id: ownerId }));
      authManager.setPreferences(preferencesFactory.build({ cast: { gCastEnabled: false } }));
      setSharedLink(undefined);
    });

    it('shows a desktop button that launches the RAW from the viewed JPEG stack', async () => {
      const setSource = vi.spyOn(HTMLIFrameElement.prototype, 'src', 'set').mockImplementation(() => {});
      const { getByRole } = renderWithTooltips(AssetViewerNavBar, { asset: jpeg, stack, ...additionalProps });
      const button = getByRole('button', { name: 'open_in_lightroom' });
      expect(button).toHaveAttribute('aria-label', 'open_in_lightroom');
      expect(button).not.toHaveTextContent('open_in_lightroom');
      expect(button.querySelector(':scope svg path')).toHaveAttribute('d', lightroomIcon);
      expect(
        button.compareDocumentPosition(getByRole('button', { name: 'download' })) & Node.DOCUMENT_POSITION_FOLLOWING,
      ).toBeTruthy();
      await fireEvent.click(button);
      expect(setSource).toHaveBeenCalledExactlyOnceWith(`immich-lightroom://open?asset=${raw.id}`);
    });

    it('falls back to the viewed original when there is no RAW', async () => {
      const setSource = vi.spyOn(HTMLIFrameElement.prototype, 'src', 'set').mockImplementation(() => {});
      const { getByRole } = renderWithTooltips(AssetViewerNavBar, { asset: jpeg, ...additionalProps });
      await fireEvent.click(getByRole('button', { name: 'open_in_lightroom' }));
      expect(setSource).toHaveBeenCalledExactlyOnceWith(`immich-lightroom://open?asset=${jpeg.id}`);
    });

    it.each([
      ['iPhone', 5],
      ['iPad', 5],
      ['Macintosh', 5],
      ['Linux; Android 15', 5],
    ])('hides the button on mobile (%s)', (userAgent, maxTouchPoints) => {
      vi.stubGlobal('navigator', { userAgent, maxTouchPoints });
      const { queryByRole } = renderWithTooltips(AssetViewerNavBar, { asset: jpeg, ...additionalProps });
      expect(queryByRole('button', { name: 'open_in_lightroom' })).not.toBeInTheDocument();
    });

    it('hides the button on shared links, even for the owner', () => {
      setSharedLink(sharedLinkFactory.build({ allowDownload: false }));
      const { queryByRole } = renderWithTooltips(AssetViewerNavBar, { asset: jpeg, ...additionalProps });
      expect(queryByRole('button', { name: 'open_in_lightroom' })).not.toBeInTheDocument();
    });

    it('hides the button when signed out', () => {
      authManager.reset();
      const { queryByRole } = renderWithTooltips(AssetViewerNavBar, { asset: jpeg, ...additionalProps });
      expect(queryByRole('button', { name: 'open_in_lightroom' })).not.toBeInTheDocument();
    });

    it.each([
      { type: AssetTypeEnum.Video },
      { isOffline: true },
      { isTrashed: true },
      { visibility: AssetVisibility.Locked },
      { ownerId: 'someone-else' },
    ])('hides the button for ineligible assets (%s)', (properties) => {
      const { queryByRole } = renderWithTooltips(AssetViewerNavBar, {
        asset: { ...jpeg, ...properties },
        ...additionalProps,
      });
      expect(queryByRole('button', { name: 'open_in_lightroom' })).not.toBeInTheDocument();
    });
  });

  describe('if the current user owns the asset', () => {
    it('shows delete button', () => {
      const ownerId = 'id-of-the-user';
      const user = userAdminFactory.build({ id: ownerId });
      const asset = assetFactory.build({ ownerId, isTrashed: false });
      authManager.setUser(user);

      const preferences = preferencesFactory.build({ cast: { gCastEnabled: false } });
      authManager.setPreferences(preferences);

      const { getByLabelText } = renderWithTooltips(AssetViewerNavBar, { asset, ...additionalProps });
      expect(getByLabelText('delete')).toBeInTheDocument();
    });
  });
});
