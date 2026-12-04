import {
  BadRequestException,
  ConflictException,
  HttpException,
  HttpStatus,
  Injectable,
  ServiceUnavailableException,
} from '@nestjs/common';
import { isUndefined, omitBy } from 'lodash-es';
import { DateTime, Duration } from 'luxon';
import { ASSET_VISIBILITY_DEPENDENT_PATHS } from 'src/constants.js';
import type { AssetFile } from 'src/database.js';
import { OnJob } from 'src/decorators.js';
import { AssetResponseDto, SanitizedAssetResponseDto, mapAsset } from 'src/dtos/asset-response.dto.js';
import {
  AssetBulkDeleteDto,
  AssetBulkUpdateDto,
  AssetCopyDto,
  AssetJobName,
  AssetJobsDto,
  AssetMetadataBulkDeleteDto,
  AssetMetadataBulkResponseDto,
  AssetMetadataBulkUpsertDto,
  AssetMetadataResponseDto,
  AssetMetadataUpsertDto,
  AssetStatsDto,
  UpdateAssetDto,
  mapStats,
} from 'src/dtos/asset.dto.js';
import type { AuthDto } from 'src/dtos/auth.dto.js';
import {
  AssetEditAction,
  AssetEditsCreateDto,
  AssetEditsResponseDto,
  FujiDevelopParametersSchema,
  type AssetEditActionItem,
  type PersistedAssetEditActionItem,
} from 'src/dtos/editing.dto.js';
import { AssetOcrResponseDto } from 'src/dtos/ocr.dto.js';
import {
  AssetFileType,
  AssetStatus,
  AssetType,
  AssetVisibility,
  ImageFormat,
  JobName,
  JobStatus,
  Permission,
  QueueName,
} from 'src/enum.js';
import { FujiPreviewQueueFullError, FujiRenderSupersededError } from 'src/repositories/media.repository.js';
import { Resource } from 'src/resource-paths.js';
import { BaseService } from 'src/services/base.service.js';
import type { JobItem, JobOf } from 'src/types.js';
import { requireElevatedPermission } from 'src/utils/access.js';
import {
  getAssetFiles,
  getDimensions,
  isPanorama,
  onAfterUnlink,
  onBeforeLink,
  onBeforeUnlink,
} from 'src/utils/asset.util.js';
import { updateLockedColumns } from 'src/utils/database.js';
import { extractTimeZone } from 'src/utils/date.js';
import { getAssetEditRevision, getSpatialAssetEdits } from 'src/utils/editor.js';
import { mimeTypes } from 'src/utils/mime-types.js';
import { batched, findOrFail } from 'src/utils/misc.js';
import { transformOcrBoundingBox } from 'src/utils/transform.js';

const requireFujiRenderer = () => {
  if (process.env.IMMICH_FUJI_RENDERER_ENABLED !== 'true' || !process.env.IMMICH_FUJI_RENDERER_URL?.trim()) {
    throw new ServiceUnavailableException('Fuji RAW renderer is not enabled');
  }
};

const FUJI_PREVIEW_RENDER_SCALE = 3 / 16;

const roundTiesToEven = (value: number) => {
  const lower = Math.floor(value);
  const fraction = value - lower;
  if (fraction < 0.5) {
    return lower;
  }
  if (fraction > 0.5) {
    return lower + 1;
  }
  return lower % 2 === 0 ? lower : lower + 1;
};

const isSupportedFujiRaw = (asset: { originalFileName: string; make?: string | null; model?: string | null }) => {
  const cameraModel = asset.model?.trim().toUpperCase();
  return (
    mimeTypes.isRaw(asset.originalFileName) &&
    asset.originalFileName.toLowerCase().endsWith('.raf') &&
    asset.make?.trim().toUpperCase() === 'FUJIFILM' &&
    (cameraModel === 'X-T5' || cameraModel === 'X100VI')
  );
};

const canonicalJson = (value: unknown): string => {
  if (value === null || typeof value !== 'object') {
    const encoded = JSON.stringify(value);
    if (encoded === undefined) {
      throw new Error('Fuji preview recipe contains a non-serializable value');
    }
    return encoded;
  }
  if (Array.isArray(value)) {
    return `[${value.map((item) => canonicalJson(item)).join(',')}]`;
  }
  const record = value as Record<string, unknown>;
  return `{${Object.keys(record)
    .sort()
    .map((key) => `${JSON.stringify(key)}:${canonicalJson(record[key])}`)
    .join(',')}}`;
};

