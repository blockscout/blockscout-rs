// SPDX-License-Identifier: LicenseRef-Blockscout

use super::ChainId;
use crate::error::{ParseError, ServiceError};
use sea_orm::{DbErr, entity::prelude::Uuid};
use sha2::{Digest, Sha256};
use thiserror::Error;

#[derive(Error, Debug)]
pub enum ApiKeyError {
    #[error("invalid token: {0}")]
    InvalidToken(String),
    #[error("db error: {0}")]
    Db(#[from] DbErr),
}

#[derive(Debug, Clone)]
pub struct ApiKey {
    pub key: Uuid,
    pub chain_id: ChainId,
}

impl ApiKey {
    /// SHA-256 of the 16 raw UUID bytes; this is what `api_keys.key_hash` stores.
    /// Equivalent SQL: `sha256(uuid_send('<key>'::uuid))`.
    pub fn hash(&self) -> Vec<u8> {
        Sha256::digest(self.key.as_bytes()).to_vec()
    }
}

impl TryFrom<(&str, &str)> for ApiKey {
    type Error = ServiceError;

    fn try_from(v: (&str, &str)) -> Result<Self, Self::Error> {
        Ok(Self {
            key: Uuid::parse_str(v.0).map_err(ParseError::from)?,
            chain_id: v.1.parse().map_err(ParseError::from)?,
        })
    }
}
