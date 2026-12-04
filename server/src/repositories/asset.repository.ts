import { Injectable } from '@nestjs/common';
import {
  sql,
  type ExpressionBuilder,
  type Insertable,
  type Kysely,
  type NotNull,
  type SelectQueryBuilder,
  type Selectable,
  type ShallowDehydrateObject,
  type Updateable,
} from 'kysely';
import { jsonArrayFrom } from 'kysely/helpers/postgres';
import { isEmpty, isUndefined, omitBy } from 'lodash-es';
import { InjectKysely } from 'nestjs-kysely';
import { JOBS_LIBRARY_PAGINATION_SIZE } from 'src/constants.js';
import { LockableProperty, Stack } from 'src/database.js';
import { Chunked, ChunkedArray, DummyValue, GenerateSql } from 'src/decorators.js';
import { isMetadataHidden, type AuthDto } from 'src/dtos/auth.dto.js';
import type { PersistedAssetEditActionItem } from 'src/dtos/editing.dto.js';
import {
  AssetFileType,
  AssetOrder,
  AssetOrderBy,
  AssetStatus,
  AssetType,
  AssetVisibility,
  CalendarHeatmapType,
  ChecksumAlgorithm,
} from 'src/enum.js';
import { DB } from 'src/schema/index.js';
import { AssetAudioTable, AssetKeyframeTable, AssetVideoTable } from 'src/schema/tables/asset-av.table.js';
import { AssetExifTable } from 'src/schema/tables/asset-exif.table.js';
import { AssetFileTable } from 'src/schema/tables/asset-file.table.js';
import { AssetJobStatusTable } from 'src/schema/tables/asset-job-status.table.js';
import { AssetMetadataTable } from 'src/schema/tables/asset-metadata.table.js';
import { AssetTable } from 'src/schema/tables/asset.table.js';
import {
  anyUuid,
  asUuid,
  hasPeople,
  inSharedAlbum,
  removeUndefinedKeys,
  truncatedDate,
  withCoordinatesFilter,
  withDefaultVisibility,
  withEdits,
  withExif,
  withFaces,
  withFacesAndPeople,
  withFilePath,
  withFiles,
  withLibrary,
  withOwner,
  withSmartSearch,
  withTagId,
  withTags,
} from 'src/utils/database.js';
import { getAssetEditRevision } from 'src/utils/editor.js';
import { isFujiRenderedPath, isLegacyEditedPath } from 'src/utils/fuji.js';

export type AssetStats = Record<AssetType, number>;

type EditedFileUpsert = Pick<
  Insertable<AssetFileTable>,
  'assetId' | 'path' | 'type' | 'isEdited' | 'isProgressive' | 'isTransparent'
>;

export type CommitEditedFilesResult = {
  committed: boolean;
  standardPathsToDelete: string[];
  fujiCleanupPending: boolean;
};

export type PublishFujiEditResult = Omit<CommitEditedFilesResult, 'committed'> & {
  committed: true;
  stackId: string;
  stackCreated: boolean;
  ownerId: string;
};

type RejectedFujiEditResult = Omit<CommitEditedFilesResult, 'committed'> & { committed: false };

export type FujiCleanupDrainResult = {
  processed: number;
  nextAvailableAt?: Date;
};

export interface BoundingBox {
  west: number;
  south: number;
  east: number;
  north: number;
}

interface AssetStatsOptions {
  isFavorite?: boolean;
  isTrashed?: boolean;
  visibility?: AssetVisibility;
}

interface LivePhotoSearchOptions {
  ownerId: string;
  libraryId?: string | null;
  livePhotoCID: string;
  otherAssetId: string;
  type: AssetType;
}

interface AssetBuilderOptions {
  isFavorite?: boolean;
  isTrashed?: boolean;
  isDuplicate?: boolean;
  albumId?: string;
  tagId?: string;
  personId?: string;
  userIds?: string[];
  withStacked?: boolean;
  exifInfo?: boolean;
  status?: AssetStatus;
  assetType?: AssetType;
  visibility?: AssetVisibility;
  withCoordinates?: boolean;
  hasCoordinates?: boolean;
  bbox?: BoundingBox;
}

export interface TimeBucketOptions extends AssetBuilderOptions {
  order?: AssetOrder;
  orderBy?: AssetOrderBy;
}

export interface TimeBucketItem {
  timeBucket: string;
  count: number;
}

export interface YearMonthDay {
  day: number;
  month: number;
  year: number;
}

interface AssetExploreFieldOptions {
  maxFields: number;
  minAssetsPerField: number;
}

interface AssetGetByChecksumOptions {
  ownerId: string;
  checksum: Buffer;
  libraryId?: string;
}

interface GetByIdsRelations {
  exifInfo?: boolean;
  faces?: { person?: boolean; withDeleted?: boolean; viewingUserId?: string };
  files?: boolean;
  library?: boolean;
  owner?: boolean;
  smartSearch?: boolean;
  stack?: { assets?: boolean };
  tags?: boolean;
  edits?: boolean;
}

type UpsertExifOptions = {
  exif: Insertable<AssetExifTable>;
  audio?: Insertable<AssetAudioTable>;
  video?: Insertable<AssetVideoTable>;
  keyframes?: Insertable<AssetKeyframeTable>;
  lockedPropertiesBehavior: 'override' | 'append' | 'skip';
};

const distinctLocked = <T extends LockableProperty[] | null>(eb: ExpressionBuilder<DB, 'asset_exif'>, columns: T) =>
  sql<T>`nullif(array(select distinct unnest(${eb.ref('asset_exif.lockedProperties')} || ${columns})), '{}')`;

// A collapsed stack belongs in Favorites if any accessible member is favorited.
// Keep this separate from the primary asset's own isFavorite flag.
const timelineFavorite = (eb: ExpressionBuilder<DB, 'asset'>, options: TimeBucketOptions) => {
  const favorite = eb.ref('asset.isFavorite');
  if (!options.withStacked) {
    return favorite;
  }

  return eb.or([
    favorite,
    eb.exists(
      eb
        .selectFrom('asset as favorite_member')
        .select('favorite_member.id')
        .whereRef('favorite_member.stackId', '=', 'asset.stackId')
        .whereRef('favorite_member.ownerId', '=', 'asset.ownerId')
        .where('favorite_member.isFavorite', '=', true)
        .where('favorite_member.deletedAt', options.isTrashed ? 'is not' : 'is', null)
        .$if(!!options.isTrashed, (qb) => qb.where('favorite_member.status', '!=', AssetStatus.Deleted))
        .where(
          'favorite_member.visibility',
          'in',
          options.visibility ? [options.visibility] : [AssetVisibility.Timeline, AssetVisibility.Archive],
        ),
    ),
  ]);
};

const getBoundingCircle = (bbox: BoundingBox) => {
  const { west, south, east, north } = bbox;
  const eastUnwrapped = west <= east ? east : east + 360;
  const centerLongitude = (((west + eastUnwrapped) / 2 + 540) % 360) - 180;
  const centerLatitude = (south + north) / 2;
  const radius = sql<number>`greatest(
    earth_distance(ll_to_earth_public(${centerLatitude}, ${centerLongitude}), ll_to_earth_public(${south}, ${west})),
    earth_distance(ll_to_earth_public(${centerLatitude}, ${centerLongitude}), ll_to_earth_public(${south}, ${east})),
    earth_distance(ll_to_earth_public(${centerLatitude}, ${centerLongitude}), ll_to_earth_public(${north}, ${west})),
    earth_distance(ll_to_earth_public(${centerLatitude}, ${centerLongitude}), ll_to_earth_public(${north}, ${east}))
  )`;

  return { centerLatitude, centerLongitude, radius };
};

const withBoundingBox = <T>(qb: SelectQueryBuilder<DB, 'asset' | 'asset_exif', T>, bbox: BoundingBox) => {
  const { west, south, east, north } = bbox;
  const withLatitude = qb.where('asset_exif.latitude', '>=', south).where('asset_exif.latitude', '<=', north);

  if (west <= east) {
    return withLatitude.where('asset_exif.longitude', '>=', west).where('asset_exif.longitude', '<=', east);
  }

  return withLatitude.where((eb) =>
    eb.or([eb('asset_exif.longitude', '>=', west), eb('asset_exif.longitude', '<=', east)]),
  );
};

export type LibraryScanAsset = Awaited<ReturnType<AssetRepository['getLibraryScanPage']>>[number];

@Injectable()
export class AssetRepository {
  constructor(@InjectKysely() private db: Kysely<DB>) {}

