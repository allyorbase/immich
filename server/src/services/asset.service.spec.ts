import { BadRequestException, ConflictException, HttpException, ServiceUnavailableException } from '@nestjs/common';
import { DateTime } from 'luxon';
import { AssetJobName, AssetStatsResponseDto } from 'src/dtos/asset.dto.js';
import {
  AssetEditAction,
  FujiDevelopParameters,
  FujiDevelopProcessModel,
  FujiProfileSlug,
  PersistedAssetEditActionItem,
} from 'src/dtos/editing.dto.js';
import {
  AssetFileType,
  AssetMetadataKey,
  AssetStatus,
  AssetType,
  AssetVisibility,
  JobName,
  JobStatus,
} from 'src/enum.js';
import { AssetStats } from 'src/repositories/asset.repository.js';
import { FujiPreviewQueueFullError, FujiRenderSupersededError } from 'src/repositories/media.repository.js';
import { Resource } from 'src/resource-paths.js';
import { AssetService } from 'src/services/asset.service.js';
import { getAssetEditRevision } from 'src/utils/editor.js';
import { AssetFactory } from 'test/factories/asset.factory.js';
import { AuthFactory } from 'test/factories/auth.factory.js';
import { authStub } from 'test/fixtures/auth.stub.js';
import { getForAsset, getForAssetDeletion } from 'test/mappers.js';
import { factory, newUuid } from 'test/small.factory.js';
import { ServiceMocks, expectResourceEvents, makeStream, newTestService } from 'test/utils.js';

const stats: AssetStats = {
  [AssetType.Image]: 10,
  [AssetType.Video]: 23,
  [AssetType.Audio]: 0,
  [AssetType.Other]: 0,
};

const statResponse: AssetStatsResponseDto = {
  images: 10,
  videos: 23,
  total: 33,
};

const fujiDevelopParameters: FujiDevelopParameters = {
  profileSlug: FujiProfileSlug.NostalgicNeg,
  processModel: FujiDevelopProcessModel.LightroomPv2012IndependentV6,
  exposure: 0,
  contrast: 0,
  highlights: 0,
  shadows: 0,
  whites: 0,
  blacks: 0,
  temperature: null,
  tint: null,
  vibrance: 0,
  saturation: 0,
};

const enableFujiRendererForTest = () => {
  process.env.IMMICH_FUJI_RENDERER_ENABLED = 'true';
  process.env.IMMICH_FUJI_RENDERER_URL = 'http://fuji-renderer:8000';
};

const disableFujiRendererForTest = () => {
  delete process.env.IMMICH_FUJI_RENDERER_ENABLED;
  delete process.env.IMMICH_FUJI_RENDERER_URL;
};

const arrangeFujiPreviewSource = (mocks: ServiceMocks) => {
  const asset = AssetFactory.from({ checksum: Buffer.alloc(20, 1), originalFileName: 'DXT00001.RAF' })
    .exif({ make: 'FUJIFILM', model: 'X-T5', exifImageWidth: 7728, exifImageHeight: 5152 })
    .build();
  mocks.access.asset.checkOwnerAccess.mockResolvedValue(new Set([asset.id]));
  mocks.asset.getById.mockResolvedValue(asset as never);
  mocks.asset.getForEdit.mockResolvedValue({
    ownerId: asset.ownerId,
    checksum: asset.checksum,
    type: asset.type,
    livePhotoVideoId: asset.livePhotoVideoId,
    originalPath: asset.originalPath,
    originalFileName: asset.originalFileName,
    isOffline: false,
    exifImageWidth: asset.exifInfo.exifImageWidth,
    exifImageHeight: asset.exifInfo.exifImageHeight,
    orientation: asset.exifInfo.orientation,
    projectionType: asset.exifInfo.projectionType,
    make: asset.exifInfo.make,
    model: asset.exifInfo.model,
  });
  return asset;
};

const visibilityPaths = [
  Resource.albums(),
  Resource.duplicates(),
  Resource.mapMarkers(),
  Resource.memories(),
  Resource.people(),
  Resource.search(),
  Resource.view(),
];