const checksumToHex = (checksum: Buffer | string): string => {
  const value = (Buffer.isBuffer(checksum) ? checksum.toString('hex') : checksum.replace(/^\\x/, '')).toLowerCase();
  if (!/^(?:[0-9a-f]{40}|[0-9a-f]{64})$/.test(value)) {
    throw new Error('Fuji RAW source has an invalid checksum');
  }
  return value;
};

@Injectable()
export class AssetService extends BaseService {
  async getStatistics(auth: AuthDto, dto: AssetStatsDto) {
    if (dto.visibility === AssetVisibility.Locked) {
      requireElevatedPermission(auth);
    }

    const stats = await this.assetRepository.getStatistics(auth.user.id, dto);
    return mapStats(stats);
  }

  async get(auth: AuthDto, id: string): Promise<AssetResponseDto | SanitizedAssetResponseDto> {
    await this.requireAccess({ auth, permission: Permission.AssetRead, ids: [id] });

    const asset = await this.assetRepository.getById(id, {
      exifInfo: true,
      owner: true,
      faces: { person: true, viewingUserId: auth.user.id },
      stack: { assets: true },
      edits: true,
      tags: true,
    });

    if (!asset) {
      throw new BadRequestException('Asset not found');
    }

    return mapAsset(asset, { withStack: true, auth });
  }

  async update(auth: AuthDto, id: string, dto: UpdateAssetDto): Promise<AssetResponseDto> {
    await this.requireAccess({ auth, permission: Permission.AssetUpdate, ids: [id] });

    const { description, dateTimeOriginal, latitude, longitude, rating, ...rest } = dto;
    const repos = { asset: this.assetRepository, event: this.eventRepository };

    let previousMotion: { id: string } | null = null;
    if (rest.livePhotoVideoId) {
      await this.requireAccess({ auth, permission: Permission.AssetUpdate, ids: [rest.livePhotoVideoId] });
      await onBeforeLink(repos, { userId: auth.user.id, livePhotoVideoId: rest.livePhotoVideoId });
    } else if (rest.livePhotoVideoId === null) {
      const asset = await this.findOrFail(id);
      if (asset.livePhotoVideoId) {
        previousMotion = await onBeforeUnlink(repos, { livePhotoVideoId: asset.livePhotoVideoId });
      }
    }

    const wroteMetadata = await this.updateExif({ id, description, dateTimeOriginal, latitude, longitude, rating });

    const asset = await this.assetRepository.update({ id, ...rest });

    if (previousMotion && asset) {
      await onAfterUnlink(repos, {
        userId: auth.user.id,
        livePhotoVideoId: previousMotion.id,
        visibility: asset.visibility,
      });
    }

    if (!asset) {
      throw new BadRequestException('Asset not found');
    }

    if (Object.values(dto).some((value) => value !== undefined)) {
      const { isFavorite, visibility, livePhotoVideoId } = rest;
      const changesVisibility = visibility !== undefined || livePhotoVideoId !== undefined;
      this.resourceRepository.send({
        userIds: [auth.user.id],
        changed: [
          Resource.asset({ id }),
          (isFavorite !== undefined || changesVisibility) && Resource.assetStatistics(),
          ...(changesVisibility ? ASSET_VISIBILITY_DEPENDENT_PATHS : []),
          (isFavorite !== undefined || latitude !== undefined || longitude !== undefined) && Resource.mapMarkers(),
        ],
      });
    }

    if (!wroteMetadata) {
      this.websocketRepository.clientSend('on_asset_update', auth.user.id, mapAsset(asset, { auth }));
    }

    return this.get(auth, id) as Promise<AssetResponseDto>;
  }