  @GenerateSql({
    params: [
      {
        exif: { dateTimeOriginal: DummyValue.DATE, lockedProperties: ['dateTimeOriginal'] },
        lockedPropertiesBehavior: 'append',
      },
    ],
  })
  async upsertExif({ exif, audio, video, keyframes, lockedPropertiesBehavior }: UpsertExifOptions): Promise<void> {
    let query = this.db;
    if (audio) {
      (query as any) = this.db.with('audio', (qb) =>
        qb
          .insertInto('asset_audio')
          .values(audio)
          .onConflict((oc) =>
            oc.column('assetId').doUpdateSet(({ ref }) => ({
              bitrate: ref('excluded.bitrate'),
              index: ref('excluded.index'),
              profile: ref('excluded.profile'),
              codecName: ref('excluded.codecName'),
            })),
          ),
      );
    }

    if (video) {
      (query as any) = query.with('video', (qb) =>
        qb
          .insertInto('asset_video')
          .values(video)
          .onConflict((oc) =>
            oc.column('assetId').doUpdateSet(({ ref }) => ({
              bitrate: ref('excluded.bitrate'),
              frameCount: ref('excluded.frameCount'),
              timeBase: ref('excluded.timeBase'),
              index: ref('excluded.index'),
              profile: ref('excluded.profile'),
              level: ref('excluded.level'),
              colorPrimaries: ref('excluded.colorPrimaries'),
              colorTransfer: ref('excluded.colorTransfer'),
              colorMatrix: ref('excluded.colorMatrix'),
              dvProfile: ref('excluded.dvProfile'),
              dvLevel: ref('excluded.dvLevel'),
              dvBlSignalCompatibilityId: ref('excluded.dvBlSignalCompatibilityId'),
              codecName: ref('excluded.codecName'),
              formatName: ref('excluded.formatName'),
              formatLongName: ref('excluded.formatLongName'),
              pixelFormat: ref('excluded.pixelFormat'),
              isFragmented: ref('excluded.isFragmented'),
            })),
          ),
      );
    }

    if (keyframes) {
      (query as any) = query.with('keyframe', (qb) =>
        qb
          .insertInto('asset_keyframe')
          .values(keyframes)
          .onConflict((oc) =>
            oc.column('assetId').doUpdateSet(({ ref }) => ({
              pts: ref('excluded.pts'),
              accDuration: ref('excluded.accDuration'),
              ownDuration: ref('excluded.ownDuration'),
              totalDuration: ref('excluded.totalDuration'),
              packetCount: ref('excluded.packetCount'),
              outputFrames: ref('excluded.outputFrames'),
            })),
          ),
      );
    }

    await query
      .insertInto('asset_exif')
      .values(exif)
      .onConflict((oc) =>
        oc.column('assetId').doUpdateSet((eb) => {
          const updateLocked = <T extends keyof AssetExifTable>(col: T) => eb.ref(`excluded.${col}`);
          const skipLocked = <T extends keyof AssetExifTable>(col: T) =>
            eb
              .case()
              .when(sql`${col}`, '=', eb.fn.any('asset_exif.lockedProperties'))
              .then(eb.ref(`asset_exif.${col}`))
              .else(eb.ref(`excluded.${col}`))
              .end();
          const ref = lockedPropertiesBehavior === 'skip' ? skipLocked : updateLocked;
          return {
            ...removeUndefinedKeys(
              {
                description: ref('description'),
                exifImageWidth: ref('exifImageWidth'),
                exifImageHeight: ref('exifImageHeight'),
                fileSizeInByte: ref('fileSizeInByte'),
                orientation: ref('orientation'),
                dateTimeOriginal: ref('dateTimeOriginal'),
                modifyDate: ref('modifyDate'),
                timeZone: ref('timeZone'),
                latitude: ref('latitude'),
                longitude: ref('longitude'),
                projectionType: ref('projectionType'),
                city: ref('city'),
                livePhotoCID: ref('livePhotoCID'),
                autoStackId: ref('autoStackId'),
                state: ref('state'),
                country: ref('country'),
                make: ref('make'),
                model: ref('model'),
                lensModel: ref('lensModel'),
                fNumber: ref('fNumber'),
                focalLength: ref('focalLength'),
                filmMode: ref('filmMode'),
                iso: ref('iso'),
                exposureTime: ref('exposureTime'),
                profileDescription: ref('profileDescription'),
                colorspace: ref('colorspace'),
                bitsPerSample: ref('bitsPerSample'),
                rating: ref('rating'),
                fps: ref('fps'),
                tags: ref('tags'),
                lockedProperties:
                  lockedPropertiesBehavior === 'append'
                    ? distinctLocked(eb, exif.lockedProperties ?? null)
                    : ref('lockedProperties'),
              },
              exif,
            ),
          };
        }),
      )
      .execute();
  }

  @GenerateSql({ params: [[DummyValue.UUID], { model: DummyValue.STRING }] })
  @Chunked()
  async updateAllExif(ids: string[], options: Updateable<AssetExifTable>): Promise<void> {
    if (ids.length === 0) {
      return;
    }

    await this.db
      .updateTable('asset_exif')
      .set((eb) => ({
        ...options,
        lockedProperties: distinctLocked(eb, Object.keys(options) as LockableProperty[]),
      }))
      .where('assetId', 'in', ids)
      .execute();
  }

  @GenerateSql({ params: [[DummyValue.UUID], DummyValue.NUMBER, DummyValue.STRING] })
  @Chunked()
  updateDateTimeOriginal(ids: string[], delta?: number, timeZone?: string) {
    return this.db
      .updateTable('asset_exif')
      .set((eb) => ({
        dateTimeOriginal: sql`"dateTimeOriginal" + ${(delta ?? 0) + ' minute'}::interval`,
        timeZone,
        lockedProperties: distinctLocked(eb, ['dateTimeOriginal', 'timeZone']),
      }))
      .where('assetId', 'in', ids)
      .returning(['assetId', 'dateTimeOriginal', 'timeZone'])
      .execute();
  }

  @GenerateSql({ params: [DummyValue.UUID, ['description']] })
  unlockProperties(assetId: string, properties: LockableProperty[]) {
    return this.db
      .updateTable('asset_exif')
      .where('assetId', '=', assetId)
      .set((eb) => ({
        lockedProperties: sql`nullif(array(select distinct property from unnest(${eb.ref('asset_exif.lockedProperties')}) property where not property = any(${properties})), '{}')`,
      }))
      .execute();
  }

  async upsertJobStatus(...jobStatus: Insertable<AssetJobStatusTable>[]): Promise<void> {
    if (jobStatus.length === 0) {
      return;
    }

    const values = jobStatus.map((row) => ({ ...row, assetId: asUuid(row.assetId) }));
    await this.db
      .insertInto('asset_job_status')
      .values(values)
      .onConflict((oc) =>
        oc.column('assetId').doUpdateSet((eb) =>
          removeUndefinedKeys(
            {
              duplicatesDetectedAt: eb.ref('excluded.duplicatesDetectedAt'),
              facesRecognizedAt: eb.ref('excluded.facesRecognizedAt'),
              metadataExtractedAt: eb.ref('excluded.metadataExtractedAt'),
              ocrAt: eb.ref('excluded.ocrAt'),
            },
            values[0],
          ),
        ),
      )
      .execute();
  }

  @GenerateSql({ params: [DummyValue.UUID] })
  getMetadata(assetId: string) {
    return this.db
      .selectFrom('asset_metadata')
      .select(['key', 'value', 'updatedAt'])
      .where('assetId', '=', assetId)
      .execute();
  }

  upsertMetadata(id: string, items: Array<{ key: string; value: Record<string, unknown> }>) {
    if (items.length === 0) {
      return [];
    }

    return this.db
      .insertInto('asset_metadata')
      .values(items.map((item) => ({ assetId: id, ...item })))
      .onConflict((oc) =>
        oc
          .columns(['assetId', 'key'])
          .doUpdateSet((eb) => ({ key: eb.ref('excluded.key'), value: eb.ref('excluded.value') })),
      )
      .returning(['key', 'value', 'updatedAt'])
      .execute();
  }

  upsertBulkMetadata(items: Insertable<AssetMetadataTable>[]) {
    return this.db
      .insertInto('asset_metadata')
      .values(items)
      .onConflict((oc) =>
        oc
          .columns(['assetId', 'key'])
          .doUpdateSet((eb) => ({ key: eb.ref('excluded.key'), value: eb.ref('excluded.value') })),
      )
      .returning(['assetId', 'key', 'value', 'updatedAt'])
      .execute();
  }

  @GenerateSql({ params: [DummyValue.UUID, DummyValue.STRING] })
  getMetadataByKey(assetId: string, key: string) {
    return this.db
      .selectFrom('asset_metadata')
      .select(['key', 'value', 'updatedAt'])
      .where('assetId', '=', assetId)
      .where('key', '=', key)
      .executeTakeFirst();
  }

  @GenerateSql({ params: [DummyValue.UUID, DummyValue.STRING] })
  async deleteMetadataByKey(id: string, key: string) {
    await this.db.deleteFrom('asset_metadata').where('assetId', '=', id).where('key', '=', key).execute();
  }

  @GenerateSql({ params: [[{ assetId: DummyValue.UUID, key: DummyValue.STRING }]] })
  async deleteBulkMetadata(items: Array<{ assetId: string; key: string }>) {
    if (items.length === 0) {
      return;
    }

    await this.db.transaction().execute(async (tx) => {
      for (const { assetId, key } of items) {
        await tx.deleteFrom('asset_metadata').where('assetId', '=', assetId).where('key', '=', key).execute();
      }
    });
  }

  create(asset: Insertable<AssetTable>) {
    return this.db.insertInto('asset').values(asset).returningAll().executeTakeFirstOrThrow();
  }

  @GenerateSql({ params: [DummyValue.UUID] })
  getFujiEditBySourceAssetId(sourceAssetId: string) {
    return this.db
      .selectFrom('fuji_edit_asset')
      .selectAll('fuji_edit_asset')
      .where('sourceAssetId', '=', asUuid(sourceAssetId))
      .executeTakeFirst();
  }

  @GenerateSql({ params: [DummyValue.UUID] })
  getFujiEditByEditAssetId(editAssetId: string) {
    return this.db
      .selectFrom('fuji_edit_asset')
      .selectAll('fuji_edit_asset')
      .where('editAssetId', '=', asUuid(editAssetId))
      .executeTakeFirst();
  }

  /**
  Persist the newest validated request without changing the currently
  published JPEG recipe or files. The edit UUID is only a reservation until
  first publication creates the asset row with that exact ID.

  Locking the RAW serializes first-request races. A caller that loses that
  race receives the already-reserved edit UUID, never a second JPEG.
  */
  async requestFujiEdit({
    sourceAssetId,
    proposedEditAssetId,
    pendingEdits,
    requestedRevision,
  }: {
    sourceAssetId: string;
    proposedEditAssetId: string;
    pendingEdits: PersistedAssetEditActionItem[];
    requestedRevision: string;
  }) {
    if (getAssetEditRevision(pendingEdits) !== requestedRevision) {
      throw new Error('Fuji edit request revision does not match its pending edit IDs');
    }

    return this.db.transaction().execute(async (tx) => {
      const source = await tx
        .selectFrom('asset')
        .select('id')
        .where('id', '=', asUuid(sourceAssetId))
        .forUpdate()
        .executeTakeFirstOrThrow();
      const existing = await tx
        .selectFrom('fuji_edit_asset')
        .select('editAssetId')
        .where('sourceAssetId', '=', source.id)
        .executeTakeFirst();

      if (existing) {
        return tx
          .updateTable('fuji_edit_asset')
          .set({
            pendingEdits,
            requestedRevision,
            status: 'pending',
            lastError: null,
          })
          .where('sourceAssetId', '=', source.id)
          .returningAll()
          .executeTakeFirstOrThrow();
      }

      return tx
        .insertInto('fuji_edit_asset')
        .values({
          sourceAssetId: source.id,
          editAssetId: proposedEditAssetId,
          pendingEdits,
          requestedRevision,
          status: 'pending',
          lastError: null,
        })
        .returningAll()
        .executeTakeFirstOrThrow();
    });
  }