describe(AssetService.name, () => {
  let sut: AssetService;
  let mocks: ServiceMocks;

  it('should work', () => {
    expect(sut).toBeDefined();
  });

  beforeEach(() => {
    ({ sut, mocks } = newTestService(AssetService));
    mocks.assetEdit.getAll.mockResolvedValue([]);
  });

  describe('getStatistics', () => {
    it('should get the statistics for a user, excluding archived assets', async () => {
      const auth = AuthFactory.create();
      mocks.asset.getStatistics.mockResolvedValue(stats);
      await expect(sut.getStatistics(auth, { visibility: AssetVisibility.Timeline })).resolves.toEqual(statResponse);
      expect(mocks.asset.getStatistics).toHaveBeenCalledWith(auth.user.id, { visibility: AssetVisibility.Timeline });
    });

    it('should get the statistics for a user for archived assets', async () => {
      const auth = AuthFactory.create();
      mocks.asset.getStatistics.mockResolvedValue(stats);
      await expect(sut.getStatistics(auth, { visibility: AssetVisibility.Archive })).resolves.toEqual(statResponse);
      expect(mocks.asset.getStatistics).toHaveBeenCalledWith(auth.user.id, {
        visibility: AssetVisibility.Archive,
      });
    });

    it('should get the statistics for a user for favorite assets', async () => {
      const auth = AuthFactory.create();
      mocks.asset.getStatistics.mockResolvedValue(stats);
      await expect(sut.getStatistics(auth, { isFavorite: true })).resolves.toEqual(statResponse);
      expect(mocks.asset.getStatistics).toHaveBeenCalledWith(auth.user.id, { isFavorite: true });
    });

    it('should get the statistics for a user for all assets', async () => {
      const auth = AuthFactory.create();
      mocks.asset.getStatistics.mockResolvedValue(stats);
      await expect(sut.getStatistics(auth, {})).resolves.toEqual(statResponse);
      expect(mocks.asset.getStatistics).toHaveBeenCalledWith(auth.user.id, {});
    });
  });

  describe('get', () => {
    it('should allow owner access', async () => {
      const asset = AssetFactory.create();
      mocks.access.asset.checkOwnerAccess.mockResolvedValue(new Set([asset.id]));
      mocks.asset.getById.mockResolvedValue(getForAsset(asset));

      await sut.get(authStub.admin, asset.id);

      expect(mocks.access.asset.checkOwnerAccess).toHaveBeenCalledWith(
        authStub.admin.user.id,
        new Set([asset.id]),
        undefined,
      );
    });

    it('should allow shared link access', async () => {
      const asset = AssetFactory.from()
        .owner()
        .face({}, (face) => face.person())
        .build();
      mocks.access.asset.checkSharedLinkAccess.mockResolvedValue(new Set([asset.id]));
      mocks.asset.getById.mockResolvedValue(getForAsset(asset));

      const result = await sut.get(authStub.adminSharedLink, asset.id);

      expect(result).toMatchObject({ id: asset.id, hasMetadata: true, people: [], owner: undefined });
      expect(mocks.access.asset.checkSharedLinkAccess).toHaveBeenCalledWith(
        authStub.adminSharedLink.sharedLink?.id,
        new Set([asset.id]),
      );
    });

    it('should strip metadata for shared link if exif is disabled', async () => {
      const asset = AssetFactory.from().exif({ description: 'foo' }).build();
      mocks.access.asset.checkSharedLinkAccess.mockResolvedValue(new Set([asset.id]));
      mocks.asset.getById.mockResolvedValue(getForAsset(asset));

      const result = await sut.get(
        { ...authStub.adminSharedLink, sharedLink: { ...authStub.adminSharedLink.sharedLink!, showExif: false } },
        asset.id,
      );

      expect(result).toEqual(expect.objectContaining({ hasMetadata: false }));
      expect(result).not.toHaveProperty('exifInfo');
      expect(mocks.access.asset.checkSharedLinkAccess).toHaveBeenCalledWith(
        authStub.adminSharedLink.sharedLink?.id,
        new Set([asset.id]),
      );
    });

    it('should allow partner sharing access', async () => {
      const asset = AssetFactory.create();
      mocks.access.asset.checkPartnerAccess.mockResolvedValue(new Set([asset.id]));
      mocks.asset.getById.mockResolvedValue(getForAsset(asset));

      await sut.get(authStub.admin, asset.id);

      expect(mocks.access.asset.checkPartnerAccess).toHaveBeenCalledWith(authStub.admin.user.id, new Set([asset.id]));
    });

    it('should allow shared album access', async () => {
      const asset = AssetFactory.create();
      mocks.access.asset.checkAlbumAccess.mockResolvedValue(new Set([asset.id]));
      mocks.asset.getById.mockResolvedValue(getForAsset(asset));

      await sut.get(authStub.admin, asset.id);

      expect(mocks.access.asset.checkAlbumAccess).toHaveBeenCalledWith(authStub.admin.user.id, new Set([asset.id]));
    });

    it('should throw an error for no access', async () => {
      await expect(sut.get(authStub.admin, AssetFactory.create().id)).rejects.toBeInstanceOf(BadRequestException);

      expect(mocks.asset.getById).not.toHaveBeenCalled();
    });

    it('should throw an error for an invalid shared link', async () => {
      await expect(sut.get(authStub.adminSharedLink, AssetFactory.create().id)).rejects.toBeInstanceOf(
        BadRequestException,
      );

      expect(mocks.access.asset.checkOwnerAccess).not.toHaveBeenCalled();
      expect(mocks.asset.getById).not.toHaveBeenCalled();
    });

    it('should throw an error if the asset could not be found', async () => {
      const asset = AssetFactory.create();
      mocks.access.asset.checkOwnerAccess.mockResolvedValue(new Set([asset.id]));

      await expect(sut.get(authStub.admin, asset.id)).rejects.toBeInstanceOf(BadRequestException);
    });
  });

  describe('update', () => {
    it('should require asset write access for the id', async () => {
      await expect(
        sut.update(authStub.admin, 'asset-1', { visibility: AssetVisibility.Timeline }),
      ).rejects.toBeInstanceOf(BadRequestException);

      expect(mocks.asset.update).not.toHaveBeenCalled();
      expect(mocks.resource.send).not.toHaveBeenCalled();
    });

    it.each([
      { field: 'description', dto: { description: 'Test description' }, paths: [] },
      { field: 'favorite', dto: { isFavorite: true }, paths: [Resource.assetStatistics(), Resource.mapMarkers()] },
      { field: 'location', dto: { latitude: 10, longitude: 20 }, paths: [Resource.mapMarkers()] },
      {
        field: 'visibility',
        dto: { visibility: AssetVisibility.Archive },
        paths: [Resource.assetStatistics(), ...visibilityPaths],
      },
    ])('should tell the owner about a changed $field', async ({ dto, paths }) => {
      const auth = AuthFactory.create();
      const asset = AssetFactory.from().owner(auth.user).build();
      mocks.access.asset.checkOwnerAccess.mockResolvedValue(new Set([asset.id]));
      mocks.asset.getById.mockResolvedValue(getForAsset(asset));
      mocks.asset.update.mockResolvedValue(getForAsset(asset));

      await sut.update(auth, asset.id, dto);

      expectResourceEvents(mocks, { userIds: [auth.user.id], changed: [Resource.asset(asset), ...paths] });
    });

    it('should not tell anyone when nothing changes', async () => {
      const asset = AssetFactory.create();
      mocks.access.asset.checkOwnerAccess.mockResolvedValue(new Set([asset.id]));
      mocks.asset.getById.mockResolvedValue(getForAsset(asset));
      mocks.asset.update.mockResolvedValue(getForAsset(asset));

      await sut.update(authStub.admin, asset.id, {});

      expect(mocks.resource.send).not.toHaveBeenCalled();
    });

    it('should update the asset', async () => {
      const asset = AssetFactory.create();
      mocks.access.asset.checkOwnerAccess.mockResolvedValue(new Set([asset.id]));
      mocks.asset.getById.mockResolvedValue(getForAsset(asset));
      mocks.asset.update.mockResolvedValue(getForAsset(asset));

      await sut.update(authStub.admin, asset.id, { isFavorite: true });

      expect(mocks.asset.update).toHaveBeenCalledWith({ id: asset.id, isFavorite: true });
      expect(mocks.websocket.clientSend).toHaveBeenCalledWith(
        'on_asset_update',
        authStub.admin.user.id,
        expect.objectContaining({ id: asset.id }),
      );
    });

    it('should update the exif description', async () => {
      const asset = AssetFactory.create();
      mocks.access.asset.checkOwnerAccess.mockResolvedValue(new Set([asset.id]));
      mocks.asset.getById.mockResolvedValue(getForAsset(asset));
      mocks.asset.update.mockResolvedValue(getForAsset(asset));

      await sut.update(authStub.admin, asset.id, { description: 'Test description' });

      expect(mocks.asset.upsertExif).toHaveBeenCalledWith(
        expect.objectContaining({
          exif: { assetId: asset.id, description: 'Test description', lockedProperties: ['description'] },
          lockedPropertiesBehavior: 'append',
        }),
      );
    });

    it('should update the exif rating', async () => {
      const asset = AssetFactory.create();
      mocks.access.asset.checkOwnerAccess.mockResolvedValue(new Set([asset.id]));
      mocks.asset.getById.mockResolvedValueOnce(getForAsset(asset));
      mocks.asset.update.mockResolvedValueOnce(getForAsset(asset));

      await sut.update(authStub.admin, asset.id, { rating: 3 });

      expect(mocks.asset.upsertExif).toHaveBeenCalledWith(
        expect.objectContaining({
          exif: {
            assetId: asset.id,
            rating: 3,
            lockedProperties: ['rating'],
          },
          lockedPropertiesBehavior: 'append',
        }),
      );

      expect(mocks.job.queue).toHaveBeenCalledWith({ name: JobName.SidecarWrite, data: { id: asset.id } });
    });

    it('should fail linking a live video if the motion part could not be found', async () => {
      const auth = AuthFactory.create();
      const asset = AssetFactory.create();
      mocks.access.asset.checkOwnerAccess.mockResolvedValue(new Set([asset.id]));

      await expect(
        sut.update(auth, asset.id, {
          livePhotoVideoId: 'unknown',
        }),
      ).rejects.toBeInstanceOf(BadRequestException);

      expect(mocks.asset.update).not.toHaveBeenCalledWith({
        id: asset.id,
        livePhotoVideoId: 'unknown',
      });
      expect(mocks.asset.update).not.toHaveBeenCalledWith({
        id: 'unknown',
        visibility: AssetVisibility.Timeline,
      });
      expect(mocks.event.emit).not.toHaveBeenCalledWith('AssetShow', {
        assetId: 'unknown',
        userId: auth.user.id,
      });
      expect(mocks.resource.send).not.toHaveBeenCalled();
    });

    it('should fail linking a live video if the motion part is not a video', async () => {
      const auth = AuthFactory.create();
      const motionAsset = AssetFactory.from().owner(auth.user).build();
      const asset = AssetFactory.create();
      mocks.access.asset.checkOwnerAccess
        .mockResolvedValueOnce(new Set([asset.id]))
        .mockResolvedValueOnce(new Set([motionAsset.id]));
      mocks.asset.getById.mockResolvedValue(getForAsset(asset));

      await expect(
        sut.update(authStub.admin, asset.id, {
          livePhotoVideoId: motionAsset.id,
        }),
      ).rejects.toBeInstanceOf(BadRequestException);

      expect(mocks.asset.update).not.toHaveBeenCalledWith({
        id: asset.id,
        livePhotoVideoId: motionAsset.id,
      });
      expect(mocks.asset.update).not.toHaveBeenCalledWith({
        id: motionAsset.id,
        visibility: AssetVisibility.Timeline,
      });
      expect(mocks.event.emit).not.toHaveBeenCalledWith('AssetShow', {
        assetId: motionAsset.id,
        userId: auth.user.id,
      });
      expect(mocks.resource.send).not.toHaveBeenCalled();
    });

    it('should fail linking a live video if the motion part has a different owner', async () => {
      const auth = AuthFactory.create();
      const motionAsset = AssetFactory.create({ type: AssetType.Video });
      const asset = AssetFactory.create();
      mocks.access.asset.checkOwnerAccess.mockResolvedValue(new Set([asset.id]));
      mocks.asset.getById.mockResolvedValue(getForAsset(motionAsset));

      await expect(
        sut.update(auth, asset.id, {
          livePhotoVideoId: motionAsset.id,
        }),
      ).rejects.toBeInstanceOf(BadRequestException);

      expect(mocks.asset.update).not.toHaveBeenCalledWith({
        id: asset.id,
        livePhotoVideoId: motionAsset.id,
      });
      expect(mocks.asset.update).not.toHaveBeenCalledWith({
        id: motionAsset.id,
        visibility: AssetVisibility.Timeline,
      });
      expect(mocks.event.emit).not.toHaveBeenCalledWith('AssetShow', {
        assetId: motionAsset.id,
        userId: auth.user.id,
      });
      expect(mocks.resource.send).not.toHaveBeenCalled();
    });

    it('should link a live video', async () => {
      const motionAsset = AssetFactory.create({ type: AssetType.Video, visibility: AssetVisibility.Timeline });
      const stillAsset = AssetFactory.create();
      mocks.access.asset.checkOwnerAccess
        .mockResolvedValueOnce(new Set([stillAsset.id]))
        .mockResolvedValueOnce(new Set([motionAsset.id]))
        .mockResolvedValue(new Set([stillAsset.id]));
      mocks.asset.getById.mockResolvedValueOnce(getForAsset(motionAsset));
      mocks.asset.getById.mockResolvedValueOnce(getForAsset(stillAsset));
      mocks.asset.update.mockResolvedValue(getForAsset(stillAsset));
      const auth = AuthFactory.from(motionAsset.owner).build();

      await sut.update(auth, stillAsset.id, { livePhotoVideoId: motionAsset.id });

      expect(mocks.asset.update).toHaveBeenCalledWith({ id: motionAsset.id, visibility: AssetVisibility.Hidden });
      expect(mocks.event.emit).toHaveBeenCalledWith('AssetHide', { assetId: motionAsset.id, userId: auth.user.id });
      expect(mocks.asset.update).toHaveBeenCalledWith({ id: stillAsset.id, livePhotoVideoId: motionAsset.id });
    });

    it('should throw an error if asset could not be found after update', async () => {
      mocks.access.asset.checkOwnerAccess.mockResolvedValue(new Set(['asset-1']));
      await expect(sut.update(AuthFactory.create(), 'asset-1', { isFavorite: true })).rejects.toBeInstanceOf(
        BadRequestException,
      );
      expect(mocks.resource.send).not.toHaveBeenCalled();
    });

    it('should unlink a live video', async () => {
      const auth = AuthFactory.create();
      const motionAsset = AssetFactory.from({ type: AssetType.Video, visibility: AssetVisibility.Hidden })
        .owner(auth.user)
        .build();
      const asset = AssetFactory.create({ livePhotoVideoId: motionAsset.id });
      const unlinkedAsset = AssetFactory.create();
      mocks.access.asset.checkOwnerAccess.mockResolvedValue(new Set([asset.id]));
      mocks.asset.getById.mockResolvedValueOnce(getForAsset(asset));
      mocks.asset.getById.mockResolvedValueOnce(getForAsset(motionAsset));
      mocks.asset.getById.mockResolvedValueOnce(getForAsset(unlinkedAsset));
      mocks.asset.update.mockResolvedValueOnce(getForAsset(unlinkedAsset));

      await sut.update(auth, asset.id, { livePhotoVideoId: null });

      expect(mocks.asset.update).toHaveBeenCalledWith({
        id: asset.id,
        livePhotoVideoId: null,
      });
      expect(mocks.asset.update).toHaveBeenCalledWith({
        id: motionAsset.id,
        visibility: asset.visibility,
      });
      expect(mocks.event.emit).toHaveBeenCalledWith('AssetShow', {
        assetId: motionAsset.id,
        userId: auth.user.id,
      });
    });

    it('should fail unlinking a live video if the asset could not be found', async () => {
      const asset = AssetFactory.create();
      mocks.access.asset.checkOwnerAccess.mockResolvedValue(new Set([asset.id]));
      mocks.asset.getById.mockResolvedValueOnce(void 0);

      await expect(sut.update(authStub.admin, asset.id, { livePhotoVideoId: null })).rejects.toBeInstanceOf(
        BadRequestException,
      );

      expect(mocks.asset.update).not.toHaveBeenCalled();
      expect(mocks.event.emit).not.toHaveBeenCalled();
      expect(mocks.resource.send).not.toHaveBeenCalled();
    });
  });

  describe('updateAll', () => {
    it('should require asset write access for all ids', async () => {
      const auth = AuthFactory.create();
      await expect(sut.updateAll(auth, { ids: ['asset-1'] })).rejects.toBeInstanceOf(BadRequestException);
      expect(mocks.resource.send).not.toHaveBeenCalled();
    });

    it.each([
      { field: 'description', dto: { description: 'Test description' }, paths: [] },
      { field: 'favorite', dto: { isFavorite: true }, paths: [Resource.mapMarkers()] },
      { field: 'duplicate', dto: { duplicateId: null }, paths: [Resource.duplicates()] },
      { field: 'visibility', dto: { visibility: AssetVisibility.Archive }, paths: visibilityPaths },
    ])('should tell the owner about a changed $field', async ({ dto, paths }) => {
      const auth = AuthFactory.create();
      const [asset1, asset2] = [AssetFactory.create(), AssetFactory.create()];
      mocks.access.asset.checkOwnerAccess.mockResolvedValue(new Set([asset1.id, asset2.id]));

      await sut.updateAll(auth, { ids: [asset1.id, asset2.id], ...dto });

      expectResourceEvents(mocks, { userIds: [auth.user.id], changed: [Resource.assets(), ...paths] });
    });

    it('should not tell anyone when nothing changes', async () => {
      mocks.access.asset.checkOwnerAccess.mockResolvedValue(new Set(['asset-1']));

      await sut.updateAll(AuthFactory.create(), { ids: ['asset-1'] });

      expect(mocks.resource.send).not.toHaveBeenCalled();
    });

    it('should update all assets', async () => {
      const auth = AuthFactory.create();
      mocks.access.asset.checkOwnerAccess.mockResolvedValue(new Set(['asset-1', 'asset-2']));

      await sut.updateAll(auth, { ids: ['asset-1', 'asset-2'], visibility: AssetVisibility.Archive });

      expect(mocks.asset.updateAll).toHaveBeenCalledWith(['asset-1', 'asset-2'], {
        visibility: AssetVisibility.Archive,
      });
    });

    it('should emit a websocket event if a sidecar write is not necessary', async () => {
      const auth = AuthFactory.create();
      const asset1 = AssetFactory.from().owner(auth.user).build();
      const asset2 = AssetFactory.from().owner(auth.user).build();
      mocks.access.asset.checkOwnerAccess.mockResolvedValue(new Set([asset1.id, asset2.id]));
      mocks.asset.getByIds.mockResolvedValue([asset1, asset2]);

      await sut.updateAll(auth, { ids: [asset1.id, asset2.id], visibility: AssetVisibility.Archive });

      expect(mocks.asset.updateAll).toHaveBeenCalledWith([asset1.id, asset2.id], {
        visibility: AssetVisibility.Archive,
      });
      expect(mocks.job.queueAll).not.toHaveBeenCalled();
      expect(mocks.websocket.clientSend).toHaveBeenCalledTimes(2);
    });

    it('should not update Assets table if no relevant fields are provided', async () => {
      const auth = AuthFactory.create();
      mocks.access.asset.checkOwnerAccess.mockResolvedValue(new Set(['asset-1']));

      await sut.updateAll(auth, {
        ids: ['asset-1'],
        latitude: 0,
        longitude: 0,
        isFavorite: undefined,
        duplicateId: undefined,
        rating: undefined,
      });
      expect(mocks.asset.updateAll).not.toHaveBeenCalled();
    });

    it('should update Assets table if visibility field is provided', async () => {
      mocks.access.asset.checkOwnerAccess.mockResolvedValue(new Set(['asset-1']));

      await sut.updateAll(authStub.admin, {
        ids: ['asset-1'],
        latitude: 0,
        longitude: 0,
        visibility: AssetVisibility.Archive,
        isFavorite: false,
        duplicateId: undefined,
        rating: undefined,
      });
      expect(mocks.asset.updateAll).toHaveBeenCalled();
      expect(mocks.asset.updateAllExif).toHaveBeenCalledWith(['asset-1'], { latitude: 0, longitude: 0 });
      expect(mocks.job.queueAll).toHaveBeenCalledWith([{ name: JobName.SidecarWrite, data: { id: 'asset-1' } }]);
    });

    it('should update exif table if latitude field is provided', async () => {
      mocks.access.asset.checkOwnerAccess.mockResolvedValue(new Set(['asset-1']));
      const dateTimeOriginal = new Date().toISOString();
      await sut.updateAll(authStub.admin, {
        ids: ['asset-1'],
        latitude: 30,
        longitude: 50,
        dateTimeOriginal,
        isFavorite: false,
        duplicateId: undefined,
        rating: undefined,
      });
      expect(mocks.asset.updateAll).toHaveBeenCalled();
      expect(mocks.asset.updateAllExif).toHaveBeenCalledWith(['asset-1'], {
        dateTimeOriginal,
        latitude: 30,
        longitude: 50,
      });
      expect(mocks.job.queueAll).toHaveBeenCalledWith([{ name: JobName.SidecarWrite, data: { id: 'asset-1' } }]);
    });

    it('should update Assets table if duplicateId is provided as null', async () => {
      mocks.access.asset.checkOwnerAccess.mockResolvedValue(new Set(['asset-1']));

      await sut.updateAll(authStub.admin, {
        ids: ['asset-1'],
        latitude: 0,
        longitude: 0,
        isFavorite: undefined,
        duplicateId: null,
        rating: undefined,
      });
      expect(mocks.asset.updateAll).toHaveBeenCalled();
    });

    it('should update exif table if dateTimeRelative and timeZone field is provided', async () => {
      mocks.access.asset.checkOwnerAccess.mockResolvedValue(new Set(['asset-1']));
      const dateTimeRelative = 35;
      const timeZone = 'UTC+2';
      mocks.asset.updateDateTimeOriginal.mockResolvedValue([
        { assetId: 'asset-1', dateTimeOriginal: new Date('2020-02-25T04:41:00'), timeZone },
      ]);
      await sut.updateAll(authStub.admin, {
        ids: ['asset-1'],
        dateTimeRelative,
        timeZone,
      });
      expect(mocks.asset.updateDateTimeOriginal).toHaveBeenCalledWith(['asset-1'], dateTimeRelative, timeZone);
      expect(mocks.job.queueAll).toHaveBeenCalledWith([{ name: JobName.SidecarWrite, data: { id: 'asset-1' } }]);
    });
  });

  describe('deleteAll', () => {
    it('should require asset delete access for all ids', async () => {
      await expect(
        sut.deleteAll(authStub.user1, {
          ids: ['asset-1'],
        }),
      ).rejects.toBeInstanceOf(BadRequestException);
      expect(mocks.resource.send).not.toHaveBeenCalled();
    });

    it('should tell the owner about the trashed assets', async () => {
      const auth = AuthFactory.create();
      const [asset1, asset2] = [AssetFactory.create(), AssetFactory.create()];
      mocks.access.asset.checkOwnerAccess.mockResolvedValue(new Set([asset1.id, asset2.id]));

      await sut.deleteAll(auth, { ids: [asset1.id, asset2.id] });

      expectResourceEvents(mocks, { userIds: [auth.user.id], changed: [Resource.assets(), ...visibilityPaths] });
    });

    it('should force delete a batch of assets', async () => {
      mocks.access.asset.checkOwnerAccess.mockResolvedValue(new Set(['asset1', 'asset2']));

      await sut.deleteAll(authStub.user1, { ids: ['asset1', 'asset2'], force: true });

      expect(mocks.event.emit).toHaveBeenCalledWith('AssetDeleteAll', {
        assetIds: ['asset1', 'asset2'],
        userId: 'user-id',
      });
    });

    it('should soft delete a batch of assets', async () => {
      mocks.access.asset.checkOwnerAccess.mockResolvedValue(new Set(['asset1', 'asset2']));

      await sut.deleteAll(authStub.user1, { ids: ['asset1', 'asset2'], force: false });

      expect(mocks.asset.updateAll).toHaveBeenCalledWith(['asset1', 'asset2'], {
        deletedAt: expect.any(Date),
        status: AssetStatus.Trashed,
      });
      expect(mocks.job.queue.mock.calls).toEqual([]);
    });
  });

  describe('copy', () => {
    it('should require asset copy access', async () => {
      await expect(sut.copy(AuthFactory.create(), { sourceId: newUuid(), targetId: newUuid() })).rejects.toBeInstanceOf(
        BadRequestException,
      );

      expect(mocks.resource.send).not.toHaveBeenCalled();
    });

    it('should tell the owner about the copied albums, shared links, stack and favorite', async () => {
      const auth = AuthFactory.create();
      const source = AssetFactory.from({ isFavorite: true }).owner(auth.user).stack().build();
      const target = AssetFactory.from().owner(auth.user).build();
      mocks.access.asset.checkOwnerAccess.mockResolvedValue(new Set([source.id, target.id]));
      mocks.asset.getForCopy
        .mockResolvedValueOnce({ ...source, files: [] })
        .mockResolvedValueOnce({ ...target, files: [] });
      mocks.sharedLinkAsset.copySharedLinks.mockResolvedValue([]);

      await sut.copy(auth, { sourceId: source.id, targetId: target.id });

      expectResourceEvents(mocks, {
        userIds: [auth.user.id],
        changed: [
          Resource.asset(target),
          Resource.albums(),
          Resource.sharedLinks(),
          Resource.stacks(),
          Resource.assetStatistics(),
        ],
      });
    });
  });

  describe('handleAssetDeletionCheck', () => {
    beforeAll(() => {
      vi.useFakeTimers();
    });

    afterAll(() => {
      vi.useRealTimers();
    });

    it('should immediately queue assets for deletion if trash is disabled', async () => {
      const asset = AssetFactory.create();

      mocks.assetJob.streamForDeletedJob.mockReturnValue(makeStream([asset]));
      mocks.systemMetadata.get.mockResolvedValue({ trash: { enabled: false } });

      await expect(sut.handleAssetDeletionCheck()).resolves.toBe(JobStatus.Success);

      expect(mocks.assetJob.streamForDeletedJob).toHaveBeenCalledWith(new Date());
      expect(mocks.job.queueAll).toHaveBeenCalledWith([
        { name: JobName.AssetDelete, data: { id: asset.id, deleteOnDisk: true } },
      ]);
    });

    it('should queue assets for deletion after trash duration', async () => {
      const asset = AssetFactory.create();

      mocks.assetJob.streamForDeletedJob.mockReturnValue(makeStream([asset]));
      mocks.systemMetadata.get.mockResolvedValue({ trash: { enabled: true, days: 7 } });

      await expect(sut.handleAssetDeletionCheck()).resolves.toBe(JobStatus.Success);

      expect(mocks.assetJob.streamForDeletedJob).toHaveBeenCalledWith(DateTime.now().minus({ days: 7 }).toJSDate());
      expect(mocks.job.queueAll).toHaveBeenCalledWith([
        { name: JobName.AssetDelete, data: { id: asset.id, deleteOnDisk: true } },
      ]);
    });
  });

  describe('handleAssetDeletion', () => {
    it('should clean up files', async () => {
      const asset = AssetFactory.from()
        .file({ type: AssetFileType.Thumbnail })
        .file({ type: AssetFileType.Preview })
        .file({ type: AssetFileType.FullSize })
        .file({ type: AssetFileType.Preview, isEdited: true })
        .file({ type: AssetFileType.Thumbnail, isEdited: true })
        .build();
      mocks.assetJob.getForAssetDeletion.mockResolvedValue(getForAssetDeletion(asset));

      await sut.handleAssetDeletion({ id: asset.id, deleteOnDisk: true });

      expect(mocks.job.queue.mock.calls).toEqual([
        [
          {
            name: JobName.FileDelete,
            data: {
              files: [...asset.files.map(({ path }) => path), asset.originalPath],
            },
          },
        ],
      ]);
      expect(mocks.asset.remove).toHaveBeenCalledWith(getForAssetDeletion(asset));
    });

    it('should delete the entire stack if deleted asset was the primary asset and the stack would only contain one asset afterwards', async () => {
      const asset = AssetFactory.from()
        .stack({}, (builder) => builder.asset())
        .build();
      mocks.stack.delete.mockResolvedValue();
      mocks.assetJob.getForAssetDeletion.mockResolvedValue(getForAssetDeletion(asset));

      await sut.handleAssetDeletion({ id: asset.id, deleteOnDisk: true });

      expect(mocks.stack.delete).toHaveBeenCalledWith(asset.stackId);
    });

    it('should delete the stack when a non-primary asset is deleted and only the primary would remain', async () => {
      const asset = AssetFactory.from().build();
      const deletionAsset = {
        ...getForAssetDeletion(asset),
        stack: { id: newUuid(), primaryAssetId: newUuid(), assets: [{ id: asset.id }] },
      };
      mocks.stack.delete.mockResolvedValue();
      mocks.assetJob.getForAssetDeletion.mockResolvedValue(deletionAsset);

      await sut.handleAssetDeletion({ id: asset.id, deleteOnDisk: true });

      expect(mocks.stack.delete).toHaveBeenCalledWith(deletionAsset.stack.id);
    });

    it('should keep the stack when a non-primary asset is deleted and the primary plus another asset remain', async () => {
      const asset = AssetFactory.from().build();
      const deletionAsset = {
        ...getForAssetDeletion(asset),
        stack: { id: newUuid(), primaryAssetId: newUuid(), assets: [{ id: asset.id }, { id: newUuid() }] },
      };
      mocks.assetJob.getForAssetDeletion.mockResolvedValue(deletionAsset);

      await sut.handleAssetDeletion({ id: asset.id, deleteOnDisk: true });

      expect(mocks.stack.delete).not.toHaveBeenCalled();
      expect(mocks.stack.update).not.toHaveBeenCalled();
    });

    it.each([
      { isOffline: false, deleteOnDisk: true },
      { isOffline: true, deleteOnDisk: false },
    ])('should delete a live photo (isOffline: $isOffline)', async ({ isOffline, deleteOnDisk }) => {
      const motionAsset = AssetFactory.from({ type: AssetType.Video, visibility: AssetVisibility.Hidden }).build();
      const asset = AssetFactory.from({ livePhotoVideoId: motionAsset.id, isOffline })
        .file({ type: AssetFileType.Sidecar })
        .build();
      mocks.assetJob.getForAssetDeletion.mockResolvedValue(getForAssetDeletion(asset));
      mocks.asset.getLivePhotoCount.mockResolvedValue(0);

      await sut.handleAssetDeletion({ id: asset.id, deleteOnDisk: true });

      expect(mocks.job.queue.mock.calls).toEqual([
        [{ name: JobName.AssetDelete, data: { id: motionAsset.id, deleteOnDisk } }],
        [{ name: JobName.FileDelete, data: { files: deleteOnDisk ? [asset.files[0].path, asset.originalPath] : [] } }],
      ]);
    });

    it('should not delete a live motion part if it is being used by another asset', async () => {
      const asset = AssetFactory.create({ livePhotoVideoId: newUuid() });
      mocks.asset.getLivePhotoCount.mockResolvedValue(2);
      mocks.assetJob.getForAssetDeletion.mockResolvedValue(getForAssetDeletion(asset));

      await sut.handleAssetDeletion({ id: asset.id, deleteOnDisk: true });

      expect(mocks.job.queue.mock.calls).toEqual([
        [{ name: JobName.FileDelete, data: { files: [`/data/library/IMG_${asset.id}.jpg`] } }],
      ]);
    });

    it('should update usage', async () => {
      const asset = AssetFactory.from().exif({ fileSizeInByte: 5000 }).build();
      mocks.assetJob.getForAssetDeletion.mockResolvedValue(getForAssetDeletion(asset));
      await sut.handleAssetDeletion({ id: asset.id, deleteOnDisk: true });
      expect(mocks.user.updateUsage).toHaveBeenCalledWith(asset.ownerId, -5000);
    });

    it('should fail if asset could not be found', async () => {
      mocks.assetJob.getForAssetDeletion.mockResolvedValue(void 0);
      await expect(sut.handleAssetDeletion({ id: AssetFactory.create().id, deleteOnDisk: true })).resolves.toBe(
        JobStatus.Failed,
      );
    });
  });

  describe('getOcr', () => {
    it('should require asset read permission', async () => {
      mocks.access.asset.checkOwnerAccess.mockResolvedValue(new Set());

      await expect(sut.getOcr(authStub.admin, 'asset-1')).rejects.toBeInstanceOf(BadRequestException);

      expect(mocks.ocr.getByAssetId).not.toHaveBeenCalled();
    });

    it('should return OCR data for an asset', async () => {
      const ocr1 = factory.assetOcr({ text: 'Hello World' });
      const ocr2 = factory.assetOcr({ text: 'Test Image' });
      const asset = AssetFactory.from().exif().build();

      mocks.access.asset.checkOwnerAccess.mockResolvedValue(new Set([asset.id]));
      mocks.ocr.getByAssetId.mockResolvedValue([ocr1, ocr2]);
      mocks.asset.getForOcr.mockResolvedValue({ edits: [], ...asset.exifInfo });

      await expect(sut.getOcr(authStub.admin, asset.id)).resolves.toEqual([ocr1, ocr2]);

      expect(mocks.access.asset.checkOwnerAccess).toHaveBeenCalledWith(
        authStub.admin.user.id,
        new Set([asset.id]),
        undefined,
      );
      expect(mocks.ocr.getByAssetId).toHaveBeenCalledWith(asset.id);
    });

    it('should return empty array when no OCR data exists', async () => {
      const asset = AssetFactory.from().exif().build();
      mocks.access.asset.checkOwnerAccess.mockResolvedValue(new Set([asset.id]));
      mocks.ocr.getByAssetId.mockResolvedValue([]);
      mocks.asset.getForOcr.mockResolvedValue({ edits: [], ...asset.exifInfo });
      await expect(sut.getOcr(authStub.admin, asset.id)).resolves.toEqual([]);

      expect(mocks.ocr.getByAssetId).toHaveBeenCalledWith(asset.id);
    });
  });

  describe('run', () => {
    it('should run the refresh faces job', async () => {
      mocks.access.asset.checkOwnerAccess.mockResolvedValue(new Set(['asset-1']));

      await sut.run(authStub.admin, { assetIds: ['asset-1'], name: AssetJobName.REFRESH_FACES });

      expect(mocks.job.queueAll).toHaveBeenCalledWith([{ name: JobName.AssetDetectFaces, data: { id: 'asset-1' } }]);
    });

    it('should run the refresh metadata job', async () => {
      mocks.access.asset.checkOwnerAccess.mockResolvedValue(new Set(['asset-1']));

      await sut.run(authStub.admin, { assetIds: ['asset-1'], name: AssetJobName.REFRESH_METADATA });

      expect(mocks.job.queueAll).toHaveBeenCalledWith([
        { name: JobName.AssetExtractMetadata, data: { id: 'asset-1' } },
      ]);
    });

    it('should run the refresh thumbnails job', async () => {
      mocks.access.asset.checkOwnerAccess.mockResolvedValue(new Set(['asset-1']));

      await sut.run(authStub.admin, { assetIds: ['asset-1'], name: AssetJobName.REGENERATE_THUMBNAIL });

      expect(mocks.job.queueAll).toHaveBeenCalledWith([
        { name: JobName.AssetGenerateThumbnails, data: { id: 'asset-1' } },
      ]);
    });

    it('should run the transcode video', async () => {
      mocks.access.asset.checkOwnerAccess.mockResolvedValue(new Set(['asset-1']));

      await sut.run(authStub.admin, { assetIds: ['asset-1'], name: AssetJobName.TRANSCODE_VIDEO });

      expect(mocks.job.queueAll).toHaveBeenCalledWith([{ name: JobName.AssetEncodeVideo, data: { id: 'asset-1' } }]);
    });
  });

  describe('upsertMetadata', () => {
    it('should throw a bad request exception if duplicate keys are sent', async () => {
      const asset = AssetFactory.create();
      const items = [
        { key: AssetMetadataKey.MobileApp, value: { iCloudId: 'id1' } },
        { key: AssetMetadataKey.MobileApp, value: { iCloudId: 'id1' } },
      ];

      mocks.access.asset.checkOwnerAccess.mockResolvedValue(new Set([asset.id]));

      await expect(sut.upsertMetadata(authStub.admin, asset.id, { items })).rejects.toThrow(
        'Duplicate items are not allowed:',
      );

      expect(mocks.asset.upsertBulkMetadata).not.toHaveBeenCalled();
    });
  });

  describe('upsertBulkMetadata', () => {
    it('should throw a bad request exception if duplicate keys are sent', async () => {
      const asset = AssetFactory.create();
      const items = [
        { assetId: asset.id, key: AssetMetadataKey.MobileApp, value: { iCloudId: 'id1' } },
        { assetId: asset.id, key: AssetMetadataKey.MobileApp, value: { iCloudId: 'id1' } },
      ];

      mocks.access.asset.checkOwnerAccess.mockResolvedValue(new Set([asset.id]));

      await expect(sut.upsertBulkMetadata(authStub.admin, { items })).rejects.toThrow(
        'Duplicate items are not allowed:',
      );

      expect(mocks.asset.upsertBulkMetadata).not.toHaveBeenCalled();
    });
  });

  describe('deleteMetadataByKey', () => {
    it('should tell the owner about the deleted metadata', async () => {
      const auth = AuthFactory.create();
      const asset = AssetFactory.from().owner(auth.user).build();
      mocks.access.asset.checkOwnerAccess.mockResolvedValue(new Set([asset.id]));

      await sut.deleteMetadataByKey(auth, asset.id, AssetMetadataKey.MobileApp);

      expectResourceEvents(mocks, { userIds: [auth.user.id], changed: [Resource.asset(asset)] });
    });
  });

  describe('deleteBulkMetadata', () => {
    it('should tell the owner about the deleted metadata', async () => {
      const auth = AuthFactory.create();
      const [asset1, asset2] = [AssetFactory.create(), AssetFactory.create()];
      mocks.access.asset.checkOwnerAccess.mockResolvedValue(new Set([asset1.id, asset2.id]));

      await sut.deleteBulkMetadata(auth, {
        items: [
          { assetId: asset1.id, key: AssetMetadataKey.MobileApp },
          { assetId: asset2.id, key: AssetMetadataKey.MobileApp },
        ],
      });

      expectResourceEvents(mocks, { userIds: [auth.user.id], changed: [Resource.assets()] });
    });
  });

  describe('removeAssetEdits', () => {
    it('should tell the owner about the removed edits', async () => {
      const auth = AuthFactory.create();
      const asset = AssetFactory.from().owner(auth.user).build();
      mocks.access.asset.checkOwnerAccess.mockResolvedValue(new Set([asset.id]));
      mocks.asset.getById.mockResolvedValue(getForAsset(asset));
      mocks.assetEdit.replaceAll.mockResolvedValue([]);

      await sut.removeAssetEdits(auth, asset.id);

      expectResourceEvents(mocks, { userIds: [auth.user.id], changed: [Resource.asset(asset)] });
    });
  });

  describe('editAsset', () => {
    it('should enforce crop first', async () => {
      await expect(
        sut.editAsset(authStub.admin, 'asset-1', {
          edits: [
            {
              action: AssetEditAction.Rotate,
              parameters: { angle: 90 },
            },
            {
              action: AssetEditAction.Crop,
              parameters: { x: 0, y: 0, width: 100, height: 100 },
            },
          ],
        }),
      ).rejects.toBeInstanceOf(BadRequestException);

      expect(mocks.assetEdit.replaceAll).not.toHaveBeenCalled();
      expect(mocks.resource.send).not.toHaveBeenCalled();
    });

    it('should tell the owner about the new edits', async () => {
      const auth = AuthFactory.create();
      const asset = AssetFactory.from({ type: AssetType.Image }).owner(auth.user).build();
      mocks.access.asset.checkOwnerAccess.mockResolvedValue(new Set([asset.id]));
      mocks.asset.getForEdit.mockResolvedValue({
        ownerId: asset.ownerId,
        checksum: asset.checksum,
        type: AssetType.Image,
        livePhotoVideoId: null,
        originalPath: '/photos/image.jpg',
        originalFileName: 'image.jpg',
        isOffline: false,
        exifImageWidth: 100,
        exifImageHeight: 100,
        orientation: null,
        projectionType: null,
        make: null,
        model: null,
      });
      mocks.assetEdit.replaceAll.mockResolvedValue([]);

      await sut.editAsset(auth, asset.id, { edits: [{ action: AssetEditAction.Rotate, parameters: { angle: 90 } }] });

      expectResourceEvents(mocks, { userIds: [auth.user.id], changed: [Resource.asset(asset)] });
    });

    it.each([
      { originalFileName: 'DXT00001.NEF', make: 'FUJIFILM', model: 'X-T5', isOffline: false },
      { originalFileName: 'DXT00001.RAF', make: 'FUJIFILM', model: 'X-T4', isOffline: false },
      { originalFileName: 'DXT00001.RAF', make: 'NIKON', model: 'X-T5', isOffline: false },
      { originalFileName: 'DXT00001.RAF', make: 'FUJIFILM', model: 'X-T5', isOffline: true },
    ])(
      'rejects Fuji development for unsupported source metadata',
      async ({ originalFileName, make, model, isOffline }) => {
        const asset = AssetFactory.from({ originalFileName, isOffline }).exif({ make, model }).build();
        mocks.access.asset.checkOwnerAccess.mockResolvedValue(new Set([asset.id]));
        mocks.asset.getById.mockResolvedValue(asset as never);
        mocks.asset.getForEdit.mockResolvedValue({
          ownerId: asset.ownerId,
          checksum: asset.checksum,
          type: asset.type,
          livePhotoVideoId: asset.livePhotoVideoId,
          originalPath: asset.originalPath,
          originalFileName: asset.originalFileName,
          isOffline,
          exifImageWidth: asset.exifInfo.exifImageWidth,
          exifImageHeight: asset.exifInfo.exifImageHeight,
          orientation: asset.exifInfo.orientation,
          projectionType: asset.exifInfo.projectionType,
          make,
          model,
        });
        process.env.IMMICH_FUJI_RENDERER_ENABLED = 'true';
        process.env.IMMICH_FUJI_RENDERER_URL = 'http://fuji-renderer:8000';

        try {
          await expect(
            sut.editAsset(authStub.admin, asset.id, {
              edits: [{ action: AssetEditAction.FujiDevelop, parameters: fujiDevelopParameters }],
            }),
          ).rejects.toBeInstanceOf(BadRequestException);
          expect(mocks.assetEdit.replaceAll).not.toHaveBeenCalled();
        } finally {
          delete process.env.IMMICH_FUJI_RENDERER_ENABLED;
          delete process.env.IMMICH_FUJI_RENDERER_URL;
        }
      },
    );

    it.each(['X-T5', 'X100VI'])(
      'stages a dedicated edit JPEG request without writing edits to the online %s RAF',
      async (model) => {
        const asset = AssetFactory.from({ originalFileName: 'DXT00001.RAF' }).exif({ make: 'FUJIFILM', model }).build();
        const edit = { action: AssetEditAction.FujiDevelop, parameters: fujiDevelopParameters } as const;
        const editAssetId = newUuid();
        const pendingEdits = [{ id: newUuid(), ...edit }];
        const revision = getAssetEditRevision(pendingEdits);
        mocks.access.asset.checkOwnerAccess.mockResolvedValue(new Set([asset.id]));
        mocks.asset.getById.mockResolvedValue(asset as never);
        mocks.asset.getForEdit.mockResolvedValue({
          ownerId: asset.ownerId,
          checksum: asset.checksum,
          type: asset.type,
          livePhotoVideoId: asset.livePhotoVideoId,
          originalPath: asset.originalPath,
          originalFileName: asset.originalFileName,
          isOffline: false,
          exifImageWidth: asset.exifInfo.exifImageWidth,
          exifImageHeight: asset.exifInfo.exifImageHeight,
          orientation: asset.exifInfo.orientation,
          projectionType: asset.exifInfo.projectionType,
          make: asset.exifInfo.make,
          model: asset.exifInfo.model,
        });
        mocks.assetEdit.getAll.mockResolvedValue([]);
        mocks.crypto.randomUUID.mockReturnValueOnce(pendingEdits[0].id).mockReturnValueOnce(editAssetId);
        mocks.asset.requestFujiEdit.mockResolvedValue({
          sourceAssetId: asset.id,
          editAssetId,
          pendingEdits,
          requestedRevision: revision,
          publishedRevision: null,
          status: 'pending',
          lastError: null,
          updateId: newUuid(),
          createdAt: new Date(),
          updatedAt: new Date(),
        });
        process.env.IMMICH_FUJI_RENDERER_ENABLED = 'true';
        process.env.IMMICH_FUJI_RENDERER_URL = 'http://fuji-renderer:8000';

        try {
          await expect(sut.editAsset(authStub.admin, asset.id, { edits: [edit] })).resolves.toEqual({
            assetId: editAssetId,
            edits: pendingEdits,
          });
          expect(mocks.asset.requestFujiEdit).toHaveBeenCalledWith({
            sourceAssetId: asset.id,
            proposedEditAssetId: editAssetId,
            pendingEdits,
            requestedRevision: revision,
          });
          expect(mocks.assetEdit.replaceAll).not.toHaveBeenCalled();
          expect(mocks.job.queue).toHaveBeenCalledWith({
            name: JobName.AssetEditThumbnailGeneration,
            data: { id: editAssetId, fujiSourceId: asset.id, revision, cleanupFuji: true },
          });
        } finally {
          delete process.env.IMMICH_FUJI_RENDERER_ENABLED;
          delete process.env.IMMICH_FUJI_RENDERER_URL;
        }
      },
    );

    it('targets the RAW when Fuji development is applied from another member of its stack', async () => {
      const stackId = newUuid();
      const viewedJpeg = AssetFactory.from({ originalFileName: 'DXT00001.JPG', stackId }).exif().build();
      const source = AssetFactory.from({ originalFileName: 'DXT00001.RAF', ownerId: viewedJpeg.ownerId, stackId })
        .exif({ make: 'FUJIFILM', model: 'X-T5' })
        .build();
      const editAssetId = newUuid();
      const requestedEdit = { action: AssetEditAction.FujiDevelop, parameters: fujiDevelopParameters } as const;
      const pendingEdits = [{ id: newUuid(), ...requestedEdit }];
      const requestedRevision = getAssetEditRevision(pendingEdits);

      mocks.access.asset.checkOwnerAccess
        .mockResolvedValueOnce(new Set([viewedJpeg.id]))
        .mockResolvedValueOnce(new Set([source.id]));
      mocks.asset.getFujiEditByEditAssetId.mockResolvedValue(undefined);
      mocks.asset.getById.mockResolvedValue({
        ...viewedJpeg,
        stack: {
          id: stackId,
          ownerId: viewedJpeg.ownerId,
          primaryAssetId: viewedJpeg.id,
          createdAt: new Date(),
          updatedAt: new Date(),
          updateId: newUuid(),
          assets: [viewedJpeg, source],
        },
      } as never);
      mocks.asset.getForEdit.mockImplementation((id) => {
        const candidate = id === source.id ? source : viewedJpeg;
        return Promise.resolve({
          ownerId: candidate.ownerId,
          checksum: candidate.checksum,
          type: candidate.type,
          livePhotoVideoId: candidate.livePhotoVideoId,
          originalPath: candidate.originalPath,
          originalFileName: candidate.originalFileName,
          isOffline: false,
          exifImageWidth: candidate.exifInfo.exifImageWidth,
          exifImageHeight: candidate.exifInfo.exifImageHeight,
          orientation: candidate.exifInfo.orientation,
          projectionType: candidate.exifInfo.projectionType,
          make: candidate.exifInfo.make,
          model: candidate.exifInfo.model,
        });
      });
      mocks.crypto.randomUUID.mockReturnValueOnce(pendingEdits[0].id).mockReturnValueOnce(editAssetId);
      mocks.asset.requestFujiEdit.mockResolvedValue({
        sourceAssetId: source.id,
        editAssetId,
        pendingEdits,
        requestedRevision,
        publishedRevision: null,
        status: 'pending',
        lastError: null,
        updateId: newUuid(),
        createdAt: new Date(),
        updatedAt: new Date(),
      });
      process.env.IMMICH_FUJI_RENDERER_ENABLED = 'true';
      process.env.IMMICH_FUJI_RENDERER_URL = 'http://fuji-renderer:8000';

      try {
        await expect(sut.editAsset(authStub.admin, viewedJpeg.id, { edits: [requestedEdit] })).resolves.toEqual({
          assetId: editAssetId,
          edits: pendingEdits,
        });

        expect(mocks.asset.requestFujiEdit).toHaveBeenCalledWith({
          sourceAssetId: source.id,
          proposedEditAssetId: editAssetId,
          pendingEdits,
          requestedRevision,
        });
        expect(mocks.assetEdit.replaceAll).not.toHaveBeenCalled();
        expect(mocks.job.queue).toHaveBeenCalledWith({
          name: JobName.AssetEditThumbnailGeneration,
          data: { id: editAssetId, fujiSourceId: source.id, revision: requestedRevision, cleanupFuji: true },
        });
      } finally {
        delete process.env.IMMICH_FUJI_RENDERER_ENABLED;
        delete process.env.IMMICH_FUJI_RENDERER_URL;
      }
    });

    it('refuses to guess when a non-RAW stack member has multiple supported RAW sources', async () => {
      const stackId = newUuid();
      const viewedJpeg = AssetFactory.from({ originalFileName: 'DXT00001.JPG', stackId }).exif().build();
      const rawAssets = ['DXT00001.RAF', 'DXT00001-2.RAF'].map((originalFileName) =>
        AssetFactory.from({ originalFileName, ownerId: viewedJpeg.ownerId, stackId })
          .exif({ make: 'FUJIFILM', model: 'X-T5' })
          .build(),
      );

      mocks.access.asset.checkOwnerAccess.mockResolvedValue(new Set([viewedJpeg.id]));
      mocks.asset.getFujiEditByEditAssetId.mockResolvedValue(undefined);
      mocks.asset.getById.mockResolvedValue({
        ...viewedJpeg,
        stack: {
          id: stackId,
          ownerId: viewedJpeg.ownerId,
          primaryAssetId: viewedJpeg.id,
          createdAt: new Date(),
          updatedAt: new Date(),
          updateId: newUuid(),
          assets: [viewedJpeg, ...rawAssets],
        },
      } as never);
      mocks.asset.getForEdit.mockImplementation((id) => {
        const candidate = rawAssets.find((asset) => asset.id === id) ?? viewedJpeg;
        return Promise.resolve({
          ownerId: candidate.ownerId,
          checksum: candidate.checksum,
          type: candidate.type,
          livePhotoVideoId: candidate.livePhotoVideoId,
          originalPath: candidate.originalPath,
          originalFileName: candidate.originalFileName,
          isOffline: false,
          exifImageWidth: candidate.exifInfo.exifImageWidth,
          exifImageHeight: candidate.exifInfo.exifImageHeight,
          orientation: candidate.exifInfo.orientation,
          projectionType: candidate.exifInfo.projectionType,
          make: candidate.exifInfo.make,
          model: candidate.exifInfo.model,
        });
      });
      process.env.IMMICH_FUJI_RENDERER_ENABLED = 'true';
      process.env.IMMICH_FUJI_RENDERER_URL = 'http://fuji-renderer:8000';

      try {
        await expect(
          sut.editAsset(authStub.admin, viewedJpeg.id, {
            edits: [{ action: AssetEditAction.FujiDevelop, parameters: fujiDevelopParameters }],
          }),
        ).rejects.toBeInstanceOf(BadRequestException);
        expect(mocks.asset.requestFujiEdit).not.toHaveBeenCalled();
        expect(mocks.assetEdit.replaceAll).not.toHaveBeenCalled();
        expect(mocks.job.queue).not.toHaveBeenCalled();
      } finally {
        delete process.env.IMMICH_FUJI_RENDERER_ENABLED;
        delete process.env.IMMICH_FUJI_RENDERER_URL;
      }
    });

    it('stages a Fuji rerender without replacing the JPEG recipe that is currently published', async () => {
      const source = AssetFactory.from({ originalFileName: 'DXT00001.RAF' })
        .exif({ make: 'FUJIFILM', model: 'X-T5' })
        .build();
      const editAssetId = newUuid();
      const publishedEdits: PersistedAssetEditActionItem[] = [
        {
          id: newUuid(),
          action: AssetEditAction.FujiDevelop,
          parameters: fujiDevelopParameters,
        },
      ];
      const requestedEdit = {
        action: AssetEditAction.FujiDevelop,
        parameters: { ...fujiDevelopParameters, profileSlug: FujiProfileSlug.RealaAceV2 },
      } as const;
      const pendingEdits = [{ id: newUuid(), ...requestedEdit }];
      const requestedRevision = getAssetEditRevision(pendingEdits);

      mocks.access.asset.checkOwnerAccess
        .mockResolvedValueOnce(new Set([editAssetId]))
        .mockResolvedValueOnce(new Set([source.id]));
      mocks.asset.getFujiEditByEditAssetId.mockResolvedValue({
        sourceAssetId: source.id,
        editAssetId,
        pendingEdits: null,
        requestedRevision: null,
        publishedRevision: getAssetEditRevision(publishedEdits),
        status: 'ready',
        lastError: null,
        updateId: newUuid(),
        createdAt: new Date(),
        updatedAt: new Date(),
      });
      mocks.asset.getForEdit.mockResolvedValue({
        ownerId: source.ownerId,
        checksum: source.checksum,
        type: source.type,
        livePhotoVideoId: source.livePhotoVideoId,
        originalPath: source.originalPath,
        originalFileName: source.originalFileName,
        isOffline: false,
        exifImageWidth: source.exifInfo.exifImageWidth,
        exifImageHeight: source.exifInfo.exifImageHeight,
        orientation: source.exifInfo.orientation,
        projectionType: source.exifInfo.projectionType,
        make: source.exifInfo.make,
        model: source.exifInfo.model,
      });
      mocks.assetEdit.getAll.mockResolvedValue(publishedEdits);
      mocks.crypto.randomUUID.mockReturnValueOnce(pendingEdits[0].id).mockReturnValueOnce(editAssetId);
      mocks.asset.requestFujiEdit.mockResolvedValue({
        sourceAssetId: source.id,
        editAssetId,
        pendingEdits,
        requestedRevision,
        publishedRevision: getAssetEditRevision(publishedEdits),
        status: 'pending',
        lastError: null,
        updateId: newUuid(),
        createdAt: new Date(),
        updatedAt: new Date(),
      });
      process.env.IMMICH_FUJI_RENDERER_ENABLED = 'true';
      process.env.IMMICH_FUJI_RENDERER_URL = 'http://fuji-renderer:8000';

      try {
        await expect(sut.editAsset(authStub.admin, editAssetId, { edits: [requestedEdit] })).resolves.toEqual({
          assetId: editAssetId,
          edits: pendingEdits,
        });

        expect(mocks.asset.requestFujiEdit).toHaveBeenCalledWith({
          sourceAssetId: source.id,
          proposedEditAssetId: editAssetId,
          pendingEdits,
          requestedRevision,
        });
        expect(mocks.assetEdit.replaceAll).not.toHaveBeenCalled();
        expect(mocks.job.queue).toHaveBeenCalledWith({
          name: JobName.AssetEditThumbnailGeneration,
          data: { id: editAssetId, fujiSourceId: source.id, revision: requestedRevision, cleanupFuji: true },
        });
      } finally {
        delete process.env.IMMICH_FUJI_RENDERER_ENABLED;
        delete process.env.IMMICH_FUJI_RENDERER_URL;
      }
    });

    it('keeps Fuji cleanup enabled when replacing Fuji development with standard edits', async () => {
      const asset = AssetFactory.from({ originalFileName: 'DXT00001.RAF' })
        .exif({ make: 'FUJIFILM', model: 'X-T5' })
        .build();
      const replacement = { id: newUuid(), action: AssetEditAction.Rotate, parameters: { angle: 90 } } as const;
      mocks.access.asset.checkOwnerAccess.mockResolvedValue(new Set([asset.id]));
      mocks.asset.getForEdit.mockResolvedValue({
        ownerId: asset.ownerId,
        checksum: asset.checksum,
        type: asset.type,
        livePhotoVideoId: asset.livePhotoVideoId,
        originalPath: asset.originalPath,
        originalFileName: asset.originalFileName,
        isOffline: false,
        exifImageWidth: asset.exifInfo.exifImageWidth,
        exifImageHeight: asset.exifInfo.exifImageHeight,
        orientation: asset.exifInfo.orientation,
        projectionType: asset.exifInfo.projectionType,
        make: asset.exifInfo.make,
        model: asset.exifInfo.model,
      });
      mocks.assetEdit.getAll.mockResolvedValue([
        { id: newUuid(), action: AssetEditAction.FujiDevelop, parameters: fujiDevelopParameters },
      ]);
      mocks.assetEdit.replaceAll.mockResolvedValue([replacement]);
      process.env.IMMICH_FUJI_RENDERER_ENABLED = 'true';
      process.env.IMMICH_FUJI_RENDERER_URL = 'http://fuji-renderer:8000';

      try {
        await expect(
          sut.editAsset(authStub.admin, asset.id, {
            edits: [{ action: replacement.action, parameters: replacement.parameters }],
          }),
        ).resolves.toEqual({ assetId: asset.id, edits: [replacement] });
        expect(mocks.job.queue).toHaveBeenCalledWith({
          name: JobName.AssetEditThumbnailGeneration,
          data: { id: asset.id, revision: getAssetEditRevision([replacement]), cleanupFuji: true },
        });
      } finally {
        delete process.env.IMMICH_FUJI_RENDERER_ENABLED;
        delete process.env.IMMICH_FUJI_RENDERER_URL;
      }
    });

    it('does not persist Fuji development when the optional renderer is disabled', async () => {
      delete process.env.IMMICH_FUJI_RENDERER_ENABLED;
      delete process.env.IMMICH_FUJI_RENDERER_URL;
      const asset = AssetFactory.from({ originalFileName: 'DXT00001.RAF' })
        .exif({ make: 'FUJIFILM', model: 'X-T5' })
        .build();
      mocks.access.asset.checkOwnerAccess.mockResolvedValue(new Set([asset.id]));
      mocks.asset.getForEdit.mockResolvedValue({
        ownerId: asset.ownerId,
        checksum: asset.checksum,
        type: asset.type,
        livePhotoVideoId: asset.livePhotoVideoId,
        originalPath: asset.originalPath,
        originalFileName: asset.originalFileName,
        isOffline: false,
        exifImageWidth: asset.exifInfo.exifImageWidth,
        exifImageHeight: asset.exifInfo.exifImageHeight,
        orientation: asset.exifInfo.orientation,
        projectionType: asset.exifInfo.projectionType,
        make: asset.exifInfo.make,
        model: asset.exifInfo.model,
      });
      mocks.assetEdit.getAll.mockResolvedValue([]);

      await expect(
        sut.editAsset(authStub.admin, asset.id, {
          edits: [{ action: AssetEditAction.FujiDevelop, parameters: fujiDevelopParameters }],
        }),
      ).rejects.toBeInstanceOf(ServiceUnavailableException);
      expect(mocks.assetEdit.replaceAll).not.toHaveBeenCalled();
    });
  });

  describe('prepareFujiAsset', () => {
    it('warms the exact display-scale source without publishing an asset', async () => {
      const asset = arrangeFujiPreviewSource(mocks);
      const prepared = {
        cacheKey: 'b'.repeat(64),
        state: 'ready' as const,
        cameraModel: 'X-T5' as const,
        width: 1449,
        height: 966,
        cacheHit: false,
        elapsedMs: 123,
      };
      mocks.media.prepareFujiPreview.mockResolvedValue(prepared);
      enableFujiRendererForTest();
      const cancellation = new AbortController().signal;

      try {
        await expect(sut.prepareFujiAsset(authStub.admin, asset.id, cancellation)).resolves.toEqual(prepared);
        expect(mocks.media.prepareFujiPreview).toHaveBeenCalledWith(
          {
            sourceId: asset.id,
            inputPath: asset.originalPath,
            sourceChecksum: asset.checksum.toString('hex'),
            maxLongEdge: 1449,
          },
          cancellation,
        );
        expect(mocks.asset.requestFujiEdit).not.toHaveBeenCalled();
        expect(mocks.asset.reserveFujiRenderOutputs).not.toHaveBeenCalled();
        expect(mocks.assetEdit.replaceAll).not.toHaveBeenCalled();
        expect(mocks.job.queue).not.toHaveBeenCalled();
        expect(mocks.event.emit).not.toHaveBeenCalled();
      } finally {
        disableFujiRendererForTest();
      }
    });
  });

  describe('previewFujiAsset', () => {
    it('renders a stable non-publishing preview from the immutable RAW', async () => {
      const asset = arrangeFujiPreviewSource(mocks);
      const requestId = newUuid();
      const recipeRevision = 'a'.repeat(64);
      const jpeg = Buffer.from([0xff, 0xd8, 0x00, 0xff, 0xd9]);
      const edits = [
        { action: AssetEditAction.FujiDevelop, parameters: { ...fujiDevelopParameters, highlights: -30 } },
        { action: AssetEditAction.Rotate, parameters: { angle: 90 } },
      ] as const;
      mocks.crypto.randomUUID.mockReturnValue(requestId);
      mocks.crypto.hashSha256.mockReturnValue(Buffer.from(recipeRevision, 'hex'));
      mocks.media.renderFujiPreview.mockResolvedValue({
        data: jpeg,
        requestId,
        recipeRevision,
        width: 960,
        height: 1440,
      });
      enableFujiRendererForTest();
      const cancellation = new AbortController().signal;

      try {
        await expect(
          sut.previewFujiAsset(authStub.admin, asset.id, { edits: [...edits] }, cancellation),
        ).resolves.toEqual({
          data: jpeg,
          requestId,
          recipeRevision,
          width: 960,
          height: 1440,
        });
        expect(mocks.media.renderFujiPreview).toHaveBeenCalledWith(
          {
            requestId,
            sourceId: asset.id,
            inputPath: asset.originalPath,
            sourceChecksum: asset.checksum.toString('hex'),
            recipeRevision,
            profileSlug: FujiProfileSlug.NostalgicNeg,
            renderScale: 0.1875,
            settings: {
              exposure: 0,
              contrast: 0,
              highlights: -30,
              shadows: 0,
              whites: 0,
              blacks: 0,
              temperature: null,
              tint: null,
              vibrance: 0,
              saturation: 0,
            },
            spatialEdits: [{ action: AssetEditAction.Rotate, parameters: { angle: 90 } }],
            image: { format: 'jpeg', quality: 85, size: 1440 },
          },
          cancellation,
        );
        expect(mocks.asset.requestFujiEdit).not.toHaveBeenCalled();
        expect(mocks.asset.reserveFujiRenderOutputs).not.toHaveBeenCalled();
        expect(mocks.assetEdit.replaceAll).not.toHaveBeenCalled();
        expect(mocks.job.queue).not.toHaveBeenCalled();
        expect(mocks.event.emit).not.toHaveBeenCalled();
      } finally {
        disableFujiRendererForTest();
      }
    });

    it('rejects a preview without Fuji development before contacting the renderer', async () => {
      enableFujiRendererForTest();
      const assetId = newUuid();
      mocks.access.asset.checkOwnerAccess.mockResolvedValue(new Set([assetId]));
      try {
        await expect(
          sut.previewFujiAsset(authStub.admin, assetId, {
            edits: [{ action: AssetEditAction.Rotate, parameters: { angle: 90 } }],
          }),
        ).rejects.toBeInstanceOf(BadRequestException);
        expect(mocks.media.renderFujiPreview).not.toHaveBeenCalled();
      } finally {
        disableFujiRendererForTest();
      }
    });

    it.each([
      { rendererError: new FujiRenderSupersededError(), errorType: ConflictException, status: 409 },
      { rendererError: new FujiPreviewQueueFullError(), errorType: HttpException, status: 429 },
    ])('maps sidecar preview scheduling failures to HTTP status', async ({ rendererError, errorType, status }) => {
      const asset = arrangeFujiPreviewSource(mocks);
      mocks.crypto.randomUUID.mockReturnValue(newUuid());
      mocks.crypto.hashSha256.mockReturnValue(Buffer.alloc(32, 1));
      mocks.media.renderFujiPreview.mockRejectedValue(rendererError);
      enableFujiRendererForTest();

      try {
        const promise = sut.previewFujiAsset(authStub.admin, asset.id, {
          edits: [{ action: AssetEditAction.FujiDevelop, parameters: fujiDevelopParameters }],
        });
        const error = (await promise.catch((error: unknown) => error)) as HttpException;
        expect(error).toBeInstanceOf(errorType);
        expect(error.getStatus()).toBe(status);
      } finally {
        disableFujiRendererForTest();
      }
    });
  });

  describe('removeAssetEdits', () => {
    it('clears Fuji development while the optional renderer is disabled', async () => {
      delete process.env.IMMICH_FUJI_RENDERER_ENABLED;
      delete process.env.IMMICH_FUJI_RENDERER_URL;
      const asset = AssetFactory.from()
        .edit({ action: AssetEditAction.FujiDevelop, parameters: fujiDevelopParameters })
        .build();
      mocks.access.asset.checkOwnerAccess.mockResolvedValue(new Set([asset.id]));
      mocks.asset.getById.mockResolvedValue(getForAsset(asset));
      mocks.assetEdit.getAll.mockResolvedValue(asset.edits);
      mocks.assetEdit.replaceAll.mockResolvedValue([]);

      await expect(sut.removeAssetEdits(authStub.admin, asset.id)).resolves.toBeUndefined();

      expect(mocks.assetEdit.replaceAll).toHaveBeenCalledWith(asset.id, []);
      expect(mocks.job.queue).toHaveBeenCalledWith({
        name: JobName.AssetEditThumbnailGeneration,
        data: { id: asset.id, revision: getAssetEditRevision([]), cleanupFuji: true },
      });
    });
  });
});
