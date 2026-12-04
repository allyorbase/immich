import { Insertable, Kysely } from 'kysely';
import { chunk } from 'lodash-es';
import { vi } from 'vitest';
import { JOBS_LIBRARY_PAGINATION_SIZE } from 'src/constants.js';
import {
  AssetEditAction,
  FujiDevelopProcessModel,
  FujiProfileSlug,
  type PersistedAssetEditActionItem,
} from 'src/dtos/editing.dto.js';
import { AssetFileType, AssetOrder, AssetOrderBy, AssetStatus, AssetType, AssetVisibility } from 'src/enum.js';
import { AssetRepository } from 'src/repositories/asset.repository.js';
import { LibraryRepository } from 'src/repositories/library.repository.js';
import { LoggingRepository } from 'src/repositories/logging.repository.js';
import { DB } from 'src/schema/index.js';
import { AssetTable } from 'src/schema/tables/asset.table.js';
import { BaseService } from 'src/services/base.service.js';
import { getAssetEditRevision } from 'src/utils/editor.js';
import { mediumFactory, newMediumService } from 'test/medium.factory.js';
import { factory } from 'test/small.factory.js';
import { getKyselyDB } from 'test/utils.js';

let defaultDatabase: Kysely<DB>;

const POSTGRES_INT_MAX = 2_147_483_647;

const setup = () => {
  const { ctx } = newMediumService(BaseService, {
    database: defaultDatabase,
    real: [],
    mock: [LoggingRepository],
  });
  return { ctx, sut: ctx.get(AssetRepository) };
};

beforeAll(async () => {
  defaultDatabase = await getKyselyDB();
});

const newExternalLibrary = async (ctx: ReturnType<typeof setup>['ctx']) => {
  const { user } = await ctx.newUser();
  return ctx
    .get(LibraryRepository)
    .create({ ownerId: user.id, name: 'library', importPaths: [], exclusionPatterns: [] });
};

const collectPaths = async (assets: AsyncIterable<{ originalPath: string }[]>) => {
  const batches: string[][] = [];
  for await (const batch of assets) {
    batches.push(batch.map(({ originalPath }) => originalPath));
  }
  return batches;
};

// Metadata extraction is repeatable: probing improves, files get repaired,
// and a re-run has to be able to correct what an earlier run stored.
const audioRow = (assetId: string, n: number) => ({
  assetId,
  bitrate: 100_000 + n,
  index: n,
  profile: n,
  codecName: `codec-${n}`,
});

const videoRow = (assetId: string, n: number) => ({
  assetId,
  bitrate: 200_000 + n,
  frameCount: 300 + n,
  timeBase: 600 + n,
  index: n,
  profile: n,
  level: n,
  colorPrimaries: n,
  colorTransfer: n,
  colorMatrix: n,
  dvProfile: n,
  dvLevel: n,
  dvBlSignalCompatibilityId: n,
  codecName: `vcodec-${n}`,
  formatName: `format-${n}`,
  formatLongName: `format long ${n}`,
  pixelFormat: `pixfmt-${n}`,
  isFragmented: n % 2 === 0,
});