  getCurrentFujiEditRequest({
    editAssetId,
    sourceAssetId,
    requestedRevision,
  }: {
    editAssetId: string;
    sourceAssetId: string;
    requestedRevision: string;
  }) {
    return this.db
      .selectFrom('fuji_edit_asset')
      .selectAll('fuji_edit_asset')
      .where('editAssetId', '=', asUuid(editAssetId))
      .where('sourceAssetId', '=', asUuid(sourceAssetId))
      .where('requestedRevision', '=', requestedRevision)
      .where('status', '=', 'pending')
      .where('pendingEdits', 'is not', null)
      .executeTakeFirst();
  }

  /** Mark only the still-current request failed; stale jobs cannot poison newer state. */
  async markFujiEditFailedIfCurrent({
    editAssetId,
    requestedRevision,
    errorCode,
  }: {
    editAssetId: string;
    requestedRevision: string;
    errorCode: string;
  }) {
    if (!/^[a-z0-9_]{1,64}$/.test(errorCode)) {
      throw new Error('Fuji edit failure code must be a stable lowercase identifier');
    }

    return this.db
      .updateTable('fuji_edit_asset')
      .set({ status: 'failed', lastError: errorCode })
      .where('editAssetId', '=', asUuid(editAssetId))
      .where('requestedRevision', '=', requestedRevision)
      .where('status', '=', 'pending')
      .where('pendingEdits', 'is not', null)
      .returningAll()
      .executeTakeFirst();
  }

  @ChunkedArray({ chunkSize: 4000 })
  async createAll(assets: Insertable<AssetTable>[]) {
    if (assets.length === 0) {
      return [];
    }
    const ids = await this.db
      .insertInto('asset')
      .values(assets)
      .onConflict((oc) =>
        oc.columns(['ownerId', 'libraryId', 'checksum']).where('libraryId', 'is not', null).doNothing(),
      )
      .returning('id')
      .execute();
    return ids.map(({ id }) => id);
  }

  @GenerateSql({ params: [DummyValue.UUID, { year: 2000, day: 1, month: 1 }] })
  getByDayOfYear(ownerIds: string[], { year, day, month }: YearMonthDay) {
    return this.db
      .with('res', (qb) =>
        qb
          .with('today', (qb) =>
            qb
              .selectFrom((eb) =>
                eb
                  .fn('generate_series', [
                    sql`(select date_part('year', min(("localDateTime" at time zone 'UTC')::date))::int from asset)`,
                    sql`${year - 1}`,
                  ])
                  .as('year'),
              )
              .select((eb) => eb.fn('make_date', [sql`year::int`, sql`${month}::int`, sql`${day}::int`]).as('date')),
          )
          .selectFrom('today')
          .innerJoinLateral(
            (qb) =>
              qb
                .selectFrom('asset')
                .select(['asset.id', 'asset.localDateTime'])
                .innerJoin('asset_job_status', 'asset.id', 'asset_job_status.assetId')
                .where(sql`(asset."localDateTime" at time zone 'UTC')::date`, '=', sql`today.date`)
                .where('asset.ownerId', '=', anyUuid(ownerIds))
                .where('asset.visibility', '=', AssetVisibility.Timeline)
                .where((eb) =>
                  eb.exists((qb) =>
                    qb
                      .selectFrom('asset_file')
                      .whereRef('assetId', '=', 'asset.id')
                      .where('asset_file.type', '=', AssetFileType.Preview),
                  ),
                )
                .where('asset.deletedAt', 'is', null)
                .orderBy(sql`(asset."localDateTime" at time zone 'UTC')::date`, 'desc')
                .limit(20)
                .as('a'),
            (join) => join.onTrue(),
          )
          .selectAll('a'),
      )
      .selectFrom('res')
      .select(sql<number>`date_part('year', ("localDateTime" at time zone 'UTC')::date)::int`.as('year'))
      .select((eb) => eb.fn.jsonAgg(eb.table('res')).as('assets'))
      .groupBy(sql`("localDateTime" at time zone 'UTC')::date`)
      .orderBy(sql`("localDateTime" at time zone 'UTC')::date`, 'desc')
      .execute();
  }

  @GenerateSql({ params: [[DummyValue.UUID]] })
  @ChunkedArray()
  getByIds(ids: string[]) {
    return this.db.selectFrom('asset').selectAll('asset').where('asset.id', '=', anyUuid(ids)).execute();
  }

  @GenerateSql({ params: [[DummyValue.UUID]] })
  @ChunkedArray({ paramIndex: 0 })
  getByIdsWithAllRelationsButStacks(ids: string[], viewingUserId?: string) {
    return this.db
      .selectFrom('asset')
      .selectAll('asset')
      .select(withFacesAndPeople({ viewingUserId }))
      .select(withTags)
      .$call(withExif)
      .where('asset.id', '=', anyUuid(ids))
      .execute();
  }

  @GenerateSql({ params: [DummyValue.UUID] })
  async deleteAll(ownerId: string): Promise<void> {
    await this.db.deleteFrom('asset').where('ownerId', '=', ownerId).execute();
  }

  @GenerateSql({ params: [DummyValue.UUID, DummyValue.STRING] })
  getByLibraryIdAndOriginalPath(libraryId: string, originalPath: string) {
    return this.db
      .selectFrom('asset')
      .selectAll('asset')
      .where('libraryId', '=', asUuid(libraryId))
      .where('originalPath', '=', originalPath)
      .limit(1)
      .executeTakeFirst();
  }

  @GenerateSql({ params: [DummyValue.UUID] })
  async getLivePhotoCount(motionId: string): Promise<number> {
    const [{ count }] = await this.db
      .selectFrom('asset')
      .select((eb) => eb.fn.countAll<number>().as('count'))
      .where('livePhotoVideoId', '=', asUuid(motionId))
      .execute();
    return count;
  }

  @GenerateSql()
  getFileSamples() {
    return this.db.selectFrom('asset_file').select(['assetId', 'path']).limit(sql.lit(3)).execute();
  }

  /**
  Reserve revision-qualified renderer outputs in the cleanup outbox before
  asking the sidecar to create them. A server crash can therefore leak at
  most until the reservation deadline, rather than losing the paths.
  */
  async reserveFujiRenderOutputs(assetId: string, paths: string[], availableAt: Date): Promise<void> {
    const uniquePaths = [...new Set(paths)];
    if (uniquePaths.length === 0) {
      return;
    }

    await this.db
      .insertInto('fuji_cleanup_outbox')
      .values(uniquePaths.map((path) => ({ assetId, path, availableAt })))
      .onConflict((oc) =>
        oc.column('path').doUpdateSet({
          assetId,
          availableAt,
        }),
      )
      .execute();
  }

