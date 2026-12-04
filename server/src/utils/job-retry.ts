import { JobName } from 'src/enum.js';

// These handlers re-fetch the asset/path on every attempt and write derived
// metadata/files idempotently. Do not opt unrelated jobs into retries.
export const isRetryableAssetProcessingJob = (name: JobName) =>
  name === JobName.AssetExtractMetadata ||
  name === JobName.AssetGenerateThumbnails ||
  name === JobName.SmartSearch ||
  name === JobName.AssetDetectFaces ||
  name === JobName.Ocr;

export const assetProcessingRetryOptions = {
  attempts: 6,
  backoff: { type: 'exponential', delay: 5000 },
  // An exhausted job must remain visible and manually retryable, not disappear.
  removeOnFail: false,
} as const;