  async updateAll(auth: AuthDto, dto: AssetBulkUpdateDto): Promise<void> {
    const {
      ids,
      isFavorite,
      visibility,
      dateTimeOriginal,
      latitude,
      longitude,
      rating,
      description,
      duplicateId,
      dateTimeRelative,
      timeZone,
    } = dto;
    await this.requireAccess({ auth, permission: Permission.AssetUpdate, ids });

    const assetDto = omitBy({ isFavorite, visibility, duplicateId }, isUndefined);
    const exifDto = omitBy(
      {
        latitude,
        longitude,
        rating,
        description,
        dateTimeOriginal,
      },
      isUndefined,
    );

    let shouldWriteSidecar = false;
    if (Object.keys(exifDto).length > 0) {
      await this.assetRepository.updateAllExif(ids, exifDto);
      shouldWriteSidecar = true;
    }

    const extractedTimeZone = extractTimeZone(dateTimeOriginal);

    if (
      (dateTimeRelative !== undefined && dateTimeRelative !== 0) ||
      timeZone !== undefined ||
      extractedTimeZone?.type === 'fixed'
    ) {
      await this.assetRepository.updateDateTimeOriginal(ids, dateTimeRelative, timeZone ?? extractedTimeZone?.name);
      shouldWriteSidecar = true;
    }

    if (Object.keys(assetDto).length > 0) {
      await this.assetRepository.updateAll(ids, assetDto);
    }

    if (visibility === AssetVisibility.Locked) {
      await this.albumRepository.removeAssetsFromAll(ids);
    }

    if (shouldWriteSidecar || Object.keys(assetDto).length > 0) {
      this.resourceRepository.send({
        userIds: [auth.user.id],
        changed: [
          Resource.assets(),
          ...(visibility === undefined ? [] : ASSET_VISIBILITY_DEPENDENT_PATHS),
          (isFavorite !== undefined || latitude !== undefined || longitude !== undefined) && Resource.mapMarkers(),
          duplicateId !== undefined && Resource.duplicates(),
        ],
      });
    }

    if (shouldWriteSidecar) {
      await this.jobRepository.queueAll(ids.map((id) => ({ name: JobName.SidecarWrite, data: { id } })));
    } else {
      const assets = await this.assetRepository.getByIds(ids);
      for (const asset of assets) {
        this.websocketRepository.clientSend('on_asset_update', auth.user.id, mapAsset(asset, { auth }));
      }
    }
  }

  async copy(
    auth: AuthDto,
    {
      sourceId,
      targetId,
      albums = true,
      sidecar = true,
      sharedLinks = true,
      stack = true,
      favorite = true,
    }: AssetCopyDto,
  ) {
    await this.requireAccess({ auth, permission: Permission.AssetCopy, ids: [sourceId, targetId] });
    const sourceAsset = await this.assetRepository.getForCopy(sourceId);
    const targetAsset = await this.assetRepository.getForCopy(targetId);

    if (!sourceAsset || !targetAsset) {
      throw new BadRequestException('Both assets must exist');
    }

    if (sourceId === targetId) {
      throw new BadRequestException('Source and target id must be distinct');
    }

    if (albums) {
      await this.albumRepository.copyAlbums({ sourceAssetId: sourceId, targetAssetId: targetId });
    }

    if (sharedLinks) {
      await this.sharedLinkAssetRepository.copySharedLinks({ sourceAssetId: sourceId, targetAssetId: targetId });
    }

    if (stack) {
      await this.copyStack({ sourceAsset, targetAsset });
    }

    if (favorite) {
      await this.assetRepository.update({ id: targetId, isFavorite: sourceAsset.isFavorite });
    }

    if (sidecar) {
      await this.copySidecar({ sourceAsset, targetAsset });
    }

    this.resourceRepository.send({
      userIds: [auth.user.id],
      changed: [
        Resource.asset({ id: targetId }),
        albums && Resource.albums(),
        sharedLinks && Resource.sharedLinks(),
        stack && !!sourceAsset.stackId && Resource.stacks(),
        favorite && Resource.assetStatistics(),
      ],
    });
  }

  private async copyStack({
    sourceAsset,
    targetAsset,
  }: {
    sourceAsset: { id: string; stackId: string | null };
    targetAsset: { id: string; stackId: string | null };
  }) {
    if (!sourceAsset.stackId) {
      return;
    }

    if (targetAsset.stackId) {
      await this.stackRepository.merge({ sourceId: sourceAsset.stackId, targetId: targetAsset.stackId });
      await this.stackRepository.delete(sourceAsset.stackId);
    } else {
      await this.assetRepository.update({ id: targetAsset.id, stackId: sourceAsset.stackId });
    }
  }

  private async copySidecar({
    sourceAsset,
    targetAsset,
  }: {
    sourceAsset: { files: AssetFile[] };
    targetAsset: { id: string; files: AssetFile[]; originalPath: string };
  }) {
    const { sidecarFile: sourceFile } = getAssetFiles(sourceAsset.files);
    if (!sourceFile?.path) {
      return;
    }

    const { sidecarFile: targetFile } = getAssetFiles(targetAsset.files ?? []);
    if (targetFile?.path) {
      await this.storageRepository.unlink(targetFile.path);
    }

    await this.storageRepository.copyFile(sourceFile.path, `${targetAsset.originalPath}.xmp`);
    await this.assetRepository.upsertFile({
      assetId: targetAsset.id,
      path: `${targetAsset.originalPath}.xmp`,
      type: AssetFileType.Sidecar,
    });
    await this.jobRepository.queue({ name: JobName.AssetExtractMetadata, data: { id: targetAsset.id } });
  }