  /**
  Publish a staged Fuji render as one independently addressable JPEG. On
  first success this creates the asset, EXIF row, files, recipe, and stack
  membership together. On later success it swaps bytes and recipe together.
  A stale request commits nothing and releases its renderer paths for cleanup.
  */
  async publishFujiEditIfCurrent({
    sourceAssetId,
    editAssetId,
    expectedRevision,
    originalFileName,
    fileSizeInByte,
    checksum,
    files,
    reservedFujiPaths,
    thumbhash,
    filmMode,
    width,
    height,
  }: {
    sourceAssetId: string;
    editAssetId: string;
    expectedRevision: string;
    originalFileName: string;
    fileSizeInByte: number;
    checksum: Buffer;
    files: EditedFileUpsert[];
    reservedFujiPaths: string[];
    thumbhash: Buffer;
    filmMode: string;
    width: number;
    height: number;
  }): Promise<PublishFujiEditResult | RejectedFujiEditResult> {
    const uniqueReservedPaths = [...new Set(reservedFujiPaths)];
    const requiredFileTypes = [AssetFileType.FullSize, AssetFileType.Preview, AssetFileType.Thumbnail];
    const fileTypes = new Set(files.map(({ type }) => type));
    const filePaths = new Set(files.map(({ path }) => path));
    const reservationPaths = new Set(uniqueReservedPaths);
    if (
      files.length !== requiredFileTypes.length ||
      fileTypes.size !== requiredFileTypes.length ||
      requiredFileTypes.some((type) => !fileTypes.has(type)) ||
      uniqueReservedPaths.length !== requiredFileTypes.length ||
      filePaths.size !== reservationPaths.size ||
      !filePaths.isSubsetOf(reservationPaths) ||
      files.some(({ path }) => !isFujiRenderedPath(path))
    ) {
      throw new Error('Fuji publication requires exactly the three reserved renderer outputs');
    }
    const requestedFullSize = files.find(({ type }) => type === AssetFileType.FullSize);
    if (!requestedFullSize?.path.endsWith('.jpeg') || fileSizeInByte <= 0 || !Number.isSafeInteger(fileSizeInByte)) {
      throw new Error('Fuji publication requires a non-empty full-size JPEG');
    }
    if (!filmMode.trim()) {
      throw new Error('Fuji publication requires a canonical film mode');
    }
    const failed = (fujiCleanupPending = uniqueReservedPaths.length > 0) => ({
      committed: false as const,
      standardPathsToDelete: [],
      fujiCleanupPending,
    });

    return this.db.transaction().execute(async (tx) => {
      const releaseReservedPaths = async () => {
        if (uniqueReservedPaths.length > 0) {
          await tx
            .updateTable('fuji_cleanup_outbox')
            .set({ availableAt: new Date() })
            .where('assetId', '=', asUuid(editAssetId))
            .where('path', 'in', uniqueReservedPaths)
            .execute();
        }
      };

      if (uniqueReservedPaths.length > 0) {
        const reservations = await tx
          .selectFrom('fuji_cleanup_outbox')
          .select('path')
          .where('assetId', '=', asUuid(editAssetId))
          .where('path', 'in', uniqueReservedPaths)
          .forUpdate()
          .execute();
        if (reservations.length !== uniqueReservedPaths.length) {
          await releaseReservedPaths();
          return failed(reservations.length > 0);
        }
      }

      const source = await tx
        .selectFrom('asset')
        .selectAll('asset')
        .where('id', '=', asUuid(sourceAssetId))
        .where('deletedAt', 'is', null)
        .forUpdate()
        .executeTakeFirst();
      const request = await tx
        .selectFrom('fuji_edit_asset')
        .selectAll('fuji_edit_asset')
        .where('sourceAssetId', '=', asUuid(sourceAssetId))
        .where('editAssetId', '=', asUuid(editAssetId))
        .where('requestedRevision', '=', expectedRevision)
        .where('status', '=', 'pending')
        .forUpdate()
        .executeTakeFirst();
      if (!source || !request?.pendingEdits || getAssetEditRevision(request.pendingEdits) !== expectedRevision) {
        await releaseReservedPaths();
        return failed();
      }

      const fullSizeFile = requestedFullSize;
      for (const file of files) {
        if (file.assetId !== editAssetId || file.isEdited !== true) {
          throw new Error('Fuji publication received a file for the wrong asset or a non-edited file');
        }
      }

      let stackId = source.stackId;
      let stackCreated = false;
      if (stackId) {
        await tx.selectFrom('stack').select('id').where('id', '=', stackId).forUpdate().executeTakeFirstOrThrow();
      } else {
        const stack = await tx
          .insertInto('stack')
          .values({ ownerId: source.ownerId, primaryAssetId: source.id })
          .returning('id')
          .executeTakeFirstOrThrow();
        stackId = stack.id;
        stackCreated = true;
        await tx.updateTable('asset').set({ stackId, updatedAt: new Date() }).where('id', '=', source.id).execute();
      }

      const sourceExif = await tx
        .selectFrom('asset_exif')
        .selectAll('asset_exif')
        .where('assetId', '=', source.id)
        .executeTakeFirst();
      const existingAsset = await tx
        .selectFrom('asset')
        .selectAll('asset')
        .where('id', '=', asUuid(editAssetId))
        .forUpdate()
        .executeTakeFirst();
      if (
        existingAsset &&
        (!request.publishedRevision ||
          existingAsset.ownerId !== source.ownerId ||
          existingAsset.libraryId !== null ||
          existingAsset.isExternal ||
          existingAsset.type !== AssetType.Image)
      ) {
        throw new Error(`Reserved Fuji edit asset ID ${editAssetId} is not the mapped generated JPEG`);
      }
      if (existingAsset && (existingAsset.deletedAt || existingAsset.status !== AssetStatus.Active)) {
        throw new Error(`Fuji edit asset ${editAssetId} is trashed or deleted and cannot be silently restored`);
      }

      // If the user moved the RAW without its generated child, repair the old
      // stack before attaching the child to the RAW's current stack. Never
      // leave a stack primary pointing at an asset that is no longer a member.
      if (existingAsset?.stackId && existingAsset.stackId !== stackId) {
        const oldStack = await tx
          .selectFrom('stack')
          .select(['id', 'primaryAssetId'])
          .where('id', '=', existingAsset.stackId)
          .forUpdate()
          .executeTakeFirst();
        if (oldStack) {
          // Lock the members whose relationship is about to change. If fewer
          // than two live assets remain after moving the generated JPEG,
          // dissolve the old stack just like the normal asset-deletion path.
          // Also repair a primary that is the moved JPEG (or is otherwise no
          // longer a live member) before attaching the JPEG to the RAW's stack.
          const remaining = await tx
            .selectFrom('asset')
            .select('id')
            .where('stackId', '=', oldStack.id)
            .where('id', '!=', asUuid(editAssetId))
            .where('deletedAt', 'is', null)
            .orderBy('id')
            .forUpdate()
            .execute();
          if (remaining.length < 2) {
            await tx.deleteFrom('stack').where('id', '=', oldStack.id).execute();
          } else if (remaining.some(({ id }) => id === oldStack.primaryAssetId)) {
            await tx.updateTable('stack').set({ updatedAt: new Date() }).where('id', '=', oldStack.id).execute();
          } else {
            await tx
              .updateTable('stack')
              .set({ primaryAssetId: remaining[0].id, updatedAt: new Date() })
              .where('id', '=', oldStack.id)
              .execute();
          }
        }
      }

      const now = new Date();
      const existingExif = existingAsset
        ? await tx
            .selectFrom('asset_exif')
            .select('fileSizeInByte')
            .where('assetId', '=', asUuid(editAssetId))
            .executeTakeFirst()
        : undefined;
      if (existingAsset) {
        await tx
          .updateTable('asset')
          .set({
            originalPath: fullSizeFile.path,
            originalFileName,
            fileModifiedAt: now,
            checksum,
            checksumAlgorithm: ChecksumAlgorithm.sha1File,
            isOffline: false,
            visibility: source.visibility,
            stackId,
            thumbhash,
            width,
            height,
            isEdited: true,
            updatedAt: now,
          })
          .where('id', '=', asUuid(editAssetId))
          .execute();
      } else {
        await tx
          .insertInto('asset')
          .values({
            id: editAssetId,
            ownerId: source.ownerId,
            type: AssetType.Image,
            originalPath: fullSizeFile.path,
            originalFileName,
            fileCreatedAt: source.fileCreatedAt,
            fileModifiedAt: now,
            localDateTime: source.localDateTime,
            checksum,
            checksumAlgorithm: ChecksumAlgorithm.sha1File,
            duration: null,
            livePhotoVideoId: null,
            libraryId: null,
            visibility: source.visibility,
            stackId,
            thumbhash,
            width,
            height,
            isEdited: true,
          })
          .execute();
      }

      await tx
        .insertInto('asset_exif')
        .values({
          assetId: editAssetId,
          make: sourceExif?.make ?? null,
          model: sourceExif?.model ?? null,
          lensModel: sourceExif?.lensModel ?? null,
          fNumber: sourceExif?.fNumber ?? null,
          focalLength: sourceExif?.focalLength ?? null,
          iso: sourceExif?.iso ?? null,
          exposureTime: sourceExif?.exposureTime ?? null,
          dateTimeOriginal: sourceExif?.dateTimeOriginal ?? source.fileCreatedAt,
          timeZone: sourceExif?.timeZone ?? null,
          latitude: sourceExif?.latitude ?? null,
          longitude: sourceExif?.longitude ?? null,
          city: sourceExif?.city ?? null,
          state: sourceExif?.state ?? null,
          country: sourceExif?.country ?? null,
          description: sourceExif?.description ?? '',
          projectionType: null,
          orientation: '1',
          filmMode,
          profileDescription: 'sRGB IEC61966-2.1',
          colorspace: 'sRGB',
          bitsPerSample: 8,
          exifImageWidth: width,
          exifImageHeight: height,
          fileSizeInByte,
        })
        .onConflict((oc) =>
          oc.column('assetId').doUpdateSet({
            exifImageWidth: width,
            exifImageHeight: height,
            orientation: '1',
            filmMode,
            profileDescription: 'sRGB IEC61966-2.1',
            colorspace: 'sRGB',
            bitsPerSample: 8,
            fileSizeInByte,
          }),
        )
        .execute();
      await tx
        .insertInto('asset_job_status')
        .values({
          assetId: editAssetId,
          metadataExtractedAt: now,
          facesRecognizedAt: null,
          duplicatesDetectedAt: null,
          ocrAt: null,
        })
        .onConflict((oc) => oc.column('assetId').doUpdateSet({ metadataExtractedAt: now }))
        .execute();

      const previousFileSize = existingExif?.fileSizeInByte ?? 0;
      const quotaDelta = fileSizeInByte - previousFileSize;
      if (quotaDelta !== 0) {
        await tx
          .updateTable('user')
          .set({ quotaUsageInBytes: sql`greatest(0, "quotaUsageInBytes" + ${quotaDelta})`, updatedAt: now })
          .where('id', '=', source.ownerId)
          .execute();
      }

      const oldFiles = existingAsset
        ? await tx
            .selectFrom('asset_file')
            .select(['id', 'path', 'type', 'isEdited', 'isProgressive', 'isTransparent'])
            .where('assetId', '=', asUuid(editAssetId))
            .where('isEdited', '=', true)
            .execute()
        : [];
      const oldPaths = new Set(oldFiles.map(({ path }) => path));
      if (existingAsset?.originalPath && existingAsset.originalPath !== fullSizeFile.path) {
        oldPaths.add(existingAsset.originalPath);
      }

      if (files.length > 0) {
        await tx
          .insertInto('asset_file')
          .values(files)
          .onConflict((oc) =>
            oc.columns(['assetId', 'type', 'isEdited']).doUpdateSet((eb) => ({
              path: eb.ref('excluded.path'),
              isProgressive: eb.ref('excluded.isProgressive'),
              isTransparent: eb.ref('excluded.isTransparent'),
            })),
          )
          .execute();
      }
      const currentFileTypes = new Set(files.map(({ type }) => type));
      const obsoleteFiles = oldFiles.filter(({ type }) => !currentFileTypes.has(type));
      if (obsoleteFiles.length > 0) {
        await tx
          .deleteFrom('asset_file')
          .where(
            'id',
            'in',
            obsoleteFiles.map(({ id }) => id),
          )
          .execute();
      }
      for (const file of files) {
        oldPaths.delete(file.path);
      }

      await tx.deleteFrom('asset_edit').where('assetId', '=', asUuid(editAssetId)).execute();
      await tx
        .insertInto('asset_edit')
        .values(
          request.pendingEdits.map((edit, sequence) => ({
            id: edit.id,
            assetId: editAssetId,
            sequence,
            action: edit.action,
            parameters: edit.parameters,
          })),
        )
        .execute();

      const publication = await tx
        .updateTable('fuji_edit_asset')
        .set({
          status: 'ready',
          pendingEdits: null,
          requestedRevision: null,
          publishedRevision: expectedRevision,
          lastError: null,
        })
        .where('sourceAssetId', '=', source.id)
        .where('requestedRevision', '=', expectedRevision)
        .returning('sourceAssetId')
        .executeTakeFirst();
      if (!publication) {
        throw new Error(`Fuji edit request ${expectedRevision} changed during publication`);
      }
      await tx.updateTable('stack').set({ updatedAt: now }).where('id', '=', stackId).execute();

      const pathsToDelete = [...oldPaths];
      const fujiPathsToDelete = pathsToDelete.filter((path) => isFujiRenderedPath(path) || isLegacyEditedPath(path));
      const standardPathsToDelete = pathsToDelete.filter((path) => !fujiPathsToDelete.includes(path));
      if (fujiPathsToDelete.length > 0) {
        await tx
          .insertInto('fuji_cleanup_outbox')
          .values(fujiPathsToDelete.map((path) => ({ assetId: editAssetId, path, availableAt: now })))
          .onConflict((oc) => oc.column('path').doUpdateSet({ assetId: editAssetId, availableAt: now }))
          .execute();
      }
      if (uniqueReservedPaths.length > 0) {
        await tx
          .deleteFrom('fuji_cleanup_outbox')
          .where('assetId', '=', asUuid(editAssetId))
          .where('path', 'in', uniqueReservedPaths)
          .execute();
      }

      return {
        committed: true,
        standardPathsToDelete,
        fujiCleanupPending: fujiPathsToDelete.length > 0,
        stackId,
        stackCreated,
        ownerId: source.ownerId,
      };
    });
  }

