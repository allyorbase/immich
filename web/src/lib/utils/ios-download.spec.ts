import { canPreviewDownload, canShareFiles, fetchDownloadFile, isIOSBrowser } from './ios-download';

afterEach(() => vi.unstubAllGlobals());

describe('iOS downloads', () => {
  it.each([
    ['Mozilla/5.0 (iPhone; CPU iPhone OS 18_0 like Mac OS X)', 5, true],
    ['Mozilla/5.0 (iPad; CPU OS 18_0 like Mac OS X)', 5, true],
    ['Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15)', 5, true],
    ['Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15)', 0, false],
    ['Mozilla/5.0 (Linux; Android 15)', 5, false],
    ['Mozilla/5.0 (Windows NT 10.0)', 0, false],
  ])('detects %s with %i touch points', (userAgent, maxTouchPoints, expected) => {
    vi.stubGlobal('navigator', { userAgent, maxTouchPoints });
    expect(isIOSBrowser()).toBe(expected);
  });

  it('is safe during server rendering', () => {
    vi.stubGlobal('navigator', undefined);
    expect(isIOSBrowser()).toBe(false);
  });

  it('requires a secure context and file-sharing support', () => {
    const files = [new File(['original'], 'photo.jpg', { type: 'image/jpeg' })];
    const canShare = vi.fn().mockReturnValue(true);
    vi.stubGlobal('navigator', { share: vi.fn(), canShare });
    vi.stubGlobal('isSecureContext', false);
    expect(canShareFiles(files)).toBe(false);
    expect(canShare).not.toHaveBeenCalled();
    vi.stubGlobal('isSecureContext', true);
    expect(canShareFiles(files)).toBe(true);
    expect(canShare).toHaveBeenCalledWith({ files });
    expect(canShareFiles([])).toBe(false);
    canShare.mockReturnValue(false);
    expect(canShareFiles(files)).toBe(false);
    canShare.mockImplementation(() => {
      throw new TypeError('Unsupported');
    });
    expect(canShareFiles(files)).toBe(false);
    vi.stubGlobal('navigator', {});
    expect(canShareFiles(files)).toBe(false);
  });

  it('previews images, but does not pretend RAWs or archives are images', () => {
    expect(canPreviewDownload(new File([], 'photo.jpg', { type: 'image/jpeg' }))).toBe(true);
    expect(canPreviewDownload(new File([], 'photo.heic', { type: 'image/heic' }))).toBe(true);
    expect(canPreviewDownload(new File([], 'photo.raf', { type: 'image/x-fuji-raf' }))).toBe(false);
    expect(canPreviewDownload(new File([], 'photos.zip', { type: 'application/zip' }))).toBe(false);
  });

  it('preserves bytes, MIME type and the actual filename returned for edited RAWs', async () => {
    const fetch = vi.fn().mockResolvedValue(
      new Response('original bytes', {
        headers: { 'Content-Type': 'image/jpeg', 'Content-Disposition': "inline; filename*=UTF-8''edited%20photo.jpg" },
      }),
    );
    vi.stubGlobal('fetch', fetch);
    const signal = new AbortController().signal;
    const url = '/api/assets/test/original?key=shared-key&edited=true';
    const file = await fetchDownloadFile(url, 'original.raf', signal);
    expect(fetch).toHaveBeenCalledWith(url, { signal });
    expect(file.name).toBe('edited photo.jpg');
    expect(file.type).toBe('image/jpeg');
    expect(await file.text()).toBe('original bytes');
  });

  it.each([undefined, "inline; filename*=UTF-8''%invalid"])(
    'uses the original filename with missing or invalid headers (%s)',
    async (header) => {
      vi.stubGlobal(
        'fetch',
        vi.fn().mockResolvedValue(
          new Response('bytes', {
            headers: header ? { 'Content-Disposition': header } : {},
          }),
        ),
      );
      const file = await fetchDownloadFile('/original', 'photo.jpg', new AbortController().signal);
      expect(file.name).toBe('photo.jpg');
    },
  );

  it('reports HTTP errors instead of sharing an error document', async () => {
    vi.stubGlobal('fetch', vi.fn().mockResolvedValue(new Response('Denied', { status: 403 })));
    await expect(fetchDownloadFile('/original', 'photo.jpg', new AbortController().signal)).rejects.toThrow('403');
  });
});