  @OnJob({ name: JobName.AssetDeleteCheck, queue: QueueName.BackgroundTask })
  async handleAssetDeletionCheck(): Promise<JobStatus> {
    const config = await this.getConfig({ withCache: false });
    const trashedDays = config.trash.enabled ? config.trash.days : 0;
    const trashedBefore = DateTime.now()
      .minus(Duration.fromObject({ days: trashedDays }))
      .toJSDate();

    let count = 0;
    for await (const assets of batched(this.assetJobRepository.streamForDeletedJob(trashedBefore))) {
      await this.jobRepository.queueAll(
        assets.map(({ id }) => ({ name: JobName.AssetDelete, data: { id, deleteOnDisk: true } })),
      );
      count += assets.length;
    }
    if (count > 0) {
      this.logger.log(`Automatically queued ${count} expired trash asset(s) for deletion`);
    }

    return JobStatus.Success;
  }

  @OnJob({ name: JobName.AssetDelete, queue: QueueName.BackgroundTask })
  async handleAssetDeletion(job: JobOf<JobName.AssetDelete>): Promise<JobStatus> {
    const { id, deleteOnDisk: isDeleteOnDiskRequest } = job;

    const asset = await this.assetJobRepository.getForAssetDeletion(id);

    if (!asset) {
      return JobStatus.Failed;
    }

    // isOffline is an alias for excluded library assets
    const deleteOnDisk = isDeleteOnDiskRequest && !asset.isOffline;

    if (asset.stack) {
      // asset.stack.assets only includes timeline visible assets and excludes the primary asset
      const remainingStackAssetIds = asset.stack.assets.map((a) => a.id).filter((assetId) => assetId !== id);

      // the primary survives unless it is the asset being deleted
      let remainingCount = remainingStackAssetIds.length;
      if (asset.stack.primaryAssetId !== id) {
        remainingCount++;
      }

      if (remainingCount < 2) {
        // 0 or 1 asset would remain: dissolve the stack so it does not linger as a single-asset stack
        await this.stackRepository.delete(asset.stack.id);
      } else if (asset.stack.primaryAssetId === id) {
        // the primary is being deleted but others remain: promote a new primary
        await this.stackRepository.update(asset.stack.id, {
          id: asset.stack.id,
          primaryAssetId: remainingStackAssetIds[0],
        });
      }
    }

    await this.assetRepository.remove(asset);
    if (!asset.libraryId) {
      await this.userRepository.updateUsage(asset.ownerId, -(asset.exifInfo?.fileSizeInByte || 0));
    }

    await this.eventRepository.emit('AssetDelete', { assetId: id, userId: asset.ownerId });

    // delete the motion if it is not used by another asset
    if (asset.livePhotoVideoId) {
      const count = await this.assetRepository.getLivePhotoCount(asset.livePhotoVideoId);
      if (count === 0) {
        await this.jobRepository.queue({
          name: JobName.AssetDelete,
          data: { id: asset.livePhotoVideoId, deleteOnDisk },
        });
      }
    }

    const assetFiles = getAssetFiles(asset.files ?? []);
    const files = [
      assetFiles.thumbnailFile?.path,
      assetFiles.previewFile?.path,
      assetFiles.fullsizeFile?.path,
      assetFiles.editedFullsizeFile?.path,
      assetFiles.editedPreviewFile?.path,
      assetFiles.editedThumbnailFile?.path,
      assetFiles.encodedVideoFile?.path,
    ];

    if (deleteOnDisk) {
      files.push(assetFiles.sidecarFile?.path, asset.originalPath);
    }

    await this.jobRepository.queue({ name: JobName.FileDelete, data: { files: files.filter(Boolean) } });

    return JobStatus.Success;
  }

  async deleteAll(auth: AuthDto, dto: AssetBulkDeleteDto): Promise<void> {
    const { ids, force } = dto;

    await this.requireAccess({ auth, permission: Permission.AssetDelete, ids });
    await this.assetRepository.updateAll(ids, {
      deletedAt: new Date(),
      status: force ? AssetStatus.Deleted : AssetStatus.Trashed,
    });
    this.resourceRepository.send({
      userIds: [auth.user.id],
      changed: [Resource.assets(), ...ASSET_VISIBILITY_DEPENDENT_PATHS],
    });
    await this.eventRepository.emit(force ? 'AssetDeleteAll' : 'AssetTrashAll', {
      assetIds: ids,
      userId: auth.user.id,
    });
  }