  /**
  Atomically compare the ordered edit IDs, swap edited asset_file rows, and
  transfer renderer-owned old paths to the durable cleanup outbox. The asset
  row lock is shared with AssetEditRepository.replaceAll().
  */
  async commitEditedFilesIfCurrent({
    assetId,
    expectedEditIds,
    files,
    reservedFujiPaths,
    deleteLegacyWithFujiRenderer,
    thumbhash,
    width,
    height,
  }: {
    assetId: string;
    expectedEditIds: string[];
    files: EditedFileUpsert[];
    reservedFujiPaths: string[];
    deleteLegacyWithFujiRenderer: boolean;
    thumbhash: Buffer;
    width: number;
    height: number;
  }): Promise<CommitEditedFilesResult> {
    const uniqueReservedPaths = [...new Set(reservedFujiPaths)];
    return this.db.transaction().execute(async (tx) => {
      const releaseReservedPaths = async () => {
        if (uniqueReservedPaths.length === 0) {
          return;
        }
        await tx
          .updateTable('fuji_cleanup_outbox')
          .set({ availableAt: new Date() })
          .where('assetId', '=', assetId)
          .where('path', 'in', uniqueReservedPaths)
          .execute();
      };

      if (uniqueReservedPaths.length > 0) {
        // Lock every reservation before taking the asset lock. Cleanup may be
        // waiting for an in-flight render in the sidecar, and must not make a
        // concurrent edit-list mutation wait behind that unrelated I/O.
        const reservations = await tx
          .selectFrom('fuji_cleanup_outbox')
          .select('path')
          .where('assetId', '=', assetId)
          .where('path', 'in', uniqueReservedPaths)
          .forUpdate()
          .execute();
        if (reservations.length !== uniqueReservedPaths.length) {
          await releaseReservedPaths();
          return {
            committed: false,
            standardPathsToDelete: [],
            fujiCleanupPending: reservations.length > 0,
          };
        }
      }

      const asset = await tx.selectFrom('asset').select('id').where('id', '=', assetId).forUpdate().executeTakeFirst();
      if (!asset) {
        await releaseReservedPaths();
        return {
          committed: false,
          standardPathsToDelete: [],
          fujiCleanupPending: uniqueReservedPaths.length > 0,
        };
      }

      const currentEdits = await tx
        .selectFrom('asset_edit')
        .select('id')
        .where('assetId', '=', assetId)
        .orderBy('sequence', 'asc')
        .execute();
      const currentEditIds = currentEdits.map(({ id }) => id);
      const isCurrent =
        currentEditIds.length === expectedEditIds.length &&
        currentEditIds.every((id, index) => id === expectedEditIds[index]);
      if (!isCurrent) {
        await releaseReservedPaths();
        return {
          committed: false,
          standardPathsToDelete: [],
          fujiCleanupPending: uniqueReservedPaths.length > 0,
        };
      }

      const oldFiles = await tx
        .selectFrom('asset_file')
        .select(['id', 'assetId', 'type', 'path', 'isEdited', 'isProgressive', 'isTransparent'])
        .where('assetId', '=', assetId)
        .where('isEdited', '=', true)
        .execute();
      const toDelete = new Set(oldFiles);
      const toUpsert: EditedFileUpsert[] = [];
      const pathsToDelete: string[] = [];

      for (const file of files) {
        if (file.assetId !== assetId || file.isEdited !== true) {
          throw new Error('Edited file commit received an invalid asset or non-edited file');
        }
        const existing = oldFiles.find((item) => item.type === file.type);
        if (existing) {
          toDelete.delete(existing);
        }
        if (
          existing?.path === file.path &&
          existing.isProgressive === file.isProgressive &&
          existing.isTransparent === file.isTransparent
        ) {
          continue;
        }

        toUpsert.push(file);
        if (existing && existing.path !== file.path) {
          pathsToDelete.push(existing.path);
        }
      }

      for (const file of toDelete) {
        pathsToDelete.push(file.path);
      }

      if (toUpsert.length > 0) {
        await tx
          .insertInto('asset_file')
          .values(toUpsert)
          .onConflict((oc) =>
            oc.columns(['assetId', 'type', 'isEdited']).doUpdateSet((eb) => ({
              path: eb.ref('excluded.path'),
              isProgressive: eb.ref('excluded.isProgressive'),
              isTransparent: eb.ref('excluded.isTransparent'),
            })),
          )
          .execute();
      }
      if (toDelete.size > 0) {
        await tx
          .deleteFrom('asset_file')
          .where(
            'id',
            'in',
            [...toDelete].map(({ id }) => id),
          )
          .execute();
      }

      const fujiPathsToDelete = pathsToDelete.filter(
        (path) => isFujiRenderedPath(path) || (deleteLegacyWithFujiRenderer && isLegacyEditedPath(path)),
      );
      const standardPathsToDelete = pathsToDelete.filter((path) => !fujiPathsToDelete.includes(path));
      if (fujiPathsToDelete.length > 0) {
        await tx
          .insertInto('fuji_cleanup_outbox')
          .values([...new Set(fujiPathsToDelete)].map((path) => ({ assetId, path, availableAt: new Date() })))
          .onConflict((oc) => oc.column('path').doUpdateSet({ availableAt: new Date() }))
          .execute();
      }

      if (uniqueReservedPaths.length > 0) {
        await tx
          .deleteFrom('fuji_cleanup_outbox')
          .where('assetId', '=', assetId)
          .where('path', 'in', uniqueReservedPaths)
          .execute();
      }

      await tx.updateTable('asset').set({ thumbhash, width, height }).where('id', '=', assetId).execute();
      return {
        committed: true,
        standardPathsToDelete,
        fujiCleanupPending: fujiPathsToDelete.length > 0,
      };
    });
  }

  /**
  Drain one locked cleanup batch. Holding the outbox row locks across the
  sidecar call makes the final asset_file reference check authoritative with
  respect to the CAS transaction above.
  */
  async drainFujiCleanup(cleanup: (paths: string[]) => Promise<void>, limit = 64): Promise<FujiCleanupDrainResult> {
    return this.db.transaction().execute(async (tx) => {
      const rows = await tx
        .selectFrom('fuji_cleanup_outbox')
        .select(['id', 'path'])
        .where('availableAt', '<=', new Date())
        .orderBy('availableAt', 'asc')
        .limit(limit)
        .forUpdate()
        .skipLocked()
        .execute();

      if (rows.length > 0) {
        const paths = rows.map(({ path }) => path);
        const referenced = await tx.selectFrom('asset_file').select('path').where('path', 'in', paths).execute();
        const referencedPaths = new Set(referenced.map(({ path }) => path));
        const cleanupPaths = paths.filter((path) => !referencedPaths.has(path));
        if (cleanupPaths.length > 0) {
          await cleanup(cleanupPaths);
        }

        await tx
          .deleteFrom('fuji_cleanup_outbox')
          .where(
            'id',
            'in',
            rows.map(({ id }) => id),
          )
          .execute();
      }

      const next = await tx
        .selectFrom('fuji_cleanup_outbox')
        .select('availableAt')
        .orderBy('availableAt', 'asc')
        .limit(1)
        .executeTakeFirst();
      return { processed: rows.length, nextAvailableAt: next?.availableAt };
    });
  }

  @GenerateSql({ params: [DummyValue.UUID] })
  getForCopy(id: string) {
    return this.db
      .selectFrom('asset')
      .select(['id', 'stackId', 'originalPath', 'isFavorite'])
      .select(withFiles)
      .where('id', '=', asUuid(id))
      .limit(1)
      .executeTakeFirst();
  }

