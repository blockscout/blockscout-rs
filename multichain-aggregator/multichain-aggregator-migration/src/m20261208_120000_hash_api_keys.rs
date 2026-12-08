// SPDX-License-Identifier: LicenseRef-Blockscout

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    // API keys are validated by the SHA-256 hash of their 16 raw UUID bytes.
    // The plaintext `key` column is kept (nullable) for backward compatibility
    // with instances running the previous version; it is not read anymore and
    // can be cleared with `UPDATE api_keys SET key = NULL`.
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let sql = r#"
            ALTER TABLE api_keys ADD COLUMN key_hash bytea;
            UPDATE api_keys SET key_hash = sha256(uuid_send(key));
            ALTER TABLE api_keys ALTER COLUMN key_hash SET NOT NULL;
            ALTER TABLE api_keys ADD CONSTRAINT api_keys_key_hash_key UNIQUE (key_hash);
            ALTER TABLE api_keys ALTER COLUMN key DROP NOT NULL;
        "#;
        crate::from_sql(manager, sql).await
    }

    // Rows whose plaintext key was cleared cannot be restored and are removed.
    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let sql = r#"
            DELETE FROM api_keys WHERE key IS NULL;
            ALTER TABLE api_keys ALTER COLUMN key SET NOT NULL;
            ALTER TABLE api_keys DROP COLUMN key_hash;
        "#;
        crate::from_sql(manager, sql).await
    }
}
