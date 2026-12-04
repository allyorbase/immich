export const isIOSBrowser = () => {
  if (typeof navigator === 'undefined') {
    return false;
  }

  // iPadOS requests desktop sites with a Macintosh user agent by default.
  return (
    /iPad|iPhone|iPod/.test(navigator.userAgent) ||
    (/Macintosh/.test(navigator.userAgent) && navigator.maxTouchPoints > 1)
  );
};

export const canShareFiles = (files: File[]) => {
  try {
    return (
      globalThis.isSecureContext &&
      files.length > 0 &&
      typeof navigator.share === 'function' &&
      typeof navigator.canShare === 'function' &&
      navigator.canShare({ files })
    );
  } catch {
    return false;
  }
};

export const shareFiles = (files: File[]) => {
  const shareNavigator: { share?: (data: { files: File[] }) => Promise<void> } = navigator;
  if (!shareNavigator.share) {
    throw new TypeError('Native file sharing is unavailable');
  }
  return shareNavigator.share({ files });
};

export const canPreviewDownload = (file: File) =>
  /^image\/(jpeg|png|gif|webp|avif|heic|heif|bmp|tiff)$/.test(file.type);

/** Fetch the original bytes, including any existing edits selected by the URL. */
export const fetchDownloadFile = async (url: string, fallbackFilename: string, signal: AbortSignal) => {
  const response = await fetch(url, { signal });
  if (!response.ok) {
    throw new Error(`Download failed (${response.status})`);
  }

  const blob = await response.blob();
  let filename = fallbackFilename;
  // Immich sends the actual filename here: an edited RAF may return a JPEG.
  const encodedFilename = response.headers.get('Content-Disposition')?.match(/filename\*=UTF-8''([^;]+)/i)?.[1];
  if (encodedFilename) {
    try {
      filename = decodeURIComponent(encodedFilename);
    } catch {
      // A malformed filename header must not prevent saving the file.
    }
  }

  return new File([blob], filename, { type: blob.type });
};
