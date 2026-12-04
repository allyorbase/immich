import { isIOSBrowser } from '#lib/utils/ios-download.ts';
import { AssetTypeEnum, AssetVisibility, type AssetResponseDto, type StackResponseDto } from '@immich/sdk';

// Camera RAW formats supported by the server's mime-types.ts (PSD is not a camera RAW).
const rawExtension =
  /\.(3fr|ari|arw|cap|cin|cr2|cr3|crw|dcr|dng|erf|fff|iiq|k25|kdc|mrw|nef|nrw|orf|ori|pef|raf|raw|rw2|rwl|sr2|srf|srw|x3f)$/i;
const isRaw = (asset: AssetResponseDto) =>
  asset.type === AssetTypeEnum.Image &&
  (rawExtension.test(asset.originalFileName) || rawExtension.test(asset.originalPath));

export const getLightroomAsset = (asset: AssetResponseDto, stack?: StackResponseDto | null) => {
  if (isRaw(asset)) {
    return asset;
  }

  const matchingStack =
    stack?.assets.some(({ id }) => id === asset.id) && (!asset.stack || asset.stack.id === stack.id);
  if (asset.stack && !matchingStack) {
    // Do not mistake a stack still loading (or left over from the previous
    // photo) for a stack without RAWs. Keep the eventual launch synchronous.
    return 'lightroom_stack_loading' as const;
  }

  const raws = stack && matchingStack ? stack.assets.filter((candidate) => isRaw(candidate)) : [];
  if (raws.length > 1) {
    return 'lightroom_multiple_raws' as const;
  }
  const raw = raws[0];
  if (raw && (raw.isOffline || raw.isTrashed || raw.visibility === AssetVisibility.Locked)) {
    return 'lightroom_raw_unavailable' as const;
  }
  return raw ?? asset;
};

export const isLightroomDesktop = () =>
  typeof navigator !== 'undefined' && !isIOSBrowser() && !/Android|Mobile/i.test(navigator.userAgent);

/** The local helper accepts only an asset UUID, never credentials or a file path. */
export const getLightroomUrl = (assetId: string) => {
  if (!/^[\da-f]{8}-[\da-f]{4}-[\da-f]{4}-[\da-f]{4}-[\da-f]{12}$/i.test(assetId)) {
    throw new TypeError('Lightroom requires an Immich asset UUID');
  }

  return `immich-lightroom://open?asset=${encodeURIComponent(assetId)}`;
};

export const openInLightroom = (assetId: string) => {
  const url = getLightroomUrl(assetId);
  let frame = document.querySelector<HTMLIFrameElement>('iframe[data-lightroom-launcher]');
  if (!frame) {
    frame = document.createElement('iframe');
    frame.dataset.lightroomLauncher = '';
    frame.title = 'Lightroom protocol launcher';
    frame.hidden = true;
    frame.tabIndex = -1;
    frame.setAttribute('aria-hidden', 'true');
    document.body.append(frame);
  }

  // Keep the launch in a child browsing context, never the Immich page or a
  // new tab. Assign synchronously while the user's click is still active.
  // Retain one reusable frame: removing it on a timer can cancel a pending
  // browser permission prompt. The helper provides no completion callback.
  frame.src = url;
};
