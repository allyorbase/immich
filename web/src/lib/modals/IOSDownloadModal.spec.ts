import { cleanup, fireEvent, render, screen, waitFor } from '@testing-library/svelte';
import { getAnimateMock } from '$lib/__mocks__/animate.mock';
import { getIntersectionObserverMock } from '$lib/__mocks__/intersection-observer.mock';
import { getVisualViewportMock } from '$lib/__mocks__/visual-viewport.mock';
import IOSDownloadModal from './IOSDownloadModal.svelte';

describe('IOSDownloadModal', () => {
  const file = new File(['original'], 'photo.jpg', { type: 'image/jpeg' });
  const onClose = vi.fn();
  const share = vi.fn();

  beforeEach(() => {
    vi.resetAllMocks();
    vi.stubGlobal('IntersectionObserver', getIntersectionObserverMock());
    vi.stubGlobal('visualViewport', getVisualViewportMock());
    Element.prototype.animate = getAnimateMock();
    vi.stubGlobal('isSecureContext', false);
    vi.stubGlobal('navigator', { share, canShare: () => true, userActivation: { isActive: false } });
    vi.spyOn(URL, 'createObjectURL').mockReturnValue('blob:download-test');
    vi.spyOn(URL, 'revokeObjectURL').mockImplementation(() => {});
  });

  afterEach(() => {
    cleanup();
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
  });

  it('shows a dismissible HTTP image preview without a navigating download link', async () => {
    const { unmount } = render(IOSDownloadModal, { loadFiles: () => Promise.resolve([file]), onClose });
    expect(await screen.findByRole('img', { name: 'photo.jpg' })).toHaveAttribute('src', 'blob:download-test');
    expect(screen.getByText('ios_download_hold_to_save')).toBeInTheDocument();
    expect(screen.getByText('ios_download_https')).toBeInTheDocument();
    expect(screen.queryByRole('link')).not.toBeInTheDocument();
    expect(screen.queryByRole('button', { name: 'ios_download_save_or_share' })).not.toBeInTheDocument();
    expect(share).not.toHaveBeenCalled();
    await fireEvent.click(screen.getByRole('button', { name: 'close' }));
    expect(onClose).toHaveBeenCalledOnce();
    unmount();
    expect(URL.revokeObjectURL).toHaveBeenCalledWith('blob:download-test');
  });

  it('waits for a fresh tap when the initiating gesture has expired', async () => {
    vi.stubGlobal('isSecureContext', true);
    render(IOSDownloadModal, { loadFiles: () => Promise.resolve([file]), onClose });
    const button = await screen.findByRole('button', { name: 'ios_download_save_or_share' });
    expect(share).not.toHaveBeenCalled();
    await fireEvent.click(button);
    expect(share).toHaveBeenCalledWith({ files: [file] });
    await waitFor(() => expect(onClose).toHaveBeenCalledOnce());
  });

  it('opens sharing automatically while the gesture is still active', async () => {
    vi.stubGlobal('isSecureContext', true);
    vi.stubGlobal('navigator', { share, canShare: () => true, userActivation: { isActive: true } });
    render(IOSDownloadModal, { loadFiles: () => Promise.resolve([file]), onClose });
    await waitFor(() => expect(share).toHaveBeenCalledWith({ files: [file] }));
  });

  it('does not navigate or show an error when native sharing is canceled', async () => {
    vi.stubGlobal('isSecureContext', true);
    share.mockRejectedValue(new DOMException('Canceled', 'AbortError'));
    render(IOSDownloadModal, { loadFiles: () => Promise.resolve([file]), onClose });
    await fireEvent.click(await screen.findByRole('button', { name: 'ios_download_save_or_share' }));
    await waitFor(() => expect(onClose).toHaveBeenCalledOnce());
    expect(screen.queryByRole('alert')).not.toBeInTheDocument();
    expect(screen.queryByRole('link')).not.toBeInTheDocument();
  });

  it('keeps the preview available after a share error', async () => {
    vi.stubGlobal('isSecureContext', true);
    share.mockRejectedValue(new DOMException('Activation expired', 'NotAllowedError'));
    render(IOSDownloadModal, { loadFiles: () => Promise.resolve([file]), onClose });
    await fireEvent.click(await screen.findByRole('button', { name: 'ios_download_save_or_share' }));
    expect(await screen.findByRole('alert')).toHaveTextContent('ios_download_share_failed');
    expect(screen.getByRole('img')).toBeInTheDocument();
    expect(onClose).not.toHaveBeenCalled();
  });

  it('aborts an in-progress download when closed', async () => {
    const loadFiles = vi.fn((_: AbortSignal) => new Promise<File[]>(() => {}));
    render(IOSDownloadModal, { loadFiles, onClose });
    await waitFor(() => expect(loadFiles).toHaveBeenCalledOnce());
    const [signal] = loadFiles.mock.calls[0];
    await fireEvent.click(screen.getByRole('button', { name: 'close' }));
    expect(signal.aborted).toBe(true);
    expect(onClose).toHaveBeenCalledOnce();
  });

  it('lets failed downloads be retried', async () => {
    const loadFiles = vi.fn().mockRejectedValueOnce(new Error('Offline')).mockResolvedValue([file]);
    render(IOSDownloadModal, { loadFiles, onClose });
    expect(await screen.findByRole('alert')).toHaveTextContent('download_failed');
    await fireEvent.click(screen.getByRole('button', { name: 'ios_download_retry' }));
    expect(await screen.findByRole('img')).toBeInTheDocument();
    expect(loadFiles).toHaveBeenCalledTimes(2);
  });

  it('explains unsupported originals without silently converting them', async () => {
    const raw = new File(['raw bytes'], 'photo.raf', { type: 'image/x-fuji-raf' });
    render(IOSDownloadModal, { loadFiles: () => Promise.resolve([raw]), onClose });
    expect(await screen.findByText('ios_download_unsupported')).toBeInTheDocument();
    expect(screen.queryByRole('img')).not.toBeInTheDocument();
    expect(screen.queryByRole('link')).not.toBeInTheDocument();
  });

  it('handles image types the current browser cannot decode', async () => {
    render(IOSDownloadModal, { loadFiles: () => Promise.resolve([file]), onClose });
    await fireEvent.error(await screen.findByRole('img'));
    expect(await screen.findByText('ios_download_unsupported')).toBeInTheDocument();
    expect(screen.queryByText('ios_download_hold_to_save')).not.toBeInTheDocument();
  });
});
