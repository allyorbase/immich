import { render } from 'vitest-browser-svelte';
import { page } from 'vitest/browser';
import IOSDownloadModal from './IOSDownloadModal.svelte';

describe('IOSDownloadModal', () => {
  const file = new File(
    [
      Uint8Array.fromBase64(
        'iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+jFd4AAAAASUVORK5CYII=',
      ),
    ],
    'photo.png',
    { type: 'image/png' },
  );
  const onClose = vi.fn();
  const share = vi.fn();

  beforeEach(() => {
    vi.resetAllMocks();
    vi.stubGlobal('isSecureContext', false);
    vi.stubGlobal('navigator', { share, canShare: () => true, userActivation: { isActive: false } });
    vi.spyOn(URL, 'createObjectURL');
    vi.spyOn(URL, 'revokeObjectURL');
  });

  afterEach(() => {
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
  });

  it('shows a dismissible HTTP image preview without a navigating download link', async () => {
    const { unmount } = await render(IOSDownloadModal, { loadFiles: () => Promise.resolve([file]), onClose });
    const image = page.getByRole('img', { name: 'photo.png' });
    await expect.element(image).toBeInTheDocument();
    const url = image.element().getAttribute('src');
    expect(url).toMatch(/^blob:/);
    await expect.element(page.getByText('ios_download_hold_to_save')).toBeInTheDocument();
    await expect.element(page.getByText('ios_download_https')).toBeInTheDocument();
    await expect.element(page.getByRole('link')).not.toBeInTheDocument();
    await expect.element(page.getByRole('button', { name: 'ios_download_save_or_share' })).not.toBeInTheDocument();
    expect(share).not.toHaveBeenCalled();
    (page.getByRole('button', { name: 'close' }).element() as HTMLButtonElement).click();
    expect(onClose).toHaveBeenCalledOnce();
    await unmount();
    expect(URL.revokeObjectURL).toHaveBeenCalledWith(url);
  });

  it('waits for a fresh tap when the initiating gesture has expired', async () => {
    vi.stubGlobal('isSecureContext', true);
    await render(IOSDownloadModal, { loadFiles: () => Promise.resolve([file]), onClose });
    const button = page.getByRole('button', { name: 'ios_download_save_or_share' });
    expect(share).not.toHaveBeenCalled();
    await button.click();
    expect(share).toHaveBeenCalledWith({ files: [file] });
    await vi.waitFor(() => expect(onClose).toHaveBeenCalledOnce());
  });

  it('opens sharing automatically while the gesture is still active', async () => {
    vi.stubGlobal('isSecureContext', true);
    vi.stubGlobal('navigator', { share, canShare: () => true, userActivation: { isActive: true } });
    await render(IOSDownloadModal, { loadFiles: () => Promise.resolve([file]), onClose });
    await vi.waitFor(() => expect(share).toHaveBeenCalledWith({ files: [file] }));
  });

  it('does not navigate or show an error when native sharing is canceled', async () => {
    vi.stubGlobal('isSecureContext', true);
    share.mockRejectedValue(new DOMException('Canceled', 'AbortError'));
    await render(IOSDownloadModal, { loadFiles: () => Promise.resolve([file]), onClose });
    await page.getByRole('button', { name: 'ios_download_save_or_share' }).click();
    await vi.waitFor(() => expect(onClose).toHaveBeenCalledOnce());
    await expect.element(page.getByRole('alert')).not.toBeInTheDocument();
    await expect.element(page.getByRole('link')).not.toBeInTheDocument();
  });

  it('keeps the preview available after a share error', async () => {
    vi.stubGlobal('isSecureContext', true);
    share.mockRejectedValue(new DOMException('Activation expired', 'NotAllowedError'));
    await render(IOSDownloadModal, { loadFiles: () => Promise.resolve([file]), onClose });
    await page.getByRole('button', { name: 'ios_download_save_or_share' }).click();
    await expect.element(page.getByRole('alert')).toHaveTextContent('ios_download_share_failed');
    await expect.element(page.getByRole('img')).toBeInTheDocument();
    expect(onClose).not.toHaveBeenCalled();
  });

  it('aborts an in-progress download when closed', async () => {
    const loadFiles = vi.fn((_: AbortSignal) => new Promise<File[]>(() => {}));
    await render(IOSDownloadModal, { loadFiles, onClose });
    await vi.waitFor(() => expect(loadFiles).toHaveBeenCalledOnce());
    const [signal] = loadFiles.mock.calls[0];
    await page.getByRole('button', { name: 'close' }).click();
    expect(signal.aborted).toBe(true);
    expect(onClose).toHaveBeenCalledOnce();
  });

  it('lets failed downloads be retried', async () => {
    const loadFiles = vi.fn().mockRejectedValueOnce(new Error('Offline')).mockResolvedValue([file]);
    await render(IOSDownloadModal, { loadFiles, onClose });
    await expect.element(page.getByRole('alert')).toHaveTextContent('download_failed');
    await page.getByRole('button', { name: 'ios_download_retry' }).click();
    await expect.element(page.getByRole('img')).toBeInTheDocument();
    expect(loadFiles).toHaveBeenCalledTimes(2);
  });

  it('explains unsupported originals without silently converting them', async () => {
    const raw = new File(['raw bytes'], 'photo.raf', { type: 'image/x-fuji-raf' });
    await render(IOSDownloadModal, { loadFiles: () => Promise.resolve([raw]), onClose });
    await expect.element(page.getByText('ios_download_unsupported')).toBeInTheDocument();
    await expect.element(page.getByRole('img')).not.toBeInTheDocument();
    await expect.element(page.getByRole('link')).not.toBeInTheDocument();
  });

  it('handles image types the current browser cannot decode', async () => {
    await render(IOSDownloadModal, { loadFiles: () => Promise.resolve([file]), onClose });
    const image = page.getByRole('img');
    await expect.element(image).toBeInTheDocument();
    image.element().dispatchEvent(new Event('error'));
    await expect.element(page.getByText('ios_download_unsupported')).toBeInTheDocument();
    await expect.element(page.getByText('ios_download_hold_to_save')).not.toBeInTheDocument();
  });
});