  @GenerateSql({ params: [DummyValue.UUID] })
  getById(
    id: string,
    { exifInfo, faces, files, library, owner, smartSearch, stack, tags, edits }: GetByIdsRelations = {},
  ) {
    return this.db
      .selectFrom('asset')
      .selectAll('asset')
      .where('asset.id', '=', asUuid(id))
      .$if(!!exifInfo, withExif)
      .$if(!!faces, (qb) =>
        qb
          .select(faces?.person ? withFacesAndPeople({ viewingUserId: faces.viewingUserId! }) : withFaces)
          .$narrowType<{ faces: NotNull }>(),
      )
      .$if(!!library, (qb) => qb.select(withLibrary))
      .$if(!!owner, (qb) => qb.select(withOwner))
      .$if(!!smartSearch, withSmartSearch)
      .$if(!!stack, (qb) =>
        qb
          .leftJoin('stack', 'stack.id', 'asset.stackId')
          .$if(!stack!.assets, (qb) =>
            qb.select((eb) => eb.fn.toJson(eb.table('stack')).$castTo<Stack | null>().as('stack')),
          )
          .$if(!!stack!.assets, (qb) =>
            qb
              .leftJoinLateral(
                (eb) =>
                  eb
                    .selectFrom('asset as stacked')
                    .selectAll('stack')
                    .select(
                      sql<
                        ShallowDehydrateObject<Selectable<AssetTable>>[]
                      >`array_agg(to_json(stacked) ORDER BY stacked."fileCreatedAt" ASC)`.as('assets'),
                    )
                    .whereRef('stacked.stackId', '=', 'stack.id')
                    .whereRef('stacked.id', '!=', 'stack.primaryAssetId')
                    .where('stacked.deletedAt', 'is', null)
                    .where('stacked.visibility', '=', AssetVisibility.Timeline)
                    .groupBy('stack.id')
                    .as('stacked_assets'),
                (join) => join.on('stack.id', 'is not', null),
              )
              .select((eb) => eb.fn.toJson(eb.table('stacked_assets')).as('stack')),
          ),
      )
      .$if(!!files, (qb) => qb.select(withFiles))
      .$if(!!tags, (qb) => qb.select(withTags))
      .$if(!!edits, (qb) => qb.select(withEdits))
      .limit(1)
      .executeTakeFirst();
  }

  @GenerateSql({ params: [[DummyValue.UUID], {}] })
  @Chunked()
  async updateAll(ids: string[], options: Updateable<AssetTable>): Promise<void> {
    if (ids.length === 0) {
      return;
    }
    await this.db.updateTable('asset').set(options).where('id', '=', anyUuid(ids)).execute();
  }

  async updateByLibraryId(libraryId: string, options: Updateable<AssetTable>): Promise<void> {
    await this.db.updateTable('asset').set(options).where('libraryId', '=', asUuid(libraryId)).execute();
  }

  async update(asset: Updateable<AssetTable> & { id: string }) {
    const value = omitBy(asset, isUndefined);
    delete value.id;
    if (!isEmpty(value)) {
      return this.db
        .with('asset', (qb) => qb.updateTable('asset').set(asset).where('id', '=', asUuid(asset.id)).returningAll())
        .selectFrom('asset')
        .selectAll('asset')
        .$call(withExif)
        .$call((qb) => qb.select(withFaces))
        .$call((qb) => qb.select(withEdits))
        .executeTakeFirst();
    }

    return this.getById(asset.id, { exifInfo: true, faces: {}, edits: true });
  }

  async remove(asset: { id: string }): Promise<void> {
    await this.db.deleteFrom('asset').where('id', '=', asUuid(asset.id)).execute();
  }

  @GenerateSql({ params: [{ ownerId: DummyValue.UUID, libraryId: DummyValue.UUID, checksum: DummyValue.BUFFER }] })
  getByChecksum({ ownerId, libraryId, checksum }: AssetGetByChecksumOptions) {
    return this.db
      .selectFrom('asset')
      .selectAll('asset')
      .where('ownerId', '=', asUuid(ownerId))
      .where('checksum', '=', checksum)
      .$call((qb) => (libraryId ? qb.where('libraryId', '=', asUuid(libraryId)) : qb.where('libraryId', 'is', null)))
      .limit(1)
      .executeTakeFirst();
  }

  @GenerateSql({ params: [DummyValue.UUID, [DummyValue.BUFFER]] })
  getByChecksums(userId: string, checksums: Buffer[]) {
    return this.db
      .selectFrom('asset')
      .select(['id', 'checksum', 'deletedAt'])
      .where('ownerId', '=', asUuid(userId))
      .where('checksum', 'in', checksums)
      .execute();
  }

  @GenerateSql({ params: [DummyValue.UUID, DummyValue.BUFFER] })
  async getUploadAssetIdByChecksum(ownerId: string, checksum: Buffer): Promise<string | undefined> {
    const asset = await this.db
      .selectFrom('asset')
      .select('id')
      .where('ownerId', '=', asUuid(ownerId))
      .where('checksum', '=', checksum)
      .where('libraryId', 'is', null)
      .limit(1)
      .executeTakeFirst();

    return asset?.id;
  }

  findLivePhotoMatch(options: LivePhotoSearchOptions) {
    const { ownerId, libraryId, otherAssetId, livePhotoCID, type } = options;
    return this.db
      .selectFrom('asset')
      .select(['asset.id', 'asset.ownerId'])
      .innerJoin('asset_exif', 'asset.id', 'asset_exif.assetId')
      .where('id', '!=', asUuid(otherAssetId))
      .where('ownerId', '=', asUuid(ownerId))
      .$call((qb) => (libraryId ? qb.where('libraryId', '=', asUuid(libraryId)) : qb.where('libraryId', 'is', null)))
      .where('type', '=', type)
      .where('asset_exif.livePhotoCID', '=', livePhotoCID)
      .limit(1)
      .executeTakeFirst();
  }

  getStatistics(ownerId: string, { visibility, isFavorite, isTrashed }: AssetStatsOptions): Promise<AssetStats> {
    return this.db
      .selectFrom('asset')
      .select((eb) => eb.fn.countAll<number>().filterWhere('type', '=', AssetType.Audio).as(AssetType.Audio))
      .select((eb) => eb.fn.countAll<number>().filterWhere('type', '=', AssetType.Image).as(AssetType.Image))
      .select((eb) => eb.fn.countAll<number>().filterWhere('type', '=', AssetType.Video).as(AssetType.Video))
      .select((eb) => eb.fn.countAll<number>().filterWhere('type', '=', AssetType.Other).as(AssetType.Other))
      .where('ownerId', '=', asUuid(ownerId))
      .$if(visibility === undefined, withDefaultVisibility)
      .$if(!!visibility, (qb) => qb.where('asset.visibility', '=', visibility!))
      .$if(isFavorite !== undefined, (qb) => qb.where('isFavorite', '=', isFavorite!))
      .$if(!!isTrashed, (qb) => qb.where('asset.status', '!=', AssetStatus.Deleted))
      .where('deletedAt', isTrashed ? 'is not' : 'is', null)
      .executeTakeFirstOrThrow();
  }

  @GenerateSql({
    params: [DummyValue.UUID, { from: DummyValue.DATE, to: DummyValue.DATE, type: CalendarHeatmapType.Upload }],
  })
  getCalendarHeatmap(ownerId: string, dto: { from: Date; to: Date; type: CalendarHeatmapType }) {
    const dateColumns: Record<CalendarHeatmapType, { order: AssetOrderBy; column: 'createdAt' | 'localDateTime' }> = {
      [CalendarHeatmapType.Upload]: { order: AssetOrderBy.CreatedAt, column: 'createdAt' },
      [CalendarHeatmapType.Taken]: { order: AssetOrderBy.TakenAt, column: 'localDateTime' },
    } as const;

    const { order, column } = dateColumns[dto.type];

    const date = truncatedDate<Date>(order, 'DAY');

    return this.db
      .selectFrom('asset')
      .select(date.as('date'))
      .select((eb) => eb.fn.countAll<number>().as('count'))
      .where('ownerId', '=', asUuid(ownerId))
      .where(column, '>=', dto.from)
      .where(column, '<', dto.to)
      .where('deletedAt', 'is', null)
      .groupBy(date)
      .orderBy('date', 'asc')
      .execute();
  }

  @GenerateSql({ params: [{}, { user: { id: DummyValue.UUID } }] })
  async getTimeBuckets(options: TimeBucketOptions, auth: AuthDto): Promise<TimeBucketItem[]> {
    return this.db
      .with('asset', (qb) =>
        qb
          .selectFrom('asset')
          .select(truncatedDate<Date>(options.orderBy).as('timeBucket'))
          .$if(!!options.isTrashed, (qb) => qb.where('asset.status', '!=', AssetStatus.Deleted))
          .where('asset.deletedAt', options.isTrashed ? 'is not' : 'is', null)
          .$if(!!options.bbox, (qb) => {
            const bbox = options.bbox!;
            const circle = getBoundingCircle(bbox);

            const withBoundingCircle = qb
              .innerJoin('asset_exif', 'asset.id', 'asset_exif.assetId')
              .where(
                sql`earth_box(ll_to_earth_public(${circle.centerLatitude}, ${circle.centerLongitude}), ${circle.radius})`,
                '@>',
                sql`ll_to_earth_public(asset_exif.latitude, asset_exif.longitude)`,
              );

            return withBoundingBox(withBoundingCircle, bbox);
          })
          .$if(options.visibility === undefined, withDefaultVisibility)
          .$if(!!options.visibility, (qb) => qb.where('asset.visibility', '=', options.visibility!))
          .$if(!!options.albumId, (qb) =>
            qb
              .innerJoin('album_asset', 'asset.id', 'album_asset.assetId')
              .where('album_asset.albumId', '=', asUuid(options.albumId!)),
          )
          .$if(!!options.personId, (qb) => hasPeople(qb, [options.personId!]))
          .$if(!!options.withStacked, (qb) =>
            qb
              .leftJoin('stack', (join) =>
                join.onRef('stack.id', '=', 'asset.stackId').onRef('stack.primaryAssetId', '=', 'asset.id'),
              )
              .where((eb) => eb.or([eb('asset.stackId', 'is', null), eb(eb.table('stack'), 'is not', null)])),
          )
          .$if(!!options.userIds, (qb) =>
            qb.where((eb) => {
              // TODO this should become a shared `hasAccess` style helper once implement sharing in more places
              const isOwner = eb('asset.ownerId', '=', anyUuid(options.userIds!));
              return options.personId ? eb.or([isOwner, inSharedAlbum(auth.user.id, 'asset.id')]) : isOwner;
            }),
          )
          .$if(options.isFavorite !== undefined, (qb) =>
            qb.where((eb) => eb(timelineFavorite(eb, options), '=', options.isFavorite!)),
          )
          .$if(!!options.assetType, (qb) => qb.where('asset.type', '=', options.assetType!))
          .$if(options.isDuplicate !== undefined, (qb) =>
            qb.where('asset.duplicateId', options.isDuplicate ? 'is not' : 'is', null),
          )
          .$if(!!options.tagId, (qb) => withTagId(qb, options.tagId!))
          .$if(options.hasCoordinates !== undefined, (qb) => withCoordinatesFilter(qb, options.hasCoordinates!)),
      )
      .selectFrom('asset')
      .select(sql<string>`("timeBucket" AT TIME ZONE 'UTC')::date::text`.as('timeBucket'))
      .select((eb) => eb.fn.countAll<number>().as('count'))
      .groupBy('timeBucket')
      .orderBy('timeBucket', options.order ?? 'desc')
      .execute() as any as Promise<TimeBucketItem[]>;
  }

