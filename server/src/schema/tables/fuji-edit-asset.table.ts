import {
  Check,
  Column,
  CreateDateColumn,
  ForeignKeyColumn,
  Table,
  Unique,
  UpdateDateColumn,
  type Generated,
  type Timestamp,
} from '@immich/sql-tools';
import { UpdateIdColumn, UpdatedAtTrigger } from 'src/decorators.js';
import type { PersistedAssetEditActionItem } from 'src/dtos/editing.dto.js';
import { AssetTable } from 'src/schema/tables/asset.table.js';

export type FujiEditStatus = 'pending' | 'ready' | 'failed';

/**
Durable request/publication state for one independently rendered JPEG per
immutable Fuji RAW. `editAssetId` is reserved before the first render and
intentionally has no foreign key: the asset row does not exist until bytes
have rendered successfully.
*/
@Table('fuji_edit_asset')
@UpdatedAtTrigger('fuji_edit_asset_updatedAt')
@Unique({ columns: ['editAssetId'] })
@Check({ name: 'fuji_edit_asset_status_chk', expression: `"status" IN ('pending', 'ready', 'failed')` })
@Check({
  name: 'fuji_edit_asset_requestedRevision_chk',
  expression: `"requestedRevision" IS NULL OR "requestedRevision" ~ '^[0-9a-f]{64}$'`,
})
@Check({
  name: 'fuji_edit_asset_publishedRevision_chk',
  expression: `"publishedRevision" IS NULL OR "publishedRevision" ~ '^[0-9a-f]{64}$'`,
})
@Check({
  name: 'fuji_edit_asset_lastError_chk',
  expression: `"lastError" IS NULL OR "lastError" ~ '^[a-z0-9_]{1,64}$'`,
})
@Check({
  name: 'fuji_edit_asset_pendingEdits_chk',
  expression: `
    "pendingEdits" IS NULL
    OR (jsonb_typeof("pendingEdits") = 'array' AND jsonb_array_length("pendingEdits") > 0)
  `,
})
@Check({
  name: 'fuji_edit_asset_pending_state_chk',
  expression: `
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
  `,
})
export class FujiEditAssetTable {
  @ForeignKeyColumn(() => AssetTable, { onDelete: 'CASCADE', onUpdate: 'CASCADE', primary: true })
  sourceAssetId!: string;

  @Column({ type: 'uuid' })
  editAssetId!: string;

  @Column({ type: 'jsonb', nullable: true })
  pendingEdits!: PersistedAssetEditActionItem[] | null;

  @Column({ type: 'character varying', nullable: true })
  requestedRevision!: string | null;

  @Column({ type: 'character varying', nullable: true })
  publishedRevision!: string | null;

  /** A stable, client-safe code; never persist internal exception text here. */
  @Column({ type: 'character varying', nullable: true })
  lastError!: string | null;

  @Column({ type: 'character varying', default: 'pending' })
  status!: Generated<FujiEditStatus>;

  @CreateDateColumn()
  createdAt!: Generated<Timestamp>;

  @UpdateDateColumn()
  updatedAt!: Generated<Timestamp>;

  @UpdateIdColumn()
  updateId!: Generated<string>;
}
