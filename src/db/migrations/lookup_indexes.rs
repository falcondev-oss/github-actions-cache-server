//! Serves a lookup's equality filters and newest-first order from one index.

use sea_orm::DbBackend;
use sea_orm_migration::prelude::*;

pub(super) struct Migration;

impl MigrationName for Migration {
    fn name(&self) -> &'static str {
        "m0003_lookup_indexes"
    }
}

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    #[expect(
        elided_lifetimes_in_paths,
        reason = "`async_trait` rejects the trait's elided lifetime spelled out"
    )]
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        // These columns exceed MySQL's 3072-byte key limit together; its `key, version` index
        // already narrows a lookup to a few rows.
        if manager.get_database_backend() == DbBackend::MySql {
            return Ok(());
        }
        manager
            .create_index(
                Index::create()
                    .name("idx_cache_entries_lookup")
                    .table("cache_entries")
                    .col("repoId")
                    .col("version")
                    .col("scope")
                    .col("key")
                    .col("updatedAt")
                    .take(),
            )
            .await
    }
}