  async getMetadata(auth: AuthDto, id: string): Promise<AssetMetadataResponseDto[]> {
    await this.requireAccess({ auth, permission: Permission.AssetRead, ids: [id] });
    return this.assetRepository.getMetadata(id);
  }

  async getOcr(auth: AuthDto, id: string): Promise<AssetOcrResponseDto[]> {
    await this.requireAccess({ auth, permission: Permission.AssetRead, ids: [id] });
    const ocr = await this.ocrRepository.getByAssetId(id);
    const asset = await this.assetRepository.getForOcr(id);

    if (!asset) {
      throw new BadRequestException('Asset not found');
    }

    const dimensions = getDimensions({
      exifImageHeight: asset.exifImageHeight,
      exifImageWidth: asset.exifImageWidth,
      orientation: asset.orientation,
    });

    return ocr.map((item) => transformOcrBoundingBox(item, asset.edits, dimensions));
  }

  async upsertBulkMetadata(auth: AuthDto, dto: AssetMetadataBulkUpsertDto): Promise<AssetMetadataBulkResponseDto[]> {
    await this.requireAccess({ auth, permission: Permission.AssetUpdate, ids: dto.items.map((item) => item.assetId) });

    const uniqueKeys = new Set<string>();
    for (const item of dto.items) {
      const key = `(${item.assetId}, ${item.key})`;
      if (uniqueKeys.has(key)) {
        throw new BadRequestException(`Duplicate items are not allowed: "${key}"`);
      }

      uniqueKeys.add(key);
    }

    return this.assetRepository.upsertBulkMetadata(dto.items);
  }

  async upsertMetadata(auth: AuthDto, id: string, dto: AssetMetadataUpsertDto): Promise<AssetMetadataResponseDto[]> {
    await this.requireAccess({ auth, permission: Permission.AssetUpdate, ids: [id] });

    const uniqueKeys = new Set<string>();
    for (const { key } of dto.items) {
      if (uniqueKeys.has(key)) {
        throw new BadRequestException(`Duplicate items are not allowed: "${key}"`);
      }

      uniqueKeys.add(key);
    }

    return this.assetRepository.upsertMetadata(id, dto.items);
  }

  async getMetadataByKey(auth: AuthDto, id: string, key: string): Promise<AssetMetadataResponseDto> {
    await this.requireAccess({ auth, permission: Permission.AssetRead, ids: [id] });

    const item = await this.assetRepository.getMetadataByKey(id, key);
    if (!item) {
      throw new BadRequestException(`Metadata with key "${key}" not found for asset with id "${id}"`);
    }
    return item;
  }

  async deleteMetadataByKey(auth: AuthDto, id: string, key: string): Promise<void> {
    await this.requireAccess({ auth, permission: Permission.AssetUpdate, ids: [id] });
    await this.assetRepository.deleteMetadataByKey(id, key);
    this.resourceRepository.send({ userIds: [auth.user.id], changed: [Resource.asset({ id })] });
  }

  async deleteBulkMetadata(auth: AuthDto, dto: AssetMetadataBulkDeleteDto) {
    await this.requireAccess({ auth, permission: Permission.AssetUpdate, ids: dto.items.map((item) => item.assetId) });
    await this.assetRepository.deleteBulkMetadata(dto.items);
    this.resourceRepository.send({ userIds: [auth.user.id], changed: [Resource.assets()] });
  }

  async run(auth: AuthDto, dto: AssetJobsDto) {
    await this.requireAccess({ auth, permission: Permission.AssetUpdate, ids: dto.assetIds });

    const jobs: JobItem[] = [];

    for (const id of dto.assetIds) {
      switch (dto.name) {
        case AssetJobName.REFRESH_FACES: {
          jobs.push({ name: JobName.AssetDetectFaces, data: { id } });
          break;
        }

        case AssetJobName.REFRESH_METADATA: {
          jobs.push({ name: JobName.AssetExtractMetadata, data: { id } });
          break;
        }

        case AssetJobName.REGENERATE_THUMBNAIL: {
          jobs.push({ name: JobName.AssetGenerateThumbnails, data: { id } });
          break;
        }

        case AssetJobName.TRANSCODE_VIDEO: {
          jobs.push({ name: JobName.AssetEncodeVideo, data: { id } });
          break;
        }
      }
    }

    await this.jobRepository.queueAll(jobs);
  }

  private findOrFail(id: string) {
    return findOrFail(() => this.assetRepository.getById(id), 'Asset');
  }

