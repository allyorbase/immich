import { Kysely, sql } from 'kysely';

export async function up(db: Kysely<any>): Promise<void> {
  await sql`INSERT INTO "migration_overrides" ("name", "value") VALUES ('trigger_fuji_edit_asset_updatedAt', '{"type":"trigger","name":"fuji_edit_asset_updatedAt","sql":"CREATE OR REPLACE TRIGGER \\"fuji_edit_asset_updatedAt\\"\\n  BEFORE UPDATE ON \\"fuji_edit_asset\\"\\n  FOR EACH ROW\\n  EXECUTE FUNCTION updated_at();"}'::jsonb);`.execute(db);
}

export async function down(db: Kysely<any>): Promise<void> {
  await sql`DELETE FROM "migration_overrides" WHERE "name" = 'trigger_fuji_edit_asset_updatedAt';`.execute(db);
}
