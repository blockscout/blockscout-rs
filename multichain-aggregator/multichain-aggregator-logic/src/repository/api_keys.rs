// SPDX-License-Identifier: LicenseRef-Blockscout

use crate::types::ChainId;
use entity::api_keys::{Column, Entity, Model};
use sea_orm::{ColumnTrait, DatabaseConnection, DbErr, EntityTrait, QueryFilter};

pub async fn find_by_key_hash_and_chain_id(
    db: &DatabaseConnection,
    key_hash: Vec<u8>,
    chain_id: ChainId,
) -> Result<Option<Model>, DbErr> {
    Entity::find()
        .filter(Column::KeyHash.eq(key_hash))
        .filter(Column::ChainId.eq(chain_id))
        .one(db)
        .await
}