  @GenerateSql({
    params: [DummyValue.TIME_BUCKET, { withStacked: true }, { user: { id: DummyValue.UUID } }],
  })
  getTimeBucket(timeBucket: string, options: TimeBucketOptions, auth: AuthDto) {
    const order = options.order ?? 'desc';
    const bucket = timeBucket.replace(/^[+-]/, '');
    const query = this.db
      .with('cte', (qb) =>
        qb
          .selectFrom('asset')
          .innerJoin('asset_exif', 'asset.id', 'asset_exif.assetId')
          .select((eb) => [
            'asset.duration',
            'asset.id',
            'asset.visibility',
            sql`asset."isFavorite" and asset."ownerId" = ${auth.user.id}`.as('isFavorite'),
            sql`asset.type = 'IMAGE'`.as('isImage'),
            sql`asset."deletedAt" is not null`.as('isTrashed'),
            'asset.livePhotoVideoId',
            sql`extract(epoch from (asset."localDateTime" AT TIME ZONE 'UTC' - asset."fileCreatedAt" at time zone 'UTC'))::real / 3600`.as(
              'localOffsetHours',
            ),
            'asset.ownerId',
            'asset.status',
            sql`asset."fileCreatedAt" at time zone 'utc'`.as('fileCreatedAt'),
            sql`asset."createdAt" at time zone 'utc'`.as('createdAt'),
            'asset.updatedAt',
            eb.fn('encode', ['asset.thumbhash', sql.lit('base64')]).as('thumbhash'),
            'asset_exif.projectionType',
            eb.fn
              .coalesce(
                eb
                  .case()
                  .when(sql`asset."height" = 0 or asset."width" = 0`)
                  .then(eb.lit(1))
                  .else(sql`round(asset."width"::numeric / asset."height"::numeric, 3)`)
                  .end(),
                eb.lit(1),
              )
              .as('ratio'),
          ])
          .$if(!!options.withStacked, (qb) =>
            qb.select((eb) =>
              eb.and([timelineFavorite(eb, options), eb('asset.ownerId', '=', auth.user.id)]).as('stackIsFavorite'),
            ),
          )
          .$if(!isMetadataHidden(auth), (qb) => qb.select(['asset_exif.city', 'asset_exif.country']))
          .$if(!!options.withCoordinates, (qb) => qb.select(['asset_exif.latitude', 'asset_exif.longitude']))
          .where('asset.deletedAt', options.isTrashed ? 'is not' : 'is', null)
          .$if(options.visibility === undefined, withDefaultVisibility)
          .$if(!!options.visibility, (qb) => qb.where('asset.visibility', '=', options.visibility!))
          .$if(!!options.bbox, (qb) => {
            const bbox = options.bbox!;
            const circle = getBoundingCircle(bbox);

            const withBoundingCircle = qb.where(
              sql`earth_box(ll_to_earth_public(${circle.centerLatitude}, ${circle.centerLongitude}), ${circle.radius})`,
              '@>',
              sql`ll_to_earth_public(asset_exif.latitude, asset_exif.longitude)`,
            );

            return withBoundingBox(withBoundingCircle, bbox);
          })
          .$if(options.orderBy === AssetOrderBy.CreatedAt, (qb) =>
            qb
              .where('asset.createdAt', '>=', sql<Date>`${bucket}::timestamp AT TIME ZONE 'UTC'`)
              .where('asset.createdAt', '<', sql<Date>`(${bucket}::timestamp + interval '1 month') AT TIME ZONE 'UTC'`),
          )
          .$if(options.orderBy !== AssetOrderBy.CreatedAt, (qb) =>
            qb.where(truncatedDate(options.orderBy), '=', bucket),
          )
          .$if(!!options.albumId, (qb) =>
            qb.where((eb) =>
              eb.exists(
                eb
                  .selectFrom('album_asset')
                  .whereRef('album_asset.assetId', '=', 'asset.id')
                  .where('album_asset.albumId', '=', asUuid(options.albumId!)),
              ),
            ),
          )
          .$if(!!options.personId, (qb) => hasPeople(qb, [options.personId!]))
          .$if(!!options.userIds, (qb) =>
            qb.where((eb) => {
              const isOwner = eb('asset.ownerId', '=', anyUuid(options.userIds!));
              return options.personId ? eb.or([isOwner, inSharedAlbum(auth.user.id, 'asset.id')]) : isOwner;
            }),
          )
          .$if(options.isFavorite !== undefined, (qb) =>
            qb.where((eb) => eb(timelineFavorite(eb, options), '=', options.isFavorite!)),
          )
          .$if(options.hasCoordinates !== undefined, (qb) => withCoordinatesFilter(qb, options.hasCoordinates!))
          .$if(!!options.withStacked, (qb) =>
            qb
              .where((eb) =>
                eb.not(
                  eb.exists(
                    eb
                      .selectFrom('stack')
                      .whereRef('stack.id', '=', 'asset.stackId')
                      .whereRef('stack.primaryAssetId', '!=', 'asset.id'),
                  ),
                ),
              )
              .leftJoinLateral(
                (eb) =>
                  eb
                    .selectFrom('asset as stacked')
                    .select(sql`array[stacked."stackId"::text, count('stacked')::text]`.as('stack'))
                    .whereRef('stacked.stackId', '=', 'asset.stackId')
                    .where('stacked.deletedAt', 'is', null)
                    .where('stacked.visibility', '=', AssetVisibility.Timeline)
                    .groupBy('stacked.stackId')
                    .as('stacked_assets'),
                (join) => join.onTrue(),
              )
              .select('stack'),
          )
          .$if(!!options.assetType, (qb) => qb.where('asset.type', '=', options.assetType!))
          .$if(options.isDuplicate !== undefined, (qb) =>
            qb.where('asset.duplicateId', options.isDuplicate ? 'is not' : 'is', null),
          )
          .$if(!!options.isTrashed, (qb) => qb.where('asset.status', '!=', AssetStatus.Deleted))
          .$if(!!options.tagId, (qb) => withTagId(qb, options.tagId!))
          .orderBy(
            options.orderBy === AssetOrderBy.CreatedAt
              ? sql`"createdAt"`
              : sql`(asset."localDateTime" AT TIME ZONE 'UTC')::date`,
            order,
          )
          .orderBy('asset.fileCreatedAt', order)
          .orderBy('asset.originalFileName', order),
      )
      .with('agg', (qb) =>
        qb
          .selectFrom('cte')
          .select((eb) => [
            eb.fn.coalesce(eb.fn('array_agg', ['duration']), sql.lit('{}')).as('duration'),
            eb.fn.coalesce(eb.fn('array_agg', ['id']), sql.lit('{}')).as('id'),
            eb.fn.coalesce(eb.fn('array_agg', ['visibility']), sql.lit('{}')).as('visibility'),
            eb.fn.coalesce(eb.fn('array_agg', ['isFavorite']), sql.lit('{}')).as('isFavorite'),
            eb.fn.coalesce(eb.fn('array_agg', ['isImage']), sql.lit('{}')).as('isImage'),
            // TODO: isTrashed is redundant as it will always be all true or false depending on the options
            eb.fn.coalesce(eb.fn('array_agg', ['isTrashed']), sql.lit('{}')).as('isTrashed'),
            eb.fn.coalesce(eb.fn('array_agg', ['livePhotoVideoId']), sql.lit('{}')).as('livePhotoVideoId'),
            eb.fn.coalesce(eb.fn('array_agg', ['fileCreatedAt']), sql.lit('{}')).as('fileCreatedAt'),
            eb.fn.coalesce(eb.fn('array_agg', ['localOffsetHours']), sql.lit('{}')).as('localOffsetHours'),
            eb.fn.coalesce(eb.fn('array_agg', ['createdAt']), sql.lit('{}')).as('createdAt'),
            eb.fn.coalesce(eb.fn('array_agg', ['updatedAt']), sql.lit('{}')).as('updatedAt'),
            eb.fn.coalesce(eb.fn('array_agg', ['ownerId']), sql.lit('{}')).as('ownerId'),
            eb.fn.coalesce(eb.fn('array_agg', ['projectionType']), sql.lit('{}')).as('projectionType'),
            eb.fn.coalesce(eb.fn('array_agg', ['ratio']), sql.lit('{}')).as('ratio'),
            eb.fn.coalesce(eb.fn('array_agg', ['status']), sql.lit('{}')).as('status'),
            eb.fn.coalesce(eb.fn('array_agg', ['thumbhash']), sql.lit('{}')).as('thumbhash'),
          ])
          .$if(!isMetadataHidden(auth), (qb) =>
            qb.select((eb) => [
              eb.fn.coalesce(eb.fn('array_agg', ['city']), sql.lit('{}')).as('city'),
              eb.fn.coalesce(eb.fn('array_agg', ['country']), sql.lit('{}')).as('country'),
            ]),
          )
          .$if(!!options.withCoordinates, (qb) =>
            qb.select((eb) => [
              eb.fn.coalesce(eb.fn('array_agg', ['latitude']), sql.lit('{}')).as('latitude'),
              eb.fn.coalesce(eb.fn('array_agg', ['longitude']), sql.lit('{}')).as('longitude'),
            ]),
          )
          .$if(!!options.withStacked, (qb) =>
            qb.select((eb) => [
              eb.fn.coalesce(eb.fn('json_agg', ['stack']), sql.lit('[]')).as('stack'),
              eb.fn.coalesce(eb.fn('array_agg', ['stackIsFavorite']), sql.lit('{}')).as('stackIsFavorite'),
            ]),
          ),
      )
      .selectFrom('agg')
      .select(sql<string>`to_json(agg)::text`.as('assets'));

    return query.executeTakeFirstOrThrow();
  }