const keyframeRow = (assetId: string, n: number) => ({
  assetId,
  pts: [n],
  accDuration: [n],
  ownDuration: [n],
  totalDuration: 1000 + n,
  packetCount: 10 + n,
  outputFrames: 20 + n,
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

  describe('deleteFile', () => {
    it('should delete only the requested asset and file type', async () => {
      const { ctx, sut } = setup();
      const { user } = await ctx.newUser();
      const { asset } = await ctx.newAsset({ ownerId: user.id });
      const { asset: other } = await ctx.newAsset({ ownerId: user.id });
      await sut.upsertFiles([
        { assetId: asset.id, type: AssetFileType.Sidecar, path: '/photos/photo.jpg.xmp' },
        { assetId: asset.id, type: AssetFileType.Thumbnail, path: '/photos/thumbnail.jpg' },
        { assetId: other.id, type: AssetFileType.Sidecar, path: '/photos/other.jpg.xmp' },
      ]);

      await sut.deleteFile({ assetId: asset.id, type: AssetFileType.Sidecar });

      await expect(
        ctx.database
          .selectFrom('asset_file')
          .where('assetId', 'in', [asset.id, other.id])
          .select('path')
          .orderBy('path')
          .execute(),
      ).resolves.toEqual([{ path: '/photos/other.jpg.xmp' }, { path: '/photos/thumbnail.jpg' }]);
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

          await expect(sut.getTimeBuckets(options, auth)).resolves.toEqual(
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
          await expect(sut.getTimeBuckets(nonFavorites, auth)).resolves.toEqual(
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
          await expect(sut.getTimeBuckets(query, auth)).resolves.toEqual([{ timeBucket: '2026-11-01', count: 2 }]);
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
        await expect(sut.getTimeBuckets(options, auth)).resolves.toEqual([]);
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
        await expect(sut.getTimeBuckets(options, auth)).resolves.toEqual([]);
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

    it('should order assets by originalFileName when fileCreatedAt is the same (takenAt)', async () => {
      const { ctx, sut } = setup();
      const { user } = await ctx.newUser();
      const auth = factory.auth({ user: { id: user.id } });

      // create all the fake photos
      const [
        { asset: time1DSC0001Asset },
        { asset: time1DSC0002Asset },
        { asset: time2DSC0003Asset },
        { asset: time2DSC0004Asset },
      ] = await Promise.all([
        // both at 12:30AM
        ctx.newAsset({
          ownerId: user.id,
          fileCreatedAt: new Date('2026-03-09T00:30:00.000Z'),
          localDateTime: new Date('2026-03-09T00:30:00.000Z'),
          originalFileName: 'DSC0001.jpg',
        }),
        ctx.newAsset({
          ownerId: user.id,
          fileCreatedAt: new Date('2026-03-09T00:30:00.000Z'),
          localDateTime: new Date('2026-03-09T00:30:00.000Z'),
          originalFileName: 'DSC0002.jpg',
        }),
        // both at 1:45AM
        ctx.newAsset({
          ownerId: user.id,
          fileCreatedAt: new Date('2026-03-09T01:45:00.000Z'),
          localDateTime: new Date('2026-03-09T01:45:00.000Z'),
          originalFileName: 'DSC0003.jpg',
        }),
        ctx.newAsset({
          ownerId: user.id,
          fileCreatedAt: new Date('2026-03-09T01:45:00.000Z'),
          localDateTime: new Date('2026-03-09T01:45:00.000Z'),
          originalFileName: 'DSC0004.jpg',
        }),
      ]);

      // even though im not gonna do anything with these it's required!
      await Promise.all([
        ctx.newExif({ assetId: time1DSC0001Asset.id, timeZone: 'UTC+2' }),
        ctx.newExif({ assetId: time1DSC0002Asset.id, timeZone: 'UTC+2' }),
        ctx.newExif({ assetId: time2DSC0003Asset.id, timeZone: 'UTC+2' }),
        ctx.newExif({ assetId: time2DSC0004Asset.id, timeZone: 'UTC+2' }),
      ]);

      // check the values given by the bucket when descending
      const descendingBucket = await sut.getTimeBucket(
        '2026-03-01',
        {
          order: AssetOrder.Desc,
          userIds: [user.id],
          visibility: AssetVisibility.Timeline,
          orderBy: AssetOrderBy.TakenAt,
        },
        auth,
      );
      // make sure they're ordered correctly
      expect(JSON.parse(descendingBucket.assets)).toEqual(
        expect.objectContaining({
          id: [time2DSC0004Asset.id, time2DSC0003Asset.id, time1DSC0002Asset.id, time1DSC0001Asset.id],
        }),
      );

      // now do the same when ascending
      const ascendingBucket = await sut.getTimeBucket(
        '2026-03-01',
        {
          order: AssetOrder.Asc,
          userIds: [user.id],
          visibility: AssetVisibility.Timeline,
          orderBy: AssetOrderBy.TakenAt,
        },
        auth,
      );
      expect(JSON.parse(ascendingBucket.assets)).toEqual(
        expect.objectContaining({
          id: [time1DSC0001Asset.id, time1DSC0002Asset.id, time2DSC0003Asset.id, time2DSC0004Asset.id],
        }),
      );
    });

    it('should order assets by originalFileName when fileCreatedAt is the same (createdAt)', async () => {
      const { ctx, sut } = setup();
      const { user } = await ctx.newUser();
      const auth = factory.auth({ user: { id: user.id } });

      // create all the fake photos
      const [
        { asset: time1DSC0001Asset },
        { asset: time1DSC0002Asset },
        { asset: time2DSC0003Asset },
        { asset: time2DSC0004Asset },
      ] = await Promise.all([
        // createdAt = uploadedAt, fileCreatedAt = file metadata
        // both at 12:30AM
        ctx.newAsset({
          ownerId: user.id,
          fileCreatedAt: new Date('2026-03-09T00:30:00.000Z'),
          localDateTime: new Date('2026-03-09T00:30:00.000Z'),
          createdAt: new Date('2026-03-09T00:30:00.000Z'),
          originalFileName: 'DSC0001.jpg',
        }),
        ctx.newAsset({
          ownerId: user.id,
          fileCreatedAt: new Date('2026-03-09T00:30:00.000Z'),
          localDateTime: new Date('2026-03-09T00:30:00.000Z'),
          createdAt: new Date('2026-03-09T00:30:00.000Z'),
          originalFileName: 'DSC0002.jpg',
        }),
        // both at 1:45AM
        ctx.newAsset({
          ownerId: user.id,
          fileCreatedAt: new Date('2026-03-09T01:45:00.000Z'),
          localDateTime: new Date('2026-03-09T01:45:00.000Z'),
          createdAt: new Date('2026-03-09T01:45:00.000Z'),
          originalFileName: 'DSC0003.jpg',
        }),
        ctx.newAsset({
          ownerId: user.id,
          fileCreatedAt: new Date('2026-03-09T01:45:00.000Z'),
          localDateTime: new Date('2026-03-09T01:45:00.000Z'),
          createdAt: new Date('2026-03-09T01:45:00.000Z'),
          originalFileName: 'DSC0004.jpg',
        }),
      ]);

      // even though im not gonna do anything with these it's required!
      await Promise.all([
        ctx.newExif({ assetId: time1DSC0001Asset.id, timeZone: 'UTC+2' }),
        ctx.newExif({ assetId: time1DSC0002Asset.id, timeZone: 'UTC+2' }),
        ctx.newExif({ assetId: time2DSC0003Asset.id, timeZone: 'UTC+2' }),
        ctx.newExif({ assetId: time2DSC0004Asset.id, timeZone: 'UTC+2' }),
      ]);

      // check the values given by the bucket when descending
      const descendingBucket = await sut.getTimeBucket(
        '2026-03-01',
        {
          order: AssetOrder.Desc,
          userIds: [user.id],
          visibility: AssetVisibility.Timeline,
          orderBy: AssetOrderBy.CreatedAt,
        },
        auth,
      );
      // make sure they're ordered correctly
      expect(JSON.parse(descendingBucket.assets)).toEqual(
        expect.objectContaining({
          id: [time2DSC0004Asset.id, time2DSC0003Asset.id, time1DSC0002Asset.id, time1DSC0001Asset.id],
        }),
      );

      // now do the same when ascending
      const ascendingBucket = await sut.getTimeBucket(
        '2026-03-01',
        {
          order: AssetOrder.Asc,
          userIds: [user.id],
          visibility: AssetVisibility.Timeline,
          orderBy: AssetOrderBy.CreatedAt,
        },
        auth,
      );
      expect(JSON.parse(ascendingBucket.assets)).toEqual(
        expect.objectContaining({
          id: [time1DSC0001Asset.id, time1DSC0002Asset.id, time2DSC0003Asset.id, time2DSC0004Asset.id],
        }),
      );
    });
  });

  describe('upsertExif', () => {
    it('should replace stored audio metadata on a second extraction', async () => {
      const { ctx, sut } = setup();
      const { user } = await ctx.newUser();
      const { asset } = await ctx.newAsset({ ownerId: user.id });

      await sut.upsertExif({
        exif: { assetId: asset.id, description: 'first' },
        audio: audioRow(asset.id, 2),
        lockedPropertiesBehavior: 'skip',
      });
      await sut.upsertExif({
        exif: { assetId: asset.id, description: 'second' },
        audio: audioRow(asset.id, 1),
        lockedPropertiesBehavior: 'skip',
      });

      await expect(
        ctx.database.selectFrom('asset_audio').selectAll().where('assetId', '=', asset.id).executeTakeFirstOrThrow(),
      ).resolves.toEqual(audioRow(asset.id, 1));
    });

    it('should replace stored video metadata on a second extraction', async () => {
      const { ctx, sut } = setup();
      const { user } = await ctx.newUser();
      const { asset } = await ctx.newAsset({ ownerId: user.id });

      await sut.upsertExif({
        exif: { assetId: asset.id, description: 'first' },
        video: videoRow(asset.id, 2),
        lockedPropertiesBehavior: 'skip',
      });
      await sut.upsertExif({
        exif: { assetId: asset.id, description: 'second' },
        video: videoRow(asset.id, 1),
        lockedPropertiesBehavior: 'skip',
      });

      await expect(
        ctx.database.selectFrom('asset_video').selectAll().where('assetId', '=', asset.id).executeTakeFirstOrThrow(),
      ).resolves.toEqual(videoRow(asset.id, 1));
    });

    it('should replace stored keyframe metadata on a second extraction', async () => {
      const { ctx, sut } = setup();
      const { user } = await ctx.newUser();
      const { asset } = await ctx.newAsset({ ownerId: user.id });

      await sut.upsertExif({
        exif: { assetId: asset.id, description: 'first' },
        keyframes: keyframeRow(asset.id, 2),
        lockedPropertiesBehavior: 'skip',
      });
      await sut.upsertExif({
        exif: { assetId: asset.id, description: 'second' },
        keyframes: keyframeRow(asset.id, 1),
        lockedPropertiesBehavior: 'skip',
      });

      await expect(
        ctx.database.selectFrom('asset_keyframe').selectAll().where('assetId', '=', asset.id).executeTakeFirstOrThrow(),
      ).resolves.toEqual(keyframeRow(asset.id, 1));
    });

    it('should store a video bitrate above the signed 32-bit integer range', async () => {
      const { ctx, sut } = setup();
      const { user } = await ctx.newUser();
      const { asset } = await ctx.newAsset({ ownerId: user.id });
      const video = { ...videoRow(asset.id, 1), bitrate: POSTGRES_INT_MAX + 1 };

      await sut.upsertExif({
        exif: { assetId: asset.id, description: 'first' },
        video,
        lockedPropertiesBehavior: 'skip',
      });

      await expect(
        ctx.database.selectFrom('asset_video').selectAll().where('assetId', '=', asset.id).executeTakeFirstOrThrow(),
      ).resolves.toEqual(video);
    });

    it.each([
      { pts: [POSTGRES_INT_MAX + 1] },
      { accDuration: [POSTGRES_INT_MAX + 1] },
      { ownDuration: [POSTGRES_INT_MAX + 1] },
      { totalDuration: POSTGRES_INT_MAX + 1 },
    ])('should store keyframe %j above the signed 32-bit integer range', async (columnAboveIntegerRange) => {
      const { ctx, sut } = setup();
      const { user } = await ctx.newUser();
      const { asset } = await ctx.newAsset({ ownerId: user.id });
      const keyframes = { ...keyframeRow(asset.id, 1), ...columnAboveIntegerRange };

      await sut.upsertExif({
        exif: { assetId: asset.id, description: 'first' },
        keyframes,
        lockedPropertiesBehavior: 'skip',
      });

      await expect(
        ctx.database.selectFrom('asset_keyframe').selectAll().where('assetId', '=', asset.id).executeTakeFirstOrThrow(),
      ).resolves.toEqual(keyframes);
    });

    // A probe that could not read a stream sends no object at all, and that must
    // not be read as "delete what is already known".
    it('should leave stored media metadata alone when an extraction omits it', async () => {
      const { ctx, sut } = setup();
      const { user } = await ctx.newUser();
      const { asset } = await ctx.newAsset({ ownerId: user.id });

      await sut.upsertExif({
        exif: { assetId: asset.id, description: 'first' },
        audio: audioRow(asset.id, 2),
        lockedPropertiesBehavior: 'skip',
      });
      await sut.upsertExif({
        exif: { assetId: asset.id, description: 'second' },
        lockedPropertiesBehavior: 'skip',
      });

      await expect(
        ctx.database.selectFrom('asset_audio').selectAll().where('assetId', '=', asset.id).executeTakeFirstOrThrow(),
      ).resolves.toEqual(audioRow(asset.id, 2));
    });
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

  describe('findLivePhotoMatch', () => {
    type LibraryKind = 'upload' | 'external' | 'other external';

    const setupLivePhoto = async ({ still, motion }: { still: LibraryKind; motion: LibraryKind }) => {
      const { ctx, sut } = setup();
      const { user } = await ctx.newUser();
      const newLibrary = () =>
        ctx
          .get(LibraryRepository)
          .create({ ownerId: user.id, name: 'library', importPaths: [], exclusionPatterns: [] });
      const [external, otherExternal] = await Promise.all([newLibrary(), newLibrary()]);
      const libraryIds = { upload: null, external: external.id, 'other external': otherExternal.id };
      const livePhotoCID = 'live-photo-cid';

      const [{ asset: stillAsset }, { asset: motionAsset }] = await Promise.all([
        ctx.newAsset({ ownerId: user.id, type: AssetType.Image, libraryId: libraryIds[still] }),
        ctx.newAsset({ ownerId: user.id, type: AssetType.Video, libraryId: libraryIds[motion] }),
      ]);
      await Promise.all([
        ctx.newExif({ assetId: stillAsset.id, livePhotoCID }),
        ctx.newExif({ assetId: motionAsset.id, livePhotoCID }),
      ]);

      const match = await sut.findLivePhotoMatch({
        ownerId: user.id,
        libraryId: libraryIds[still],
        livePhotoCID,
        otherAssetId: stillAsset.id,
        type: AssetType.Video,
      });

      return { match, motionAsset };
    };

    it.each<LibraryKind>(['upload', 'external'])(
      'should match a motion video in the same %s library',
      async (library) => {
        const { match, motionAsset } = await setupLivePhoto({ still: library, motion: library });

        expect(match).toEqual({ id: motionAsset.id, ownerId: motionAsset.ownerId });
      },
    );

    it.each<{ still: LibraryKind; motion: LibraryKind }>([
      { still: 'upload', motion: 'external' },
      { still: 'external', motion: 'upload' },
      { still: 'external', motion: 'other external' },
    ])('should not match a still in the $still library to a motion video in the $motion library', async (libraries) => {
      const { match } = await setupLivePhoto(libraries);

      expect(match).toBeUndefined();
    });
  });

  describe('createAll', () => {
    it('should return an empty array when given an empty input', async () => {
      const { sut } = setup();
      await expect(sut.createAll([])).resolves.toStrictEqual([]);
    });
  });

  describe('streamLibraryScan', () => {
    it('should stream the external assets of the library in UTF-8 byte order', async () => {
      const { ctx, sut } = setup();
      const [library, otherLibrary] = await Promise.all([newExternalLibrary(ctx), newExternalLibrary(ctx)]);
      const paths = [
        '/lib/a.jpg',
        '/lib/B.jpg',
        '/lib/a-b.jpg',
        '/lib/a/b.jpg',
        '/lib/\u{1F4F7}.jpg',
        '/lib/\u{FFFD}.jpg',
      ];
      for (const originalPath of paths) {
        await ctx.newAsset({ ownerId: library.ownerId, libraryId: library.id, isExternal: true, originalPath });
      }
      await ctx.newAsset({
        ownerId: otherLibrary.ownerId,
        libraryId: otherLibrary.id,
        isExternal: true,
        originalPath: '/lib/other.jpg',
      });
      await ctx.newAsset({
        ownerId: library.ownerId,
        libraryId: library.id,
        isExternal: false,
        originalPath: '/upload/motion.mp4',
      });

      await expect(collectPaths(sut.streamLibraryScan(library.id))).resolves.toEqual([
        paths.toSorted((a, b) => Buffer.compare(Buffer.from(a), Buffer.from(b))),
      ]);
    });

    it('should stream the assets in batches of 10000', async () => {
      const { ctx, sut } = setup();
      const library = await newExternalLibrary(ctx);
      const assets = Array.from({ length: JOBS_LIBRARY_PAGINATION_SIZE + 1 }, (_, index) =>
        mediumFactory.assetInsert({
          ownerId: library.ownerId,
          libraryId: library.id,
          isExternal: true,
          originalPath: `/lib/${index}.jpg`,
        }),
      );
      for (const batch of chunk(assets, 1000)) {
        await sut.createAll(batch);
      }

      const batches = await collectPaths(sut.streamLibraryScan(library.id));

      expect(batches.map((batch) => batch.length)).toEqual([10_000, 1]);
    }, 60_000);

    it('should stream an asset created after the batch before it was read', async () => {
      const { ctx, sut } = setup();
      const library = await newExternalLibrary(ctx);
      const newExternalAsset = (originalPath: string) =>
        ctx.newAsset({ ownerId: library.ownerId, libraryId: library.id, isExternal: true, originalPath });
      await newExternalAsset('/lib/a.jpg');

      const paths: string[] = [];
      for await (const batch of sut.streamLibraryScan(library.id)) {
        if (paths.length === 0) {
          await newExternalAsset('/lib/b.jpg');
        }
        paths.push(...batch.map(({ originalPath }) => originalPath));
      }

      expect(paths).toEqual(['/lib/a.jpg', '/lib/b.jpg']);
    });
  });

  describe('setOffline', () => {
    it('should offline assets and keep the trash date of a trashed asset', async () => {
      const { ctx, sut } = setup();
      const library = await newExternalLibrary(ctx);
      const deletedAt = new Date('2020-01-01T00:00:00.000Z');
      const newExternalAsset = (originalPath: string, dto: Partial<Insertable<AssetTable>> = {}) =>
        ctx.newAsset({ ownerId: library.ownerId, libraryId: library.id, isExternal: true, originalPath, ...dto });
      const [{ asset: kept }, { asset: rejected }, { asset: trashed }, { asset: alreadyOffline }] = await Promise.all([
        newExternalAsset('/keep/a.jpg'),
        newExternalAsset('/reject/b.jpg'),
        newExternalAsset('/reject/c.jpg', { status: AssetStatus.Trashed, deletedAt }),
        newExternalAsset('/reject/d.jpg', { isOffline: true, deletedAt }),
      ]);

      await sut.setOffline([rejected.id, trashed.id, alreadyOffline.id], new Date(Date.now() + 60_000));

      await expect(sut.getById(kept.id)).resolves.toMatchObject({ isOffline: false, deletedAt: null });
      await expect(sut.getById(rejected.id)).resolves.toMatchObject({ isOffline: true, deletedAt: expect.any(Date) });
      await expect(sut.getById(trashed.id)).resolves.toMatchObject({
        isOffline: true,
        status: AssetStatus.Trashed,
        deletedAt,
      });
      await expect(sut.getById(alreadyOffline.id)).resolves.toMatchObject({ isOffline: true, deletedAt });
    });

    it('should leave an asset created after the given time online', async () => {
      const { ctx, sut } = setup();
      const library = await newExternalLibrary(ctx);
      const { asset } = await ctx.newAsset({
        ownerId: library.ownerId,
        libraryId: library.id,
        isExternal: true,
        originalPath: '/lib/a.jpg',
      });

      await sut.setOffline([asset.id], new Date(Date.now() - 60_000));

      await expect(sut.getById(asset.id)).resolves.toMatchObject({ isOffline: false, deletedAt: null });
    });
  });

  describe('setOnline', () => {
    it('should bring assets online and keep a trashed asset in the trash', async () => {
      const { ctx, sut } = setup();
      const library = await newExternalLibrary(ctx);
      const deletedAt = new Date('2020-01-01T00:00:00.000Z');
      const newOfflineAsset = (originalPath: string, dto: Partial<Insertable<AssetTable>> = {}) =>
        ctx.newAsset({
          ownerId: library.ownerId,
          libraryId: library.id,
          isExternal: true,
          isOffline: true,
          deletedAt,
          originalPath,
          ...dto,
        });
      const [{ asset: restored }, { asset: trashed }, { asset: untouched }] = await Promise.all([
        newOfflineAsset('/lib/a.jpg'),
        newOfflineAsset('/lib/b.jpg', { status: AssetStatus.Trashed }),
        newOfflineAsset('/lib/c.jpg'),
      ]);

      await sut.setOnline([restored.id, trashed.id]);

      await expect(sut.getById(restored.id)).resolves.toMatchObject({ isOffline: false, deletedAt: null });
      await expect(sut.getById(trashed.id)).resolves.toMatchObject({
        isOffline: false,
        status: AssetStatus.Trashed,
        deletedAt,
      });
      await expect(sut.getById(untouched.id)).resolves.toMatchObject({ isOffline: true, deletedAt });
    });
  });
});