  private async updateExif(dto: {
    id: string;
    description?: string;
    dateTimeOriginal?: string;
    latitude?: number;
    longitude?: number;
    rating?: number | null;
  }) {
    const { id, description, dateTimeOriginal, latitude, longitude, rating } = dto;
    const writes = omitBy(
      {
        description,
        dateTimeOriginal,
        timeZone: extractTimeZone(dateTimeOriginal)?.name,
        latitude,
        longitude,
        rating,
      },
      isUndefined,
    );

    if (Object.keys(writes).length === 0) {
      return false;
    }

    await this.assetRepository.upsertExif({
      exif: updateLockedColumns({
        assetId: id,
        ...writes,
      }),
      lockedPropertiesBehavior: 'append',
    });
    await this.jobRepository.queue({ name: JobName.SidecarWrite, data: { id } });
    return true;
  }

  async getAssetEdits(auth: AuthDto, id: string): Promise<AssetEditsResponseDto> {
    await this.requireAccess({ auth, permission: Permission.AssetRead, ids: [id] });

    // The sidebar may be opened on the RAF, the generated JPEG, or the
    // camera-authored JPEG in their stack. Return the exact published Fuji
    // edit target when one exists, without exposing a pending recipe whose
    // pixels have not committed yet.
    const directFujiEdit =
      (await this.assetRepository.getFujiEditByEditAssetId(id)) ??
      (await this.assetRepository.getFujiEditBySourceAssetId(id));
    let fujiEdit = directFujiEdit;
    if (!fujiEdit) {
      const current = await this.assetRepository.getById(id, { stack: { assets: true } });
      const candidateIds = new Set<string>();
      if (current?.stack) {
        candidateIds.add(current.stack.primaryAssetId);
        for (const asset of current.stack.assets ?? []) {
          candidateIds.add(asset.id);
        }
      }
      const candidateMatches = await Promise.all(
        [...candidateIds].map((assetId) => this.assetRepository.getFujiEditBySourceAssetId(assetId)),
      );
      const matches = candidateMatches.filter((match): match is NonNullable<typeof match> => match !== undefined);
      if (matches.length === 1) {
        fujiEdit = matches[0];
      }
    }

    const editAssetId = fujiEdit?.editAssetId ?? id;
    const edits = await this.assetEditRepository.getAll(editAssetId);

    return {
      assetId: editAssetId,
      edits,
    };
  }

  /**
  Resolve the immutable RAF behind either the RAF itself, its generated edit
  JPEG, or another member of the same stack. Ambiguous multi-RAW stacks are
  rejected instead of silently editing the wrong photograph.
  */
  private async resolveFujiSource(id: string) {
    const linkedEdit = await this.assetRepository.getFujiEditByEditAssetId(id);
    if (linkedEdit) {
      const source = await this.assetRepository.getForEdit(linkedEdit.sourceAssetId);
      if (!source) {
        throw new BadRequestException('Fuji RAW source was not found');
      }
      return { id: linkedEdit.sourceAssetId, asset: source };
    }

    const current = await this.assetRepository.getById(id, { stack: { assets: true } });
    if (!current) {
      throw new BadRequestException('Asset not found');
    }

    const candidateIds = new Set<string>([id]);
    if (current.stack) {
      candidateIds.add(current.stack.primaryAssetId);
      for (const asset of current.stack.assets ?? []) {
        candidateIds.add(asset.id);
      }
    }

    const candidateAssets = await Promise.all(
      [...candidateIds].map(async (candidateId) => {
        const asset = await this.assetRepository.getForEdit(candidateId);
        return asset ? { id: candidateId, asset } : null;
      }),
    );
    const candidates = candidateAssets.filter(
      (candidate): candidate is NonNullable<typeof candidate> => candidate !== null,
    );

    const currentCandidate = candidates.find((candidate) => candidate.id === id);
    if (currentCandidate && isSupportedFujiRaw(currentCandidate.asset)) {
      return currentCandidate;
    }

    const rawCandidates = candidates.filter((candidate) => isSupportedFujiRaw(candidate.asset));
    if (rawCandidates.length === 0) {
      throw new BadRequestException('This asset is not stacked with a supported Fujifilm RAW file');
    }
    if (rawCandidates.length > 1) {
      throw new BadRequestException('This stack contains multiple supported Fujifilm RAW files');
    }
    return rawCandidates[0];
  }

