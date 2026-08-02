import { Kysely, sql } from 'kysely';

export async function up(db: Kysely<any>): Promise<void> {
  await sql`
    CREATE TABLE "fuji_edit_asset" (
      "sourceAssetId" uuid NOT NULL,
      "editAssetId" uuid NOT NULL,
      "pendingEdits" jsonb,
      "requestedRevision" character varying,
      "publishedRevision" character varying,
      "lastError" character varying,
      "status" character varying NOT NULL DEFAULT 'pending',
      "createdAt" timestamp with time zone NOT NULL DEFAULT now(),
      "updatedAt" timestamp with time zone NOT NULL DEFAULT now(),
      "updateId" uuid NOT NULL DEFAULT immich_uuid_v7(),
      CONSTRAINT "fuji_edit_asset_pkey" PRIMARY KEY ("sourceAssetId"),
      CONSTRAINT "fuji_edit_asset_editAssetId_uq" UNIQUE ("editAssetId"),
      CONSTRAINT "fuji_edit_asset_sourceAssetId_fkey"
        FOREIGN KEY ("sourceAssetId") REFERENCES "asset" ("id") ON UPDATE CASCADE ON DELETE CASCADE,
      CONSTRAINT "fuji_edit_asset_status_chk"
        CHECK ("status" IN ('pending', 'ready', 'failed')),
      CONSTRAINT "fuji_edit_asset_requestedRevision_chk"
        CHECK ("requestedRevision" IS NULL OR "requestedRevision" ~ '^[0-9a-f]{64}$'),
      CONSTRAINT "fuji_edit_asset_publishedRevision_chk"
        CHECK ("publishedRevision" IS NULL OR "publishedRevision" ~ '^[0-9a-f]{64}$'),
      CONSTRAINT "fuji_edit_asset_lastError_chk"
        CHECK ("lastError" IS NULL OR "lastError" ~ '^[a-z0-9_]{1,64}$'),
      CONSTRAINT "fuji_edit_asset_pendingEdits_chk"
        CHECK (
          "pendingEdits" IS NULL
          OR (jsonb_typeof("pendingEdits") = 'array' AND jsonb_array_length("pendingEdits") > 0)
        ),
      CONSTRAINT "fuji_edit_asset_pending_state_chk"
        CHECK (
          (
            "status" = 'ready'
            AND "pendingEdits" IS NULL
            AND "requestedRevision" IS NULL
            AND "publishedRevision" IS NOT NULL
            AND "lastError" IS NULL
          )
          OR
          ("status" = 'pending' AND "pendingEdits" IS NOT NULL AND "requestedRevision" IS NOT NULL AND "lastError" IS NULL)
          OR
          ("status" = 'failed' AND "pendingEdits" IS NOT NULL AND "requestedRevision" IS NOT NULL AND "lastError" IS NOT NULL)
        )
    )
  `.execute(db);
  await sql`
    CREATE OR REPLACE TRIGGER "fuji_edit_asset_updatedAt"
    BEFORE UPDATE ON "fuji_edit_asset"
    FOR EACH ROW
    EXECUTE FUNCTION updated_at()
  `.execute(db);

  // The previous implementation attached Fuji development directly to RAF
  // assets and could persist a requested simulation even when rendering
  // failed. Remove that state so the immutable RAW always returns to its
  // original derivatives and as-shot metadata. This includes every historical
  // filename accepted by the renderer cleanup endpoint: revisioned Fuji,
  // unrevisioned Fuji, and the oldest generic edited derivative names.
  // Renderer-owned files are transferred to the durable cleanup outbox before
  // their DB rows disappear.
  await sql`
    INSERT INTO "fuji_cleanup_outbox" ("assetId", "path", "availableAt")
    SELECT DISTINCT asset."id", asset_file."path", now()
    FROM "asset"
    INNER JOIN "asset_edit" AS fuji_edit
      ON fuji_edit."assetId" = asset."id" AND fuji_edit."action" = 'fuji_develop'
    INNER JOIN "asset_file"
      ON asset_file."assetId" = asset."id" AND asset_file."isEdited" = true
    WHERE lower(asset."originalFileName") LIKE '%.raf'
      AND asset_file."path" ~ '(^|/)[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}_(fullsize|preview|thumbnail)_(fuji_([0-9a-f]{64}_)?edited|edited)[.](jpeg|webp)$'
    ON CONFLICT ("path") DO UPDATE SET
      "assetId" = excluded."assetId",
      "availableAt" = excluded."availableAt"
  `.execute(db);

  await sql`
    DELETE FROM "asset_file"
    USING "asset"
    WHERE "asset_file"."assetId" = asset."id"
      AND "asset_file"."isEdited" = true
      AND lower(asset."originalFileName") LIKE '%.raf'
      AND "asset_file"."path" ~ '(^|/)[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}_(fullsize|preview|thumbnail)_(fuji_([0-9a-f]{64}_)?edited|edited)[.](jpeg|webp)$'
      AND EXISTS (
        SELECT 1
        FROM "asset_edit" AS fuji_edit
        WHERE fuji_edit."assetId" = asset."id" AND fuji_edit."action" = 'fuji_develop'
      )
  `.execute(db);

  // The legacy publisher also marked the RAF itself edited and replaced its
  // thumbhash. Restore selection of the immutable, camera/original derivative;
  // keeping the edited flag after deleting those files would make media
  // requests look for files that no longer exist. The old thumbhash cannot be
  // reconstructed transactionally, so clear it instead of briefly displaying
  // colors from the failed/requested simulation.
  await sql`
    UPDATE "asset"
    SET "isEdited" = false, "thumbhash" = NULL, "updatedAt" = now()
    WHERE lower("originalFileName") LIKE '%.raf'
      AND EXISTS (
        SELECT 1
        FROM "asset_edit" AS fuji_edit
        WHERE fuji_edit."assetId" = "asset"."id" AND fuji_edit."action" = 'fuji_develop'
      )
  `.execute(db);

  // Direct RAW editing also replaced the asset dimensions with the rendered
  // crop/rotation. Restore the orientation-aware dimensions extracted from the
  // immutable RAF, using the same rules as the original width/height backfill.
  await sql`
    UPDATE "asset"
    SET
      "width" = CASE
        WHEN "asset_exif"."orientation" IN ('5', '6', '7', '8', '-90', '90')
          THEN "asset_exif"."exifImageHeight"
        ELSE "asset_exif"."exifImageWidth"
      END,
      "height" = CASE
        WHEN "asset_exif"."orientation" IN ('5', '6', '7', '8', '-90', '90')
          THEN "asset_exif"."exifImageWidth"
        ELSE "asset_exif"."exifImageHeight"
      END
    FROM "asset_exif"
    WHERE "asset"."id" = "asset_exif"."assetId"
      AND lower("asset"."originalFileName") LIKE '%.raf'
      AND ("asset_exif"."exifImageWidth" IS NOT NULL OR "asset_exif"."exifImageHeight" IS NOT NULL)
      AND EXISTS (
        SELECT 1
        FROM "asset_edit" AS fuji_edit
        WHERE fuji_edit."assetId" = "asset"."id" AND fuji_edit."action" = 'fuji_develop'
      )
  `.execute(db);

  // Delete the complete list, not only fuji_develop, so native edits cannot
  // be left partially applied with stale sequence/order semantics on the RAW.
  await sql`
    DELETE FROM "asset_edit"
    USING "asset"
    WHERE "asset_edit"."assetId" = asset."id"
      AND lower(asset."originalFileName") LIKE '%.raf'
      AND EXISTS (
        SELECT 1
        FROM "asset_edit" AS fuji_edit
        WHERE fuji_edit."assetId" = asset."id" AND fuji_edit."action" = 'fuji_develop'
      )
  `.execute(db);
}

export async function down(db: Kysely<any>): Promise<void> {
  await sql`DROP TABLE "fuji_edit_asset"`.execute(db);
}
