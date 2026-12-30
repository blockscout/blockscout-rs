// SPDX-License-Identifier: LicenseRef-Blockscout

pub use sea_orm_migration::prelude::*;

mod m20251030_000001_initial;
mod m20260312_175120_add_stats_tables;
mod m20260508_082944_add_amb_indexer;
mod m20260720_120000_add_read_filters_and_bridge_stats;
mod m20260824_120000_add_stats_chains_by_bridge;
mod m20260910_132423_add_protocol_metadata;
mod m20260915_120000_add_xdai_and_cross_asset_stats;
mod m20261002_115013_add_write_api_audit_log;
mod m20261106_084608_add_message_address_search_indexes;
mod m20261115_011222_add_op_interop_indexer;
mod m20261229_120000_add_op_interop_confirmed_index;

pub struct Migrator;

#[async_trait::async_trait]
impl MigratorTrait for Migrator {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        vec![
            Box::new(m20251030_000001_initial::Migration),
            Box::new(m20260312_175120_add_stats_tables::Migration),
            Box::new(m20260508_082944_add_amb_indexer::Migration),
            Box::new(m20260720_120000_add_read_filters_and_bridge_stats::Migration),
            Box::new(m20260824_120000_add_stats_chains_by_bridge::Migration),
            Box::new(m20260910_132423_add_protocol_metadata::Migration),
            Box::new(m20260915_120000_add_xdai_and_cross_asset_stats::Migration),
            Box::new(m20261002_115013_add_write_api_audit_log::Migration),
            Box::new(m20261106_084608_add_message_address_search_indexes::Migration),
            Box::new(m20261115_011222_add_op_interop_indexer::Migration),
            Box::new(m20261229_120000_add_op_interop_confirmed_index::Migration),
        ]
    }
}

pub async fn from_sql(manager: &SchemaManager<'_>, content: &str) -> Result<(), DbErr> {
    manager.get_connection().execute_unprepared(content).await?;
    Ok(())
}