  private async editFujiAsset(
    auth: AuthDto,
    requestedAssetId: string,
    edits: AssetEditActionItem[],
  ): Promise<AssetEditsResponseDto> {
    const source = await this.getValidatedFujiSource(auth, requestedAssetId, edits);

    const pendingEdits: PersistedAssetEditActionItem[] = edits.map((edit) => ({
      id: this.cryptoRepository.randomUUID(),
      ...edit,
    })) as PersistedAssetEditActionItem[];
    const revision = getAssetEditRevision(pendingEdits);
    const request = await this.assetRepository.requestFujiEdit({
      sourceAssetId: source.id,
      proposedEditAssetId: this.cryptoRepository.randomUUID(),
      pendingEdits,
      requestedRevision: revision,
    });

    await this.jobRepository.queue({
      name: JobName.AssetEditThumbnailGeneration,
      data: {
        id: request.editAssetId,
        fujiSourceId: source.id,
        revision,
        cleanupFuji: true,
      },
    });

    return { assetId: request.editAssetId, edits: pendingEdits };
  }

  private async getValidatedFujiSource(auth: AuthDto, requestedAssetId: string, edits: AssetEditActionItem[]) {
    requireFujiRenderer();

    const source = await this.resolveFujiSource(requestedAssetId);
    await this.requireAccess({ auth, permission: Permission.AssetEditCreate, ids: [source.id] });

    const asset = source.asset;
    if (!isSupportedFujiRaw(asset)) {
      throw new BadRequestException('Fuji development is only supported for Fujifilm X-T5 and X100VI RAF files');
    }
    if (asset.type !== AssetType.Image) {
      throw new BadRequestException('Only images can be edited');
    }
    if (asset.livePhotoVideoId) {
      throw new BadRequestException('Editing live photos is not supported');
    }
    if (isPanorama(asset)) {
      throw new BadRequestException('Editing panorama images is not supported');
    }
    if (asset.isOffline) {
      throw new BadRequestException('Offline assets cannot be developed');
    }

    const crop = edits.find((edit) => edit.action === AssetEditAction.Crop);
    if (crop) {
      if (edits[0].action !== AssetEditAction.Crop) {
        throw new BadRequestException('Crop action must be the first edit action');
      }
      const { width: assetWidth, height: assetHeight } = getDimensions(asset);
      if (!assetWidth || !assetHeight) {
        throw new BadRequestException('Asset dimensions are not available for editing');
      }
      const { x, y, width, height } = crop.parameters;
      if (x + width > assetWidth || y + height > assetHeight) {
        throw new BadRequestException('Crop parameters are out of bounds');
      }
    }

    return source;
  }

  async prepareFujiAsset(auth: AuthDto, id: string, cancellation?: AbortSignal) {
    await this.requireAccess({ auth, permission: Permission.AssetEditCreate, ids: [id] });

    const source = await this.getValidatedFujiSource(auth, id, []);
    const { width, height } = getDimensions(source.asset);
    const fullLongEdge = Math.max(width, height);
    if (fullLongEdge <= 0) {
      throw new BadRequestException('Asset dimensions are not available for preview preparation');
    }
    const maxLongEdge = Math.max(1, roundTiesToEven(fullLongEdge * FUJI_PREVIEW_RENDER_SCALE));

    try {
      return await this.mediaRepository.prepareFujiPreview(
        {
          sourceId: source.id,
          inputPath: source.asset.originalPath,
          sourceChecksum: checksumToHex(source.asset.checksum),
          maxLongEdge,
        },
        cancellation,
      );
    } catch (error) {
      if (error instanceof FujiRenderSupersededError) {
        throw new ConflictException(error.message);
      }
      if (error instanceof FujiPreviewQueueFullError) {
        throw new HttpException(error.message, HttpStatus.TOO_MANY_REQUESTS);
      }
      throw error;
    }
  }

