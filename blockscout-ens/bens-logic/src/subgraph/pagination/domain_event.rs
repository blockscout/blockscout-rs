// SPDX-License-Identifier: LicenseRef-Blockscout

use crate::entity::subgraph::domain_event::DomainEventTransaction;
use alloy::primitives::TxHash;
use std::{fmt::Display, str::FromStr};
use thiserror::Error;

/// Keyset cursor for domain history: the `(block_number, transaction_id)` of the
/// last item of the previous page. The pair is unique within a domain's history.
///
/// Serialized as `<block_number>_<0x-prefixed transaction hash>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DomainEventCursor {
    pub block_number: i32,
    pub transaction_id: TxHash,
}

impl DomainEventCursor {
    pub fn from_transaction(txn: &DomainEventTransaction) -> Result<Self, anyhow::Error> {
        let transaction_id = TxHash::try_from(txn.transaction_id.as_slice())
            .map_err(|_| anyhow::anyhow!("transaction id is not 32 bytes long"))?;
        Ok(Self {
            block_number: txn.block_number,
            transaction_id,
        })
    }
}

#[derive(Debug, Error, PartialEq, Eq)]
#[error("invalid page_token '{0}'")]
pub struct InvalidDomainEventCursor(String);

impl FromStr for DomainEventCursor {
    type Err = InvalidDomainEventCursor;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let err = || InvalidDomainEventCursor(s.to_string());
        let (block_number, transaction_id) = s.split_once('_').ok_or_else(err)?;
        let block_number = block_number.parse::<i32>().map_err(|_| err())?;
        if block_number < 0 {
            return Err(err());
        }
        let transaction_id = TxHash::from_str(transaction_id).map_err(|_| err())?;
        Ok(Self {
            block_number,
            transaction_id,
        })
    }
}

impl Display for DomainEventCursor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}_{:#x}", self.block_number, self.transaction_id)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DomainEventPaginationInput {
    pub page_size: u32,
    pub cursor: Option<DomainEventCursor>,
}

impl Default for DomainEventPaginationInput {
    fn default() -> Self {
        Self {
            page_size: 50,
            cursor: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;

    #[test]
    fn cursor_roundtrip() {
        let cursor = DomainEventCursor {
            block_number: 11862657,
            transaction_id: TxHash::from_str(
                "0xbb13efab7f1f798f63814a4d184e903e050b38c38aa407f9294079ee7b3110c9",
            )
            .unwrap(),
        };
        let token = cursor.to_string();
        assert_eq!(
            token,
            "11862657_0xbb13efab7f1f798f63814a4d184e903e050b38c38aa407f9294079ee7b3110c9"
        );
        assert_eq!(DomainEventCursor::from_str(&token).unwrap(), cursor);
    }

    #[test]
    fn cursor_rejects_garbage() {
        for token in [
            "",
            "123",
            "abc_0xbb13efab7f1f798f63814a4d184e903e050b38c38aa407f9294079ee7b3110c9",
            "-1_0xbb13efab7f1f798f63814a4d184e903e050b38c38aa407f9294079ee7b3110c9",
            "1_0xbb13",
            "1_not-hex",
        ] {
            assert!(
                DomainEventCursor::from_str(token).is_err(),
                "token '{token}' should be rejected"
            );
        }
    }
}