  @GenerateSql({ params: [DummyValue.UUID, { minAssetsPerField: 5, maxFields: 12 }] })
  async getAssetIdByCity(ownerId: string, { minAssetsPerField, maxFields }: AssetExploreFieldOptions) {
    const items = await this.db
      .with('cities', (qb) =>
        qb
          .selectFrom('asset_exif')
          .select('city')
          .where('city', 'is not', null)
          .groupBy('city')
          .having((eb) => eb.fn('count', [eb.ref('assetId')]), '>=', minAssetsPerField),
      )
      .selectFrom('asset')
      .innerJoin('asset_exif', 'asset.id', 'asset_exif.assetId')
      .innerJoin('cities', 'asset_exif.city', 'cities.city')
      .distinctOn('asset_exif.city')
      .select(['assetId as data', 'asset_exif.city as value'])
      .$narrowType<{ value: NotNull }>()
      .where('ownerId', '=', asUuid(ownerId))
      .where('visibility', '=', AssetVisibility.Timeline)
      .where('type', '=', AssetType.Image)
      .where('deletedAt', 'is', null)
      .limit(maxFields)
      .execute();

    return { fieldName: 'exifInfo.city', items };
  }

  @GenerateSql({ params: [DummyValue.UUID, 12] })
  async getRecentlyCreatedAssetIds(ownerId: string, maxAssets: number) {
    const items = await this.db
      .selectFrom('asset')
      .select(['id as data', 'createdAt as value'])
      .where('ownerId', '=', asUuid(ownerId))
      .where('asset.visibility', '=', AssetVisibility.Timeline)
      .where('type', '=', AssetType.Image)
      .where('deletedAt', 'is', null)
      .orderBy('value', 'desc')
      .limit(maxAssets)
      .execute();

    return { fieldName: 'createdAt', items };
  }

  async upsertFile(
    file: Pick<
      Insertable<AssetFileTable>,
      'assetId' | 'path' | 'type' | 'isEdited' | 'isProgressive' | 'isTransparent'
    >,
  ): Promise<void> {
    await this.db
      .insertInto('asset_file')
      .values(file)
      .onConflict((oc) =>
        oc.columns(['assetId', 'type', 'isEdited']).doUpdateSet((eb) => ({
          path: eb.ref('excluded.path'),
        })),
      )
      .execute();
  }

  async upsertFiles(
    files: Pick<
      Insertable<AssetFileTable>,
      'assetId' | 'path' | 'type' | 'isEdited' | 'isProgressive' | 'isTransparent'
    >[],
  ): Promise<void> {
    if (files.length === 0) {
      return;
    }

    await this.db
      .insertInto('asset_file')
      .values(files)
      .onConflict((oc) =>
        oc.columns(['assetId', 'type', 'isEdited']).doUpdateSet((eb) => ({
          path: eb.ref('excluded.path'),
          isProgressive: eb.ref('excluded.isProgressive'),
          isTransparent: eb.ref('excluded.isTransparent'),
        })),
      )
      .execute();
  }

  async deleteFile({
    assetId,
    type,
    edited,
  }: {
    assetId: string;
    type: AssetFileType;
    edited?: boolean;
  }): Promise<void> {
    await this.db
      .deleteFrom('asset_file')
      .where('assetId', '=', asUuid(assetId))
      .where('type', '=', type)
      .$if(edited !== undefined, (qb) => qb.where('isEdited', '=', edited!))
      .execute();
  }

  async deleteFiles(files: Pick<Selectable<AssetFileTable>, 'id'>[]): Promise<void> {
    if (files.length === 0) {
      return;
    }

    await this.db
      .deleteFrom('asset_file')
      .where('id', '=', anyUuid(files.map((file) => file.id)))
      .execute();
  }

  @GenerateSql({ params: [DummyValue.UUID, DummyValue.STRING] })
  getLibraryScanPage(libraryId: string, after: string) {
    return this.db
      .selectFrom('asset')
      .select(['id', 'originalPath', 'isOffline', 'status', 'fileModifiedAt'])
      .where('libraryId', '=', libraryId)
      .where('isExternal', '=', true)
      .where('originalPath', '>', after)
      .orderBy('originalPath')
      .limit(JOBS_LIBRARY_PAGINATION_SIZE)
      .execute();
  }

  async *streamLibraryScan(libraryId: string) {
    let after = '';
    while (true) {
      const page = await this.getLibraryScanPage(libraryId, after);
      const last = page.at(-1);
      if (!last) {
        return;
      }

      yield page;
      after = last.originalPath;
    }
  }

  @GenerateSql({ params: [[DummyValue.UUID], DummyValue.DATE] })
  setOffline(ids: string[], createdBefore: Date): Promise<unknown> {
    return this.db
      .updateTable('asset')
      .set((eb) => ({ isOffline: true, deletedAt: eb.fn.coalesce('deletedAt', eb.val(createdBefore)) }))
      .where('id', '=', anyUuid(ids))
      .where('createdAt', '<', createdBefore)
      .execute();
  }

  @GenerateSql({ params: [[DummyValue.UUID]] })
  setOnline(ids: string[]): Promise<unknown> {
    return this.db
      .updateTable('asset')
      .set((eb) => ({
        isOffline: false,
        deletedAt: eb.case().when('status', '=', sql.lit(AssetStatus.Trashed)).then(eb.ref('deletedAt')).end(),
      }))
      .where('id', '=', anyUuid(ids))
      .execute();
  }

  private buildGetForOriginal(ids: string[], isEdited: boolean) {
    return this.db
      .selectFrom('asset')
      .select('asset.id')
      .select('originalFileName')
      .where('asset.id', 'in', ids)
      .$if(isEdited, (qb) =>
        qb
          .leftJoin('asset_file', (join) =>
            join
              .onRef('asset.id', '=', 'asset_file.assetId')
              .on('asset_file.isEdited', '=', true)
              .on('asset_file.type', '=', AssetFileType.FullSize),
          )
          .select('asset_file.path as editedPath'),
      )
      .select('originalPath');
  }

  @GenerateSql({ params: [DummyValue.UUID, true] })
  getForOriginal(id: string, isEdited: boolean) {
    return this.buildGetForOriginal([id], isEdited).executeTakeFirstOrThrow();
  }

  @GenerateSql({ params: [[DummyValue.UUID], true] })
  getForOriginals(ids: string[], isEdited: boolean) {
    return this.buildGetForOriginal(ids, isEdited).execute();
  }

  @GenerateSql({ params: [DummyValue.UUID, AssetFileType.Preview, true] })
  async getForThumbnail(id: string, type: AssetFileType, isEdited: boolean) {
    return this.db
      .selectFrom('asset')
      .where('asset.id', '=', id)
      .leftJoin('asset_file', (join) =>
        join.onRef('asset.id', '=', 'asset_file.assetId').on('asset_file.type', '=', type),
      )
      .select(['asset.originalPath', 'asset.originalFileName', 'asset_file.path as path'])
      .orderBy('asset_file.isEdited', isEdited ? 'desc' : 'asc')
      .executeTakeFirstOrThrow();
  }

  @GenerateSql({ params: [DummyValue.UUID] })
  async getForVideo(id: string) {
    return this.db
      .selectFrom('asset')
      .select(['asset.originalPath'])
      .select((eb) => withFilePath(eb, AssetFileType.EncodedVideo).as('encodedVideoPath'))
      .where('asset.id', '=', id)
      .where('asset.type', '=', AssetType.Video)
      .executeTakeFirst();
  }

  @GenerateSql({ params: [DummyValue.UUID] })
  async getForOcr(id: string) {
    return this.db
      .selectFrom('asset')
      .where('asset.id', '=', id)
      .select(withEdits)
      .innerJoin('asset_exif', (join) => join.onRef('asset_exif.assetId', '=', 'asset.id'))
      .select(['asset_exif.exifImageWidth', 'asset_exif.exifImageHeight', 'asset_exif.orientation'])
      .executeTakeFirst();
  }

  @GenerateSql({ params: [DummyValue.UUID] })
  async getForEdit(id: string) {
    return this.db
      .selectFrom('asset')
      .select([
        'asset.ownerId',
        'asset.checksum',
        'asset.type',
        'asset.livePhotoVideoId',
        'asset.originalPath',
        'asset.originalFileName',
        'asset.isOffline',
      ])
      .where('asset.id', '=', id)
      .innerJoin('asset_exif', (join) => join.onRef('asset_exif.assetId', '=', 'asset.id'))
      .select([
        'asset_exif.exifImageWidth',
        'asset_exif.exifImageHeight',
        'asset_exif.orientation',
        'asset_exif.projectionType',
        'asset_exif.make',
        'asset_exif.model',
      ])
      .executeTakeFirst();
  }

  @GenerateSql({ params: [DummyValue.UUID] })
  async getForMetadataExtractionTags(id: string) {
    return this.db
      .selectFrom('asset_exif')
      .select('asset_exif.tags')
      .where('asset_exif.assetId', '=', id)
      .executeTakeFirst();
  }

  @GenerateSql({ params: [DummyValue.UUID] })
  async getForFaces(id: string) {
    return this.db
      .selectFrom('asset')
      .innerJoin('asset_exif', (join) => join.onRef('asset_exif.assetId', '=', 'asset.id'))
      .select(['asset_exif.exifImageHeight', 'asset_exif.exifImageWidth', 'asset_exif.orientation'])
      .select(withEdits)
      .where('asset.id', '=', id)
      .executeTakeFirstOrThrow();
  }

  @GenerateSql({ params: [DummyValue.UUID] })
  async getForUpdateTags(id: string) {
    return this.db
      .selectFrom('asset')
      .select((eb) =>
        jsonArrayFrom(
          eb
            .selectFrom('tag')
            .select('tag.value')
            .innerJoin('tag_asset', 'tag.id', 'tag_asset.tagId')
            .whereRef('asset.id', '=', 'tag_asset.assetId'),
        ).as('tags'),
      )
      .where('asset.id', '=', id)
      .executeTakeFirstOrThrow();
  }
}