  async previewFujiAsset(auth: AuthDto, id: string, dto: AssetEditsCreateDto, cancellation?: AbortSignal) {
    await this.requireAccess({ auth, permission: Permission.AssetEditCreate, ids: [id] });

    const edits = dto.edits as AssetEditActionItem[];
    const fujiEdit = edits.find((edit) => edit.action === AssetEditAction.FujiDevelop);
    if (!fujiEdit) {
      throw new BadRequestException('Fuji preview requires a Fuji development edit');
    }
    const source = await this.getValidatedFujiSource(auth, id, edits);
    const parameters = FujiDevelopParametersSchema.parse(fujiEdit.parameters);
    const requestId = this.cryptoRepository.randomUUID();
    const recipeRevision = this.cryptoRepository.hashSha256(canonicalJson(edits)).toString('hex');

    try {
      return await this.mediaRepository.renderFujiPreview(
        {
          requestId,
          sourceId: source.id,
          inputPath: source.asset.originalPath,
          sourceChecksum: checksumToHex(source.asset.checksum),
          recipeRevision,
          profileSlug: parameters.profileSlug,
          renderScale: FUJI_PREVIEW_RENDER_SCALE,
          settings: {
            exposure: parameters.exposure,
            contrast: parameters.contrast,
            highlights: parameters.highlights,
            shadows: parameters.shadows,
            whites: parameters.whites,
            blacks: parameters.blacks,
            temperature: parameters.temperature,
            tint: parameters.tint,
            vibrance: parameters.vibrance,
            saturation: parameters.saturation,
          },
          spatialEdits: getSpatialAssetEdits(edits),
          image: { format: ImageFormat.Jpeg, quality: 85, size: 1440 },
        },
        cancellation,
      );
    } catch (error) {
      if (error instanceof FujiRenderSupersededError) {
        throw new ConflictException(error.message);
      }
      if (error instanceof FujiPreviewQueueFullError) {
        throw new HttpException(error.message, HttpStatus.TOO_MANY_REQUESTS);
      }
      throw error;
    }
  }

  async editAsset(auth: AuthDto, id: string, dto: AssetEditsCreateDto): Promise<AssetEditsResponseDto> {
    await this.requireAccess({ auth, permission: Permission.AssetEditCreate, ids: [id] });

    const edits = dto.edits as AssetEditActionItem[];
    if (edits.some((edit) => edit.action === AssetEditAction.FujiDevelop)) {
      return this.editFujiAsset(auth, id, edits);
    }

    const asset = await this.assetRepository.getForEdit(id);
    if (!asset) {
      throw new BadRequestException('Asset not found');
    }

    if (asset.type !== AssetType.Image) {
      throw new BadRequestException('Only images can be edited');
    }

    if (asset.livePhotoVideoId) {
      throw new BadRequestException('Editing live photos is not supported');
    }

    if (isPanorama(asset)) {
      throw new BadRequestException('Editing panorama images is not supported');
    }

    if (asset.originalPath?.toLowerCase().endsWith('.gif')) {
      throw new BadRequestException('Editing GIF images is not supported');
    }

    if (asset.originalPath?.toLowerCase().endsWith('.svg')) {
      throw new BadRequestException('Editing SVG images is not supported');
    }

    // check that crop parameters will not go out of bounds
    const { width: assetWidth, height: assetHeight } = getDimensions(asset);

    if (!assetWidth || !assetHeight) {
      throw new BadRequestException('Asset dimensions are not available for editing');
    }

    const crop = edits.find((e) => e.action === AssetEditAction.Crop);
    if (crop) {
      if (edits[0].action !== AssetEditAction.Crop) {
        throw new BadRequestException('Crop action must be the first edit action');
      }

      const { x, y, width, height } = crop.parameters;
      if (x + width > assetWidth || y + height > assetHeight) {
        throw new BadRequestException('Crop parameters are out of bounds');
      }
    }

    const previousEdits = await this.assetEditRepository.getAll(id);
    const previousHasFujiDevelop = previousEdits.some((edit) => edit.action === AssetEditAction.FujiDevelop);
    const cleanupFuji = previousHasFujiDevelop;
    if (cleanupFuji) {
      requireFujiRenderer();
    }
    const newEdits = await this.assetEditRepository.replaceAll(id, edits);
    this.resourceRepository.send({ userIds: [auth.user.id], changed: [Resource.asset({ id })] });
    await this.jobRepository.queue({
      name: JobName.AssetEditThumbnailGeneration,
      data: { id, revision: getAssetEditRevision(newEdits), cleanupFuji },
    });

    // Return the asset and its applied edits
    return {
      assetId: id,
      edits: newEdits,
    };
  }

  async removeAssetEdits(auth: AuthDto, id: string): Promise<void> {
    await this.requireAccess({ auth, permission: Permission.AssetEditDelete, ids: [id] });

    const asset = await this.assetRepository.getById(id);
    if (!asset) {
      throw new BadRequestException('Asset not found');
    }

    const previousEdits = await this.assetEditRepository.getAll(id);
    const cleanupFuji = previousEdits.some((edit) => edit.action === AssetEditAction.FujiDevelop);
    await this.assetEditRepository.replaceAll(id, []);
    this.resourceRepository.send({ userIds: [auth.user.id], changed: [Resource.asset({ id })] });
    await this.jobRepository.queue({
      name: JobName.AssetEditThumbnailGeneration,
      data: { id, revision: getAssetEditRevision([]), cleanupFuji },
    });
  }
}
