import { Kysely } from 'kysely';
import {
  AssetEditAction,
  FujiDevelopProcessModel,
  FujiProfileSlug,
  type PersistedAssetEditActionItem,
} from 'src/dtos/editing.dto';
import { AssetFileType, AssetOrder, AssetVisibility } from 'src/enum';
import { AssetRepository } from 'src/repositories/asset.repository';
import { LoggingRepository } from 'src/repositories/logging.repository';
import { DB } from 'src/schema';
import { BaseService } from 'src/services/base.service';
import { getAssetEditRevision } from 'src/utils/editor';
import { newMediumService } from 'test/medium.factory';
import { factory } from 'test/small.factory';
import { getKyselyDB } from 'test/utils';
import { vi } from 'vitest';

let defaultDatabase: Kysely<DB>;

const setup = (db?: Kysely<DB>) => {
  const { ctx } = newMediumService(BaseService, {
    database: db || defaultDatabase,
    real: [],
    mock: [LoggingRepository],
  });
  return { ctx, sut: ctx.get(AssetRepository) };
};

beforeAll(async () => {
  defaultDatabase = await getKyselyDB();
});

describe(AssetRepository.name, () => {
  describe('Fuji edited derivative commit and cleanup', () => {
    it('releases reserved outputs without changing asset files when the edit snapshot is stale', async () => {
      const { ctx, sut } = setup();
      const { user } = await ctx.newUser();
      const { asset } = await ctx.newAsset({ ownerId: user.id });
      const { edits: staleEdits } = await ctx.newEdits(asset.id, {
        edits: [{ action: AssetEditAction.Rotate, parameters: { angle: 90 } }],
      });
      const candidatePath = `/data/thumbs/${asset.id}_preview_fuji_${'a'.repeat(64)}_edited.jpeg`;
      await sut.reserveFujiRenderOutputs(asset.id, [candidatePath], new Date(Date.now() + 60_000));
      await ctx.newEdits(asset.id, {
        edits: [{ action: AssetEditAction.Rotate, parameters: { angle: 180 } }],
      });

      await expect(
        sut.commitEditedFilesIfCurrent({
          assetId: asset.id,
          expectedEditIds: staleEdits.map(({ id }) => id),
          files: [
            {
              assetId: asset.id,
              type: AssetFileType.Preview,
              path: candidatePath,
              isEdited: true,
              isProgressive: false,
              isTransparent: false,
            },
          ],
          reservedFujiPaths: [candidatePath],
          deleteLegacyWithFujiRenderer: true,
          thumbhash: factory.buffer(),
          width: 100,
          height: 100,
        }),
      ).resolves.toMatchObject({ committed: false, fujiCleanupPending: true });

      await expect(
        ctx.database
          .selectFrom('asset_file')
          .select('path')
          .where('assetId', '=', asset.id)
          .where('isEdited', '=', true)
          .execute(),
      ).resolves.toEqual([]);
      const reservation = await ctx.database
        .selectFrom('fuji_cleanup_outbox')
        .select(['path', 'availableAt'])
        .where('path', '=', candidatePath)
        .executeTakeFirstOrThrow();
      expect(reservation.path).toBe(candidatePath);
      expect(reservation.availableAt.getTime()).toBeLessThanOrEqual(Date.now());
    });

    it('atomically swaps the current edited file and moves the old Fuji path to the outbox', async () => {
      const { ctx, sut } = setup();
      const { user } = await ctx.newUser();
      const { asset } = await ctx.newAsset({ ownerId: user.id });
      const { edits } = await ctx.newEdits(asset.id, {
        edits: [{ action: AssetEditAction.Rotate, parameters: { angle: 90 } }],
      });
      const oldPath = `/data/thumbs/${asset.id}_preview_fuji_${'a'.repeat(64)}_edited.jpeg`;
      const newPath = `/data/thumbs/${asset.id}_preview_fuji_${'b'.repeat(64)}_edited.jpeg`;
      await ctx.newAssetFile({
        assetId: asset.id,
        type: AssetFileType.Preview,
        path: oldPath,
        isEdited: true,
        isProgressive: false,
        isTransparent: false,
      });
      await sut.reserveFujiRenderOutputs(asset.id, [newPath], new Date(Date.now() + 60_000));

      await expect(
        sut.commitEditedFilesIfCurrent({
          assetId: asset.id,
          expectedEditIds: edits.map(({ id }) => id),
          files: [
            {
              assetId: asset.id,
              type: AssetFileType.Preview,
              path: newPath,
              isEdited: true,
              isProgressive: false,
              isTransparent: false,
            },
          ],
          reservedFujiPaths: [newPath],
          deleteLegacyWithFujiRenderer: true,
          thumbhash: factory.buffer(),
          width: 100,
          height: 100,
        }),
      ).resolves.toMatchObject({ committed: true, fujiCleanupPending: true });

      await expect(
        ctx.database
          .selectFrom('asset_file')
          .select('path')
          .where('assetId', '=', asset.id)
          .where('isEdited', '=', true)
          .executeTakeFirstOrThrow(),
      ).resolves.toEqual({ path: newPath });
      await expect(
        ctx.database.selectFrom('fuji_cleanup_outbox').select('path').where('assetId', '=', asset.id).execute(),
      ).resolves.toEqual([{ path: oldPath }]);
    });

    it('retains failed cleanup rows and never sends referenced paths to the sidecar', async () => {
      const { ctx, sut } = setup();
      const { user } = await ctx.newUser();
      const { asset } = await ctx.newAsset({ ownerId: user.id });
      const failedPath = `/data/thumbs/${asset.id}_preview_fuji_${'a'.repeat(64)}_edited.jpeg`;
      await sut.reserveFujiRenderOutputs(asset.id, [failedPath], new Date(0));
      await expect(sut.drainFujiCleanup(() => Promise.reject(new Error('sidecar unavailable')))).rejects.toThrow(
        'sidecar unavailable',
      );
      await expect(
        ctx.database.selectFrom('fuji_cleanup_outbox').select('path').where('path', '=', failedPath).execute(),
      ).resolves.toEqual([{ path: failedPath }]);

      const referencedPath = `/data/thumbs/${asset.id}_thumbnail_fuji_${'b'.repeat(64)}_edited.webp`;
      await ctx.newAssetFile({
        assetId: asset.id,
        type: AssetFileType.Thumbnail,
        path: referencedPath,
        isEdited: true,
        isProgressive: false,
        isTransparent: false,
      });
      await sut.reserveFujiRenderOutputs(asset.id, [referencedPath], new Date(0));
      const cleanup = vi.fn().mockResolvedValue(undefined);
      await sut.drainFujiCleanup(cleanup);
      expect(cleanup).toHaveBeenCalledTimes(1);
      expect(cleanup.mock.calls[0][0]).toContain(failedPath);
      expect(cleanup.mock.calls[0][0]).not.toContain(referencedPath);
      await expect(
        ctx.database.selectFrom('fuji_cleanup_outbox').select('path').where('path', '=', referencedPath).execute(),
      ).resolves.toEqual([]);
    });

    it('persists the canonical film mode when first publishing a dedicated Fuji JPEG', async () => {
      const { ctx, sut } = setup();
      const { user } = await ctx.newUser();
      const { asset: source } = await ctx.newAsset({ ownerId: user.id, originalFileName: 'DXT00001.RAF' });
      const editAssetId = factory.uuid();
      const pendingEdits: PersistedAssetEditActionItem[] = [
        {
          id: factory.uuid(),
          action: AssetEditAction.FujiDevelop,
          parameters: {
            profileSlug: FujiProfileSlug.AcrosRFilter,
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
          },
        },
      ];
      const revision = getAssetEditRevision(pendingEdits);
      await ctx.database
        .insertInto('fuji_edit_asset')
        .values({
          sourceAssetId: source.id,
          editAssetId,
          pendingEdits,
          requestedRevision: revision,
          publishedRevision: null,
          status: 'pending',
          lastError: null,
        })
        .execute();

      const pathFor = (type: AssetFileType) => `/data/thumbs/${editAssetId}_${type}_fuji_${revision}_edited.jpeg`;
      const files = [AssetFileType.FullSize, AssetFileType.Preview, AssetFileType.Thumbnail].map((type) => ({
        assetId: editAssetId,
        type,
        path: pathFor(type),
        isEdited: true,
        isProgressive: false,
        isTransparent: false,
      }));
      const reservedFujiPaths = files.map(({ path }) => path);
      await sut.reserveFujiRenderOutputs(editAssetId, reservedFujiPaths, new Date(Date.now() + 60_000));

      await expect(
        sut.publishFujiEditIfCurrent({
          sourceAssetId: source.id,
          editAssetId,
          expectedRevision: revision,
          originalFileName: 'DXT00001.fuji-edit.jpg',
          fileSizeInByte: 12_345,
          checksum: Buffer.from('new dedicated Fuji JPEG checksum'),
          files,
          reservedFujiPaths,
          thumbhash: factory.buffer(),
          filmMode: 'ACROS+R Filter',
          width: 100,
          height: 100,
        }),
      ).resolves.toMatchObject({ committed: true });

      await expect(
        ctx.database
          .selectFrom('asset_exif')
          .select('filmMode')
          .where('assetId', '=', editAssetId)
          .executeTakeFirstOrThrow(),
      ).resolves.toEqual({ filmMode: 'ACROS+R Filter' });
    });

    it('dissolves an old stack that would have one member after moving a dedicated Fuji JPEG', async () => {
      const { ctx, sut } = setup();
      const { user } = await ctx.newUser();
      const { asset: source } = await ctx.newAsset({ ownerId: user.id, originalFileName: 'DXT00001.RAF' });
      const { asset: currentSibling } = await ctx.newAsset({ ownerId: user.id });
      const { asset: oldPrimary } = await ctx.newAsset({ ownerId: user.id });
      const editAssetId = factory.uuid();
      const oldRevision = 'a'.repeat(64);
      const oldFullSizePath = `/data/thumbs/${editAssetId}_fullsize_edited.jpeg`;
      await ctx.newAsset({
        id: editAssetId,
        ownerId: user.id,
        originalFileName: 'DXT00001.fuji-edit.jpg',
        originalPath: oldFullSizePath,
      });
      const { stack: oldStack } = await ctx.newStack({ ownerId: user.id }, [oldPrimary.id, editAssetId]);
      const { stack: currentStack } = await ctx.newStack({ ownerId: user.id }, [source.id, currentSibling.id]);

      const pendingEdits: PersistedAssetEditActionItem[] = [
        {
          id: factory.uuid(),
          action: AssetEditAction.FujiDevelop,
          parameters: {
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
          },
        },
      ];
      const revision = getAssetEditRevision(pendingEdits);
      await ctx.database
        .insertInto('fuji_edit_asset')
        .values({
          sourceAssetId: source.id,
          editAssetId,
          pendingEdits,
          requestedRevision: revision,
          publishedRevision: oldRevision,
          status: 'pending',
          lastError: null,
        })
        .execute();

      const pathFor = (type: AssetFileType) => `/data/thumbs/${editAssetId}_${type}_fuji_${revision}_edited.jpeg`;
      const files = [AssetFileType.FullSize, AssetFileType.Preview, AssetFileType.Thumbnail].map((type) => ({
        assetId: editAssetId,
        type,
        path: pathFor(type),
        isEdited: true,
        isProgressive: false,
        isTransparent: false,
      }));
      const reservedFujiPaths = files.map(({ path }) => path);
      await sut.reserveFujiRenderOutputs(editAssetId, reservedFujiPaths, new Date(Date.now() + 60_000));

      await expect(
        sut.publishFujiEditIfCurrent({
          sourceAssetId: source.id,
          editAssetId,
          expectedRevision: revision,
          originalFileName: 'DXT00001.fuji-edit.jpg',
          fileSizeInByte: 12_345,
          checksum: Buffer.from('new dedicated Fuji JPEG checksum'),
          files,
          reservedFujiPaths,
          thumbhash: factory.buffer(),
          filmMode: 'Nostalgic Neg.',
          width: 100,
          height: 100,
        }),
      ).resolves.toMatchObject({
        committed: true,
        stackId: currentStack.id,
        standardPathsToDelete: [],
        fujiCleanupPending: true,
      });

      await expect(
        ctx.database.selectFrom('stack').select('id').where('id', '=', oldStack.id).executeTakeFirst(),
      ).resolves.toBeUndefined();
      await expect(
        ctx.database.selectFrom('asset').select('stackId').where('id', '=', oldPrimary.id).executeTakeFirstOrThrow(),
      ).resolves.toEqual({ stackId: null });
      await expect(
        ctx.database.selectFrom('asset').select('stackId').where('id', '=', editAssetId).executeTakeFirstOrThrow(),
      ).resolves.toEqual({ stackId: currentStack.id });
      await expect(
        ctx.database
          .selectFrom('asset_exif')
          .select('filmMode')
          .where('assetId', '=', editAssetId)
          .executeTakeFirstOrThrow(),
      ).resolves.toEqual({ filmMode: 'Nostalgic Neg.' });
      await expect(
        ctx.database
          .selectFrom('fuji_cleanup_outbox')
          .select('path')
          .where('path', '=', oldFullSizePath)
          .executeTakeFirstOrThrow(),
      ).resolves.toEqual({ path: oldFullSizePath });
    });
  });

  describe('getTimeBucket', () => {
    describe('stack favorites', () => {
      it.each<{
        name: string;
        primaryFavorite?: boolean;
        childFavorite: boolean;
        included: boolean;
        deletedAt?: Date;
        visibility?: AssetVisibility;
      }>([
        { name: 'only a child is favorite', primaryFavorite: false, childFavorite: true, included: true },
        { name: 'only the primary is favorite', primaryFavorite: true, childFavorite: false, included: true },
        { name: 'both are favorite (count once)', primaryFavorite: true, childFavorite: true, included: true },
        { name: 'no favorites', primaryFavorite: false, childFavorite: false, included: false },
        { name: 'trashed child', childFavorite: true, deletedAt: new Date(), included: false },
        { name: 'locked child', childFavorite: true, visibility: AssetVisibility.Locked, included: false },
        { name: 'hidden child', childFavorite: true, visibility: AssetVisibility.Hidden, included: false },
        { name: 'archived child', childFavorite: true, visibility: AssetVisibility.Archive, included: true },
      ])(
        'uses any accessible favorite: $name',
        async ({ primaryFavorite = false, childFavorite, included, ...child }) => {
          const { ctx, sut } = setup();
          const { user } = await ctx.newUser();
          const auth = factory.auth({ user });
          const { asset: primary } = await ctx.newAsset({
            ownerId: user.id,
            isFavorite: primaryFavorite,
            localDateTime: new Date('2026-11-15'),
          });
          // A different month catches accidentally returning/counting the child
          // instead of the current stack cover.
          const { asset: member } = await ctx.newAsset({
            ownerId: user.id,
            isFavorite: childFavorite,
            localDateTime: new Date('2026-10-15'),
            deletedAt: child.deletedAt,
            visibility: child.visibility ?? AssetVisibility.Timeline,
          });
        await ctx.newExif({ assetId: primary.id, make: 'FUJIFILM' });
        await ctx.newExif({ assetId: member.id, make: 'FUJIFILM' });
          const { stack } = await ctx.newStack({ ownerId: user.id }, [primary.id, member.id]);
          // Stack creation excludes trashed members while merging, but accepts
          // explicitly supplied members; the timeline must still filter them.
          const options = { userIds: [user.id], withStacked: true, isFavorite: true };

          await expect(sut.getTimeBuckets(options)).resolves.toEqual(
            included ? [{ timeBucket: '2026-11-01', count: 1 }] : [],
          );
        const result = await sut.getTimeBucket('2026-11-01', options, auth);
        const bucket = JSON.parse(result.assets);
          expect(bucket.id).toEqual(included ? [primary.id] : []);
          expect(bucket.isFavorite).toEqual(included ? [primaryFavorite] : []);
          expect(bucket.stackIsFavorite).toEqual(included ? [true] : []);
          if (included) {
            expect(bucket.stack[0][0]).toBe(stack.id);
          }

          // The inverse filter must not also return a favorited stack.
          const nonFavorites = { ...options, isFavorite: false };
        const inverseResult = await sut.getTimeBucket('2026-11-01', nonFavorites, auth);
        const inverse = JSON.parse(inverseResult.assets);
          expect(inverse.id).toEqual(included ? [] : [primary.id]);
          await expect(sut.getTimeBuckets(nonFavorites)).resolves.toEqual(
            included ? [] : [{ timeBucket: '2026-11-01', count: 1 }],
          );
        },
      );

      it('keeps unstacked favorite filtering per-asset and standalone favorites unchanged', async () => {
        const { ctx, sut } = setup();
        const { user } = await ctx.newUser();
        const auth = factory.auth({ user });
        const create = async (isFavorite: boolean) => {
          const { asset } = await ctx.newAsset({ ownerId: user.id, isFavorite, localDateTime: new Date('2026-11-15') });
          await ctx.newExif({ assetId: asset.id, make: 'FUJIFILM' });
          return asset;
        };
        const primary = await create(false);
        const child = await create(true);
        const standalone = await create(true);
        await create(false);
        await ctx.newStack({ ownerId: user.id }, [primary.id, child.id]);
        const options = { userIds: [user.id], isFavorite: true };
        for (const withStacked of [false, true]) {
          const query = { ...options, withStacked };
          const result = await sut.getTimeBucket('2026-11-01', query, auth);
          const bucket = JSON.parse(result.assets);
          expect(bucket.id.toSorted()).toEqual([withStacked ? primary.id : child.id, standalone.id].toSorted());
          await expect(sut.getTimeBuckets(query)).resolves.toEqual([{ timeBucket: '2026-11-01', count: 2 }]);
        }
      });

      it('survives a primary change and disappears only when the last favorite is removed', async () => {
        const { ctx, sut } = setup();
        const { user } = await ctx.newUser();
        const auth = factory.auth({ user });
        const { asset: original } = await ctx.newAsset({
          ownerId: user.id,
          isFavorite: true,
          localDateTime: new Date('2026-11-15'),
        });
        const { asset: edit } = await ctx.newAsset({
          ownerId: user.id,
          isFavorite: false,
          localDateTime: new Date('2026-11-15'),
        });
        await ctx.newExif({ assetId: original.id, make: 'FUJIFILM' });
        await ctx.newExif({ assetId: edit.id, make: 'FUJIFILM' });
        const { stack } = await ctx.newStack({ ownerId: user.id }, [original.id, edit.id]);
        const options = { userIds: [user.id], isFavorite: true, withStacked: true };
        const ids = async () => {
          const result = await sut.getTimeBucket('2026-11-01', options, auth);
          return JSON.parse(result.assets).id;
        };
        expect(await ids()).toEqual([original.id]);
        await ctx.database.updateTable('stack').set({ primaryAssetId: edit.id }).where('id', '=', stack.id).execute();
        expect(await ids()).toEqual([edit.id]);
        await sut.update({ id: original.id, isFavorite: false });
        expect(await ids()).toEqual([]);
        await expect(sut.getTimeBuckets(options)).resolves.toEqual([]);
      });

      it('does not use favorites belonging to a different owner or visibility scope', async () => {
        const { ctx, sut } = setup();
        const { user } = await ctx.newUser();
        const { user: other } = await ctx.newUser();
        const auth = factory.auth({ user });
        const { asset: primary } = await ctx.newAsset({
          ownerId: user.id,
          isFavorite: false,
          localDateTime: new Date('2026-11-15'),
        });
        const { asset: foreign } = await ctx.newAsset({ ownerId: other.id, isFavorite: true });
        const { asset: archived } = await ctx.newAsset({
          ownerId: user.id,
          isFavorite: true,
          visibility: AssetVisibility.Archive,
        });
        await ctx.newExif({ assetId: primary.id, make: 'FUJIFILM' });
        await ctx.newStack({ ownerId: user.id }, [primary.id, foreign.id, archived.id]);
        const options = {
          userIds: [user.id],
          isFavorite: true,
          withStacked: true,
          visibility: AssetVisibility.Timeline,
        };
        await expect(sut.getTimeBuckets(options)).resolves.toEqual([]);
        const result = await sut.getTimeBucket('2026-11-01', options, auth);
        expect(JSON.parse(result.assets).id).toEqual([]);
      });

      it('does not expose other owners stack favorite metadata', async () => {
        const { ctx, sut } = setup();
        const { user } = await ctx.newUser();
        const { asset } = await ctx.newAsset({
          ownerId: user.id,
          isFavorite: true,
          localDateTime: new Date('2026-11-15'),
        });
        await ctx.newExif({ assetId: asset.id, make: 'FUJIFILM' });
        const result = await sut.getTimeBucket('2026-11-01', { userIds: [user.id], withStacked: true }, factory.auth());
        const bucket = JSON.parse(result.assets);
        expect(bucket.isFavorite).toEqual([false]);
        expect(bucket.stackIsFavorite).toEqual([false]);
      });
    });

    it('should order assets by local day first and fileCreatedAt within each day', async () => {
      const { ctx, sut } = setup();
      const { user } = await ctx.newUser();
      const auth = factory.auth({ user: { id: user.id } });

      const [{ asset: previousLocalDayAsset }, { asset: nextLocalDayEarlierAsset }, { asset: nextLocalDayLaterAsset }] =
        await Promise.all([
          ctx.newAsset({
            ownerId: user.id,
            fileCreatedAt: new Date('2026-03-09T00:30:00.000Z'),
            localDateTime: new Date('2026-03-08T22:30:00.000Z'),
          }),
          ctx.newAsset({
            ownerId: user.id,
            fileCreatedAt: new Date('2026-03-08T23:30:00.000Z'),
            localDateTime: new Date('2026-03-09T01:30:00.000Z'),
          }),
          ctx.newAsset({
            ownerId: user.id,
            fileCreatedAt: new Date('2026-03-08T23:45:00.000Z'),
            localDateTime: new Date('2026-03-09T01:45:00.000Z'),
          }),
        ]);

      await Promise.all([
        ctx.newExif({ assetId: previousLocalDayAsset.id, timeZone: 'UTC-2' }),
        ctx.newExif({ assetId: nextLocalDayEarlierAsset.id, timeZone: 'UTC+2' }),
        ctx.newExif({ assetId: nextLocalDayLaterAsset.id, timeZone: 'UTC+2' }),
      ]);

      const descendingBucket = await sut.getTimeBucket(
        '2026-03-01',
        { order: AssetOrder.Desc, userIds: [user.id], visibility: AssetVisibility.Timeline },
        auth,
      );
      expect(JSON.parse(descendingBucket.assets)).toEqual(
        expect.objectContaining({
          id: [nextLocalDayLaterAsset.id, nextLocalDayEarlierAsset.id, previousLocalDayAsset.id],
        }),
      );

      const ascendingBucket = await sut.getTimeBucket(
        '2026-03-01',
        { order: AssetOrder.Asc, userIds: [user.id], visibility: AssetVisibility.Timeline },
        auth,
      );
      expect(JSON.parse(ascendingBucket.assets)).toEqual(
        expect.objectContaining({
          id: [previousLocalDayAsset.id, nextLocalDayEarlierAsset.id, nextLocalDayLaterAsset.id],
        }),
      );
    });
  });

  describe('upsertExif', () => {
    it('should append to locked columns', async () => {
      const { ctx, sut } = setup();
      const { user } = await ctx.newUser();
      const { asset } = await ctx.newAsset({ ownerId: user.id });
      await ctx.newExif({
        assetId: asset.id,
        dateTimeOriginal: '2023-11-19T18:11:00',
        lockedProperties: ['dateTimeOriginal'],
      });

      await expect(
        ctx.database
          .selectFrom('asset_exif')
          .select('lockedProperties')
          .where('assetId', '=', asset.id)
          .executeTakeFirstOrThrow(),
      ).resolves.toEqual({ lockedProperties: ['dateTimeOriginal'] });

      await sut.upsertExif({
        exif: { assetId: asset.id, lockedProperties: ['description'] },
        lockedPropertiesBehavior: 'append',
      });

      await expect(
        ctx.database
          .selectFrom('asset_exif')
          .select('lockedProperties')
          .where('assetId', '=', asset.id)
          .executeTakeFirstOrThrow(),
      ).resolves.toEqual({ lockedProperties: ['description', 'dateTimeOriginal'] });
    });

    it('should deduplicate locked columns', async () => {
      const { ctx, sut } = setup();
      const { user } = await ctx.newUser();
      const { asset } = await ctx.newAsset({ ownerId: user.id });
      await ctx.newExif({
        assetId: asset.id,
        dateTimeOriginal: '2023-11-19T18:11:00',
        lockedProperties: ['dateTimeOriginal', 'description'],
      });

      await expect(
        ctx.database
          .selectFrom('asset_exif')
          .select('lockedProperties')
          .where('assetId', '=', asset.id)
          .executeTakeFirstOrThrow(),
      ).resolves.toEqual({ lockedProperties: ['dateTimeOriginal', 'description'] });

      await sut.upsertExif({
        exif: { assetId: asset.id, lockedProperties: ['description'] },
        lockedPropertiesBehavior: 'append',
      });

      await expect(
        ctx.database
          .selectFrom('asset_exif')
          .select('lockedProperties')
          .where('assetId', '=', asset.id)
          .executeTakeFirstOrThrow(),
      ).resolves.toEqual({ lockedProperties: ['description', 'dateTimeOriginal'] });
    });
  });

  describe('unlockProperties', () => {
    it('should unlock one property', async () => {
      const { ctx, sut } = setup();
      const { user } = await ctx.newUser();
      const { asset } = await ctx.newAsset({ ownerId: user.id });
      await ctx.newExif({
        assetId: asset.id,
        dateTimeOriginal: '2023-11-19T18:11:00',
        lockedProperties: ['dateTimeOriginal', 'description'],
      });

      await expect(
        ctx.database
          .selectFrom('asset_exif')
          .select('lockedProperties')
          .where('assetId', '=', asset.id)
          .executeTakeFirstOrThrow(),
      ).resolves.toEqual({ lockedProperties: ['dateTimeOriginal', 'description'] });

      await sut.unlockProperties(asset.id, ['dateTimeOriginal']);

      await expect(
        ctx.database
          .selectFrom('asset_exif')
          .select('lockedProperties')
          .where('assetId', '=', asset.id)
          .executeTakeFirstOrThrow(),
      ).resolves.toEqual({ lockedProperties: ['description'] });
    });

    it('should unlock all properties', async () => {
      const { ctx, sut } = setup();
      const { user } = await ctx.newUser();
      const { asset } = await ctx.newAsset({ ownerId: user.id });
      await ctx.newExif({
        assetId: asset.id,
        dateTimeOriginal: '2023-11-19T18:11:00',
        lockedProperties: ['dateTimeOriginal', 'description'],
      });

      await expect(
        ctx.database
          .selectFrom('asset_exif')
          .select('lockedProperties')
          .where('assetId', '=', asset.id)
          .executeTakeFirstOrThrow(),
      ).resolves.toEqual({ lockedProperties: ['dateTimeOriginal', 'description'] });

      await sut.unlockProperties(asset.id, ['description', 'dateTimeOriginal']);

      await expect(
        ctx.database
          .selectFrom('asset_exif')
          .select('lockedProperties')
          .where('assetId', '=', asset.id)
          .executeTakeFirstOrThrow(),
      ).resolves.toEqual({ lockedProperties: null });
    });
  });
});
