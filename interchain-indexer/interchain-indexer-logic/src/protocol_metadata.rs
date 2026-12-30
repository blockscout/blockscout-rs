// SPDX-License-Identifier: LicenseRef-Blockscout

//! Sparse, protocol-specific metadata for a canonical `crosschain_messages`
//! row, stored in the `protocol_metadata` JSONB column.
//!
//! Namespaces are additive: a new concept is a new field on
//! [`ProtocolMetadata`], not a rewrite of existing ones. Whatever a given row
//! actually has is what gets serialized — see [`ProtocolMetadata::to_json_value`].
//!
//! The same namespacing reaches the Read API: [`ProtocolMetadata::render_extra`]
//! puts each public namespace under its own key in `InterchainMessage.extra`,
//! as a nested JSON object rather than a set of dotted flat keys.

use std::str::FromStr;

use chrono::NaiveDateTime;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::avalanche_data_api::AvalancheDataApiNetwork;

/// RFC 3339, millisecond precision, `Z` suffix -- the one timestamp format
/// every consumer of a stored/served xDai timestamp must agree on.
///
/// Lives here (not in `interchain-indexer-server`) because the
/// `multiple_executions` namespace's `additional_executions[].timestamp`
/// values are assembled in this crate, in
/// `message_buffer::persistence::apply_destination_execution_reconciliation`,
/// while `interchain-indexer-server/src/services/utils.rs::db_datetime_to_string`
/// formats the same kind of value for the rest of the Read API. Two
/// independent copies of `to_rfc3339_opts(...)` would drift silently the first
/// time either one changed; the server function now delegates here instead.
pub fn rfc3339_millis_z(ts: NaiveDateTime) -> String {
    ts.and_utc()
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

/// `AvalancheDataApiNetwork` derives `Serialize`/`Deserialize` without
/// `rename_all` because it also backs `AvalancheDataApiClientSettings`, a
/// config field — changing its JSON casing there is a config-surface change
/// out of scope for this task. Render/parse it here via the `AsRefStr` /
/// `EnumString` impls it already has for URL building, which are lowercase
/// and case-insensitive, so `extra`/`protocol_metadata` get "mainnet" rather
/// than the derive's default "Mainnet".
mod network_as_lowercase_str {
    use super::{AvalancheDataApiNetwork, FromStr};
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(
        network: &AvalancheDataApiNetwork,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(network.as_ref())
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<AvalancheDataApiNetwork, D::Error> {
        let s = String::deserialize(deserializer)?;
        AvalancheDataApiNetwork::from_str(&s).map_err(serde::de::Error::custom)
    }
}

/// Sparse protocol metadata for a canonical message.
///
/// Top-level keys are concept namespaces. Only what is actually present is
/// serialized: an empty container yields `{}`, which the caller must turn
/// into SQL NULL (see [`ProtocolMetadata::to_json_value`]).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProtocolMetadata {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unresolved_destination: Option<UnresolvedDestination>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub multiple_executions: Option<MultipleExecutions>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub op_interop: Option<OpInterop>,
}

/// Namespace of an OP Stack interop message (`L2ToL2CrossDomainMessenger`):
/// where this indexer saw each leg.
///
/// Unlike the other namespaces this one is **not sparse**: it is written for
/// every OP interop message, at the first flush (`nonce` + `source`), grown by
/// the flush that carries the relay (`destination`, and `executing_message`
/// when the relay was paired), and never cleared. Because the parts arrive in
/// separate flushes, the upsert merges this namespace one level deep — see
/// `message_buffer::persistence::crosschain_messages_on_conflict`.
///
/// Transaction hashes and timestamps are not repeated here: they are the
/// message's own `src_tx_hash`, `dst_tx_hash`, `init_timestamp` and
/// `last_update_timestamp`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpInterop {
    /// Full versioned `uint256` nonce as emitted, decimal.
    pub nonce: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<OpInteropLegRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub destination: Option<OpInteropLegRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub executing_message: Option<OpInteropExecutingMessage>,
    /// The relay deadline of the shown source, RFC 3339 UTC with
    /// milliseconds (`rfc3339_millis_z`), on every status.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expiry_deadline: Option<String>,
    /// The source chain's on-chain `MessageExpired`, once indexed. Written by
    /// the flush or attached to the stored row later (ADR-023).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_expired: Option<OpInteropMessageExpired>,
    /// The `RefundETH` of an expired message, once indexed. An attribute: the
    /// status stays `expired`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refund: Option<OpInteropRefund>,
    /// `true` when every active leg of the message is final, so nothing the row
    /// shows can move back; `false` before that, and for a retracted send
    /// (ADR-025). A row with `false` is not counted, and a counted row does not
    /// take one. Missing means `true`: a row from before the marker. Internal:
    /// not rendered in `extra`.
    #[serde(default, rename = "final", skip_serializing_if = "Option::is_none")]
    pub settled: Option<bool>,
}

/// SQL over the `crosschain_messages` row `row` (the table name, or `EXCLUDED`
/// in an upsert): an OP interop message whose legs are not final yet (the
/// `false` marker, ADR-025). Never NULL: a row without the marker is settled.
pub(crate) fn op_interop_not_settled_sql(row: &str) -> String {
    format!(
        "COALESCE({row}.protocol_metadata @> \
         '{{\"op_interop\": {{\"final\": false}}}}'::jsonb, false)"
    )
}

/// The `MessageExpired` log of the source chain.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpInteropMessageExpired {
    pub block_number: u64,
    /// 0x-hex, lower case.
    pub block_hash: String,
    /// Block-level log index.
    pub log_index: u64,
    /// 0x-hex, lower case.
    pub tx_hash: String,
    /// The block's timestamp, RFC 3339 UTC with milliseconds
    /// (`rfc3339_millis_z`).
    pub timestamp: String,
    /// `MessageExpired.undeliveredAt`: the destination's block timestamp the
    /// exporter stamped, decimal.
    pub undelivered_at: String,
}

/// The `RefundETH` log of the source chain's `SuperchainETHBridge`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpInteropRefund {
    pub block_number: u64,
    /// 0x-hex, lower case.
    pub block_hash: String,
    /// Block-level log index.
    pub log_index: u64,
    /// 0x-hex, lower case.
    pub tx_hash: String,
    /// The block's timestamp, RFC 3339 UTC with milliseconds.
    pub timestamp: String,
    /// `RefundETH.from`: the refunded account, 0x-hex, lower case.
    pub recipient: String,
    /// The refunded amount in wei, decimal.
    pub amount: String,
}

/// Where one leg's messenger log (`SentMessage` or `RelayedMessage`) was seen.
/// Legs carry their safety; a retracted relay stays as `destination`, with its
/// `tx_hash`, until a re-relay replaces it (ADR-022).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpInteropLegRef {
    pub block_number: u64,
    /// 0x-hex, lower case.
    pub block_hash: String,
    /// Block-level log index.
    pub log_index: u64,
    /// The leg's journal state. Stored metadata written before the overlay
    /// has none; it was read at or below the confirmation tag.
    #[serde(default)]
    pub safety: OpInteropEventState,
    /// The leg's transaction hash, 0x-hex. Only on a retracted destination,
    /// whose transaction is no longer the message's `dst_tx_hash`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tx_hash: Option<String>,
}

/// The `CrossL2Inbox.ExecutingMessage` log a relay was paired with. Absent for
/// a relay that could not be paired.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpInteropExecutingMessage {
    /// `ExecutingMessage.msgHash`: the hash of the source *log*, not the
    /// message hash. 0x-hex.
    pub msg_hash: String,
    /// Index of the `ExecutingMessage` log in the destination block.
    pub log_index: u64,
    pub identifier: OpInteropIdentifier,
}

/// The on-chain `Identifier` struct verbatim; `uint256` members as decimal
/// strings.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpInteropIdentifier {
    pub origin: String,
    pub chain_id: String,
    pub block_number: String,
    pub log_index: String,
    pub timestamp: String,
}

/// The journal state of an `op_interop_events` row and, from the overlay on,
/// of a buffered message leg; rendered as a leg's `safety` in
/// `extra.op_interop`. A confirmed read moves any state to `Confirmed`; the
/// sweep and the overlay move `Provisional -> Retracted`; an overlay read moves
/// `Retracted -> Provisional` (ADR-026); only the final re-read moves
/// `Confirmed -> Retracted` (ADR-025).
///
/// `Confirmed` is the default: every row and leg stored before the overlay
/// existed was read at or below the confirmation tag.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OpInteropEventState {
    /// Read above the confirmation tag by the optimistic overlay.
    Provisional,
    /// Delivered by the confirmed stream of the log's own chain.
    #[default]
    Confirmed,
    /// The canonical chain does not hold the log: its block was replaced.
    Retracted,
}

impl OpInteropEventState {
    /// The `op_interop_events.state` value, also the serde name.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Provisional => "provisional",
            Self::Confirmed => "confirmed",
            Self::Retracted => "retracted",
        }
    }

    /// The inverse of `as_str`; `None` for anything else.
    pub fn parse(value: &str) -> Option<Self> {
        [Self::Provisional, Self::Confirmed, Self::Retracted]
            .into_iter()
            .find(|state| state.as_str() == value)
    }
}

/// Namespace for a canonical message that has been executed on its
/// destination chain more than once. The array holds only the **later**
/// executions -- the canonical one stays exactly where it always was,
/// `InterchainMessage.dst_tx_hash`, and is never duplicated here.
///
/// Shape mirrors [`UnresolvedDestination`]: a universal core
/// (`additional_executions`) plus a flattened protocol discriminant, in the
/// same flat JSON object.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MultipleExecutions {
    pub additional_executions: Vec<AdditionalExecution>,
    #[serde(flatten)]
    pub protocol: MultipleExecutionsProtocol,
}

/// Internally tagged, matching [`UnresolvedDestinationProtocol`]'s shape.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "protocol", rename_all = "snake_case")]
pub enum MultipleExecutionsProtocol {
    /// Renamed explicitly: `rename_all = "snake_case"` would spell this
    /// variant `x_dai`, and the public JSON of this namespace is `xdai`
    /// (`PublicMetadata::extra_value` below, and the task contract it
    /// implements). Without the rename the same discriminant is spelled two
    /// ways -- `x_dai` in `crosschain_messages.protocol_metadata` and `xdai`
    /// in the API -- which is confusing on its own and is a live trap for any
    /// future change that renders the namespace by reusing `Serialize`
    /// instead of the explicit builder.
    #[serde(rename = "xdai")]
    XDai(XDaiMultipleExecutions),
}

/// No fields of its own today -- xDai has nothing beyond the universal
/// `additional_executions` array. Kept as a struct (not a unit variant) so a
/// future xDai-specific field has somewhere to go without changing the enum
/// shape or the public JSON's `protocol` tag.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct XDaiMultipleExecutions {}

/// One later destination execution. Exactly two fields, by design: no block
/// number (nothing for a client to do with it), no chain id (already on
/// `InterchainMessage.dst_chain_id`), no indication of which raw identity kind
/// was observed (an internal `amb_message_anomalies` concern).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdditionalExecution {
    /// 0x-hex, lower case.
    pub transaction_hash: String,
    /// RFC 3339, milliseconds, `Z` -- the same rendering as `send_timestamp`
    /// (and every other served timestamp); see [`rfc3339_millis_z`].
    pub timestamp: String,
}

/// Universal core of the "destination did not resolve" concept. Identical
/// across bridges; everything protocol-specific lives in `protocol`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnresolvedDestination {
    /// Verbatim on both directions: whatever the indexer wrote is what the
    /// Read API serves. Deliberately a `String` and not [`UnresolvedReason`]
    /// — nothing reads this field back to branch on it (the upsert merge is
    /// pure SQL and never parses the column), so decoding it into a closed
    /// enum would only buy the ability to *lose* a row's diagnostics when
    /// the wording changes. The vocabulary is constrained where it is
    /// written, by [`UnresolvedReason::as_str`], not where it is read.
    pub reason: String,
    #[serde(flatten)]
    pub protocol: UnresolvedDestinationProtocol,
}

/// Closed, universal set of reasons a destination failed to resolve — the
/// **write-side** vocabulary. Classification produces one of these; storage
/// and serving see only the string it renders to, so this type has no serde
/// impl and changing the wording can never fail to read an existing row.
///
/// Keep the wording protocol-neutral: this is the universal core of the
/// concept, and every bridge that reuses it will be described by these same
/// sentences. Keep it human-readable too — the string is served verbatim to
/// API clients, with no lookup table on their side.
///
/// Not to be confused with the `outcome` label on
/// `AVALANCHE_DESTINATION_RESOLUTION_TOTAL`, which stays snake_case: a
/// metric label is a machine-side dimension, not display text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnresolvedReason {
    /// The protocol registry does not know this identifier.
    UnknownIdentifier,
    /// The identifier is known to the registry, but no chain id is attached
    /// to it.
    NoChainId,
}

impl UnresolvedReason {
    /// The text written into `protocol_metadata`, and from there served in
    /// `extra` unchanged. The only place a reason's wording is defined.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::UnknownIdentifier => "Unable to resolve the destination chain",
            Self::NoChainId => "The destination chain has no EVM chain ID",
        }
    }
}

/// Internally tagged: the `protocol` discriminant sits alongside the
/// variant's own fields, so the JSON stays flat.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "protocol", rename_all = "snake_case")]
pub enum UnresolvedDestinationProtocol {
    AvalancheIcm(AvalancheIcmDestination),
}

/// Fields named the way the protocol itself names them.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AvalancheIcmDestination {
    /// `destinationBlockchainID` from the event, 0x-hex.
    pub blockchain_id: String,
    /// The same value in CB58 — the form Avalanche tooling shows it in, and
    /// the form the Data API looks it up by.
    pub blockchain_id_cb58: String,
    /// The Avalanche Data API network the lookup was performed against.
    #[serde(with = "network_as_lowercase_str")]
    pub network: AvalancheDataApiNetwork,
}

/// Namespace that is allowed to be handed to a client.
///
/// Default-deny: a namespace without this impl cannot be rendered into
/// `InterchainMessage.extra` without deliberately writing an impl. Internal
/// indexer metadata simply does not implement the trait — and so cannot leak.
pub trait PublicMetadata {
    /// The namespace's key in `extra`. Matches its name in JSON.
    const EXTRA_KEY: &'static str;

    /// The namespace's public JSON object, exactly as a client sees it under
    /// [`Self::EXTRA_KEY`]. Built field by field on purpose: the stored
    /// payload may grow fields that must not be served, so `Serialize` on the
    /// storage type is deliberately not reused here.
    ///
    /// It holds no JSON numbers: an integer goes out as a decimal string
    /// ([`decimal`]).
    fn extra_value(&self) -> Value;
}

/// An integer for `extra`, as a decimal string. `extra` is served as a
/// `google.protobuf.Struct`, whose only number type is a double, so a JSON
/// number would reach a client as `630285.0`.
fn decimal(value: u64) -> Value {
    Value::String(value.to_string())
}

impl PublicMetadata for UnresolvedDestination {
    const EXTRA_KEY: &'static str = "unresolved_destination";

    fn extra_value(&self) -> Value {
        let mut out = Map::new();
        out.insert("reason".to_string(), self.reason.clone().into());
        match &self.protocol {
            UnresolvedDestinationProtocol::AvalancheIcm(avalanche) => {
                out.insert("protocol".to_string(), "avalanche_icm".into());
                out.insert(
                    "blockchain_id".to_string(),
                    avalanche.blockchain_id.clone().into(),
                );
                out.insert(
                    "blockchain_id_cb58".to_string(),
                    avalanche.blockchain_id_cb58.clone().into(),
                );
                out.insert(
                    "network".to_string(),
                    avalanche.network.as_ref().to_string().into(),
                );
            }
        }
        Value::Object(out)
    }
}

impl PublicMetadata for MultipleExecutions {
    const EXTRA_KEY: &'static str = "multiple_executions";

    fn extra_value(&self) -> Value {
        let mut out = Map::new();
        match &self.protocol {
            MultipleExecutionsProtocol::XDai(XDaiMultipleExecutions {}) => {
                out.insert("protocol".to_string(), "xdai".into());
            }
        }
        out.insert(
            "additional_executions".to_string(),
            Value::Array(
                self.additional_executions
                    .iter()
                    .map(|execution| {
                        let mut entry = Map::new();
                        entry.insert(
                            "transaction_hash".to_string(),
                            execution.transaction_hash.clone().into(),
                        );
                        entry.insert("timestamp".to_string(), execution.timestamp.clone().into());
                        Value::Object(entry)
                    })
                    .collect(),
            ),
        );
        Value::Object(out)
    }
}

impl OpInteropLegRef {
    fn extra_value(&self) -> Value {
        let mut out = Map::new();
        out.insert("block_number".to_string(), decimal(self.block_number));
        out.insert("block_hash".to_string(), self.block_hash.clone().into());
        out.insert("log_index".to_string(), decimal(self.log_index));
        out.insert("safety".to_string(), self.safety.as_str().into());
        if let Some(tx_hash) = &self.tx_hash {
            out.insert("tx_hash".to_string(), tx_hash.clone().into());
        }
        Value::Object(out)
    }
}

impl OpInteropMessageExpired {
    fn extra_value(&self) -> Value {
        let mut out = Map::new();
        out.insert("block_number".to_string(), decimal(self.block_number));
        out.insert("block_hash".to_string(), self.block_hash.clone().into());
        out.insert("log_index".to_string(), decimal(self.log_index));
        out.insert("tx_hash".to_string(), self.tx_hash.clone().into());
        out.insert("timestamp".to_string(), self.timestamp.clone().into());
        out.insert(
            "undelivered_at".to_string(),
            self.undelivered_at.clone().into(),
        );
        Value::Object(out)
    }
}

impl OpInteropRefund {
    fn extra_value(&self) -> Value {
        let mut out = Map::new();
        out.insert("block_number".to_string(), decimal(self.block_number));
        out.insert("block_hash".to_string(), self.block_hash.clone().into());
        out.insert("log_index".to_string(), decimal(self.log_index));
        out.insert("tx_hash".to_string(), self.tx_hash.clone().into());
        out.insert("timestamp".to_string(), self.timestamp.clone().into());
        out.insert("recipient".to_string(), self.recipient.clone().into());
        out.insert("amount".to_string(), self.amount.clone().into());
        Value::Object(out)
    }
}

impl PublicMetadata for OpInterop {
    const EXTRA_KEY: &'static str = "op_interop";

    /// Every stored field is public except the `final` marker. Absent parts are
    /// omitted, never `null`.
    fn extra_value(&self) -> Value {
        let mut out = Map::new();
        out.insert("nonce".to_string(), self.nonce.clone().into());
        if let Some(source) = &self.source {
            out.insert("source".to_string(), source.extra_value());
        }
        if let Some(destination) = &self.destination {
            out.insert("destination".to_string(), destination.extra_value());
        }
        if let Some(expiry_deadline) = &self.expiry_deadline {
            out.insert(
                "expiry_deadline".to_string(),
                expiry_deadline.clone().into(),
            );
        }
        if let Some(message_expired) = &self.message_expired {
            out.insert("message_expired".to_string(), message_expired.extra_value());
        }
        if let Some(refund) = &self.refund {
            out.insert("refund".to_string(), refund.extra_value());
        }
        if let Some(executing_message) = &self.executing_message {
            let identifier = &executing_message.identifier;
            let mut identifier_out = Map::new();
            identifier_out.insert("origin".to_string(), identifier.origin.clone().into());
            identifier_out.insert("chain_id".to_string(), identifier.chain_id.clone().into());
            identifier_out.insert(
                "block_number".to_string(),
                identifier.block_number.clone().into(),
            );
            identifier_out.insert("log_index".to_string(), identifier.log_index.clone().into());
            identifier_out.insert("timestamp".to_string(), identifier.timestamp.clone().into());

            let mut executing_out = Map::new();
            executing_out.insert(
                "msg_hash".to_string(),
                executing_message.msg_hash.clone().into(),
            );
            executing_out.insert(
                "log_index".to_string(),
                decimal(executing_message.log_index),
            );
            executing_out.insert("identifier".to_string(), Value::Object(identifier_out));
            out.insert(
                "executing_message".to_string(),
                Value::Object(executing_out),
            );
        }
        Value::Object(out)
    }
}

impl ProtocolMetadata {
    /// `None` when the container is empty — the column must stay SQL NULL.
    /// An empty `{}` object must never reach the database.
    pub fn to_json_value(&self) -> Option<serde_json::Value> {
        if *self == Self::default() {
            return None;
        }
        serde_json::to_value(self).ok()
    }

    /// Tolerant read: a malformed or unfamiliar value never fails the
    /// request. On error, `tracing::warn!` and `None` — the error text is
    /// never surfaced to callers (`error-handling.md`: no internal details in
    /// API responses).
    pub fn from_json_value(value: Option<serde_json::Value>) -> Option<Self> {
        let value = value?;
        match serde_json::from_value(value) {
            Ok(metadata) => Some(metadata),
            Err(err) => {
                tracing::warn!(err = ?err, "failed to deserialize protocol_metadata");
                None
            }
        }
    }

    /// Explicit public render, only via [`PublicMetadata`]. One entry per
    /// present namespace, each holding that namespace's own JSON object.
    pub fn render_extra(&self) -> Map<String, Value> {
        let mut out = Map::new();
        if let Some(unresolved_destination) = &self.unresolved_destination {
            out.insert(
                UnresolvedDestination::EXTRA_KEY.to_string(),
                unresolved_destination.extra_value(),
            );
        }
        if let Some(multiple_executions) = &self.multiple_executions {
            out.insert(
                MultipleExecutions::EXTRA_KEY.to_string(),
                multiple_executions.extra_value(),
            );
        }
        if let Some(op_interop) = &self.op_interop {
            out.insert(OpInterop::EXTRA_KEY.to_string(), op_interop.extra_value());
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    fn sample() -> ProtocolMetadata {
        ProtocolMetadata {
            unresolved_destination: Some(UnresolvedDestination {
                reason: UnresolvedReason::UnknownIdentifier.as_str().to_owned(),
                protocol: UnresolvedDestinationProtocol::AvalancheIcm(AvalancheIcmDestination {
                    blockchain_id:
                        "0x7fc93d85c6d62c5b2ac0b519c87010ea5294012d1e407030d6acd0021cac10d5"
                            .to_string(),
                    blockchain_id_cb58: "yH8D7ThNJkxmtkuv2jgBa4P1Rn3Qpr4pPr7QYNfcdoS6k6HWp"
                        .to_string(),
                    network: AvalancheDataApiNetwork::Mainnet,
                }),
            }),
            ..Default::default()
        }
    }

    #[test]
    fn round_trip_serializes_flat_with_reason_and_protocol_fields_at_same_level() {
        let metadata = sample();
        let value = metadata.to_json_value().expect("non-empty metadata");
        let expected = serde_json::json!({
            "unresolved_destination": {
                "reason": "Unable to resolve the destination chain",
                "protocol": "avalanche_icm",
                "blockchain_id": "0x7fc93d85c6d62c5b2ac0b519c87010ea5294012d1e407030d6acd0021cac10d5",
                "blockchain_id_cb58": "yH8D7ThNJkxmtkuv2jgBa4P1Rn3Qpr4pPr7QYNfcdoS6k6HWp",
                "network": "mainnet",
            }
        });
        assert_eq!(value, expected);

        let round_tripped = ProtocolMetadata::from_json_value(Some(value)).expect("decodes");
        assert_eq!(round_tripped, metadata);
    }

    #[test]
    fn empty_container_has_no_json_value() {
        assert_eq!(ProtocolMetadata::default().to_json_value(), None);
    }

    #[test]
    fn render_extra_nests_the_namespace_as_one_json_object() {
        let extra = Value::Object(sample().render_extra());
        let expected = serde_json::json!({
            "unresolved_destination": {
                "reason": "Unable to resolve the destination chain",
                "protocol": "avalanche_icm",
                "blockchain_id":
                    "0x7fc93d85c6d62c5b2ac0b519c87010ea5294012d1e407030d6acd0021cac10d5",
                "blockchain_id_cb58": "yH8D7ThNJkxmtkuv2jgBa4P1Rn3Qpr4pPr7QYNfcdoS6k6HWp",
                "network": "mainnet",
            }
        });
        assert_eq!(extra, expected);
    }

    /// Whatever sits in the column is what `extra` serves — the reason is
    /// never re-derived from the reading code's own vocabulary. Covers the
    /// snake_case spelling this field shipped with, a reason a newer indexer
    /// might write, and today's wording.
    #[rstest]
    #[case("unknown_identifier")]
    #[case("some_future_reason_this_build_never_heard_of")]
    #[case("Unable to resolve the destination chain")]
    fn stored_reason_is_served_verbatim(#[case] stored: &str) {
        let value = serde_json::json!({
            "unresolved_destination": {
                "reason": stored,
                "protocol": "avalanche_icm",
                "blockchain_id": "0xaa",
                "blockchain_id_cb58": "cb58-placeholder",
                "network": "mainnet",
            }
        });
        let metadata = ProtocolMetadata::from_json_value(Some(value)).expect("decodes");
        let unresolved = metadata
            .unresolved_destination
            .expect("namespace is present");
        assert_eq!(unresolved.reason, stored);
        assert_eq!(
            unresolved.extra_value()["reason"],
            serde_json::json!(stored),
            "the Read API must not rewrite a stored reason"
        );
    }

    /// The write path is where the vocabulary is constrained: every variant
    /// renders to the sentence it is served as.
    #[test]
    fn every_reason_variant_renders_its_own_sentence() {
        assert_eq!(
            UnresolvedReason::UnknownIdentifier.as_str(),
            "Unable to resolve the destination chain"
        );
        assert_eq!(
            UnresolvedReason::NoChainId.as_str(),
            "The destination chain has no EVM chain ID"
        );
    }

    #[test]
    fn render_extra_of_empty_container_is_empty() {
        assert!(ProtocolMetadata::default().render_extra().is_empty());
    }

    #[test]
    fn unknown_top_level_namespace_is_ignored_on_read_and_absent_from_extra() {
        let value = serde_json::json!({
            "some_future_namespace": {"foo": "bar"}
        });
        let metadata = ProtocolMetadata::from_json_value(Some(value)).expect("decodes");
        assert_eq!(metadata, ProtocolMetadata::default());
        assert!(metadata.render_extra().is_empty());
    }

    #[test]
    fn unknown_protocol_tag_fails_to_decode_without_panicking() {
        let value = serde_json::json!({
            "unresolved_destination": {
                "reason": "Unable to resolve the destination chain",
                "protocol": "some_other_protocol",
                "foo": "bar",
            }
        });
        assert_eq!(ProtocolMetadata::from_json_value(Some(value)), None);
    }

    // --- `multiple_executions` namespace ---

    fn multiple_executions_sample() -> ProtocolMetadata {
        ProtocolMetadata {
            multiple_executions: Some(MultipleExecutions {
                additional_executions: vec![AdditionalExecution {
                    transaction_hash:
                        "0x2e50d68b6d0bc152a0503e6782adcfead09fe9de98eabd852d4055d15efe2512"
                            .to_string(),
                    timestamp: "2025-07-17T20:52:50.000Z".to_string(),
                }],
                protocol: MultipleExecutionsProtocol::XDai(XDaiMultipleExecutions {}),
            }),
            ..Default::default()
        }
    }

    /// Written first, per the task's instruction: if `#[serde(flatten)]` over
    /// an internally tagged enum with an empty payload struct does not
    /// round-trip, the fallback is a unit variant `XDai` instead of
    /// `XDai(XDaiMultipleExecutions)` -- the public JSON is identical either
    /// way, only the Rust shape changes.
    #[test]
    fn multiple_executions_round_trips() {
        let metadata = multiple_executions_sample();
        let value = metadata.to_json_value().expect("non-empty metadata");
        let round_tripped = ProtocolMetadata::from_json_value(Some(value)).expect("decodes");
        assert_eq!(round_tripped, metadata);
    }

    /// The exact documented JSON shape: two fields per entry, `protocol` at
    /// the top of the namespace object, no block number, no chain id, no
    /// alias-kind indicator.
    #[test]
    fn render_extra_renders_the_documented_multiple_executions_json() {
        let extra = Value::Object(multiple_executions_sample().render_extra());
        let expected = serde_json::json!({
            "multiple_executions": {
                "protocol": "xdai",
                "additional_executions": [
                    {
                        "transaction_hash": "0x2e50d68b6d0bc152a0503e6782adcfead09fe9de98eabd852d4055d15efe2512",
                        "timestamp": "2025-07-17T20:52:50.000Z"
                    }
                ]
            }
        });
        assert_eq!(extra, expected);
    }

    /// The stored discriminant and the rendered one must be the same string.
    /// They are produced by two independent code paths -- `Serialize` for the
    /// JSONB column, an explicit `Map` builder for the API -- so nothing but a
    /// test keeps them from drifting apart.
    #[test]
    fn stored_and_rendered_protocol_discriminants_agree() {
        let metadata = multiple_executions_sample();
        let stored = metadata.to_json_value().expect("non-empty metadata");
        let stored_tag = stored
            .pointer("/multiple_executions/protocol")
            .expect("stored namespace carries the discriminant");
        let rendered = Value::Object(metadata.render_extra());
        let rendered_tag = rendered
            .pointer("/multiple_executions/protocol")
            .expect("rendered namespace carries the discriminant");
        assert_eq!(stored_tag, "xdai");
        assert_eq!(stored_tag, rendered_tag);
    }

    #[test]
    fn multiple_executions_absent_from_default_metadata() {
        assert_eq!(ProtocolMetadata::default().to_json_value(), None);
        assert!(ProtocolMetadata::default().render_extra().is_empty());
    }

    #[test]
    fn test_op_interop_event_state_round_trips() {
        for state in [
            OpInteropEventState::Provisional,
            OpInteropEventState::Confirmed,
            OpInteropEventState::Retracted,
        ] {
            assert_eq!(OpInteropEventState::parse(state.as_str()), Some(state));
            assert_eq!(
                serde_json::to_value(state).unwrap(),
                serde_json::json!(state.as_str())
            );
            // Rendered into SQL literals: must stay plain identifiers.
            assert!(
                !state.as_str().is_empty()
                    && state
                        .as_str()
                        .chars()
                        .all(|c| c.is_ascii_lowercase() || c == '_'),
                "state label {} must match [a-z_]+",
                state.as_str()
            );
        }
        assert_eq!(
            OpInteropEventState::default(),
            OpInteropEventState::Confirmed
        );
        assert_eq!(OpInteropEventState::parse("finalized"), None);
    }

    // --- `op_interop` namespace ---

    fn op_interop_source() -> OpInteropLegRef {
        OpInteropLegRef {
            block_number: 498_922,
            block_hash: "0x8580247817bcfdd8f258ebd2f9a73aeddb4b87953114a723da65206fa002c8b5"
                .to_string(),
            log_index: 1,
            safety: OpInteropEventState::Confirmed,
            tx_hash: None,
        }
    }

    fn op_interop_initiated() -> ProtocolMetadata {
        ProtocolMetadata {
            op_interop: Some(OpInterop {
                nonce: "0".to_string(),
                source: Some(op_interop_source()),
                destination: None,
                executing_message: None,
                expiry_deadline: None,
                message_expired: None,
                refund: None,
                settled: None,
            }),
            ..Default::default()
        }
    }

    fn op_interop_completed() -> ProtocolMetadata {
        ProtocolMetadata {
            op_interop: Some(OpInterop {
                nonce: "0".to_string(),
                source: Some(op_interop_source()),
                destination: Some(OpInteropLegRef {
                    block_number: 895_701,
                    block_hash:
                        "0x7ea9e26557b70150ae7360da608f0f231e30397b4e5b4c98f4edd431d6630c73"
                            .to_string(),
                    log_index: 3,
                    safety: OpInteropEventState::Confirmed,
                    tx_hash: None,
                }),
                executing_message: Some(OpInteropExecutingMessage {
                    msg_hash: "0xbb39b9f3ce34b43c1ae2bcc42aa7a2ceb451b20cdd22f2396d2ea6ce16bf31fb"
                        .to_string(),
                    log_index: 0,
                    identifier: OpInteropIdentifier {
                        origin: "0x4200000000000000000000000000000000000023".to_string(),
                        chain_id: "420130019".to_string(),
                        block_number: "498922".to_string(),
                        log_index: "1".to_string(),
                        timestamp: "1794670098".to_string(),
                    },
                }),
                expiry_deadline: Some("2026-11-25T10:00:00.000Z".to_string()),
                message_expired: None,
                refund: None,
                settled: Some(true),
            }),
            ..Default::default()
        }
    }

    /// The documented shape of a completed message, as parsed JSON: key order
    /// is not part of the contract (`extra` is a `google.protobuf.Struct`).
    fn op_interop_completed_json() -> Value {
        serde_json::json!({
            "nonce": "0",
            "source": {
                "block_number": 498922,
                "block_hash": "0x8580247817bcfdd8f258ebd2f9a73aeddb4b87953114a723da65206fa002c8b5",
                "log_index": 1,
                "safety": "confirmed"
            },
            "destination": {
                "block_number": 895701,
                "block_hash": "0x7ea9e26557b70150ae7360da608f0f231e30397b4e5b4c98f4edd431d6630c73",
                "log_index": 3,
                "safety": "confirmed"
            },
            "executing_message": {
                "msg_hash": "0xbb39b9f3ce34b43c1ae2bcc42aa7a2ceb451b20cdd22f2396d2ea6ce16bf31fb",
                "log_index": 0,
                "identifier": {
                    "origin": "0x4200000000000000000000000000000000000023",
                    "chain_id": "420130019",
                    "block_number": "498922",
                    "log_index": "1",
                    "timestamp": "1794670098"
                }
            },
            "final": true,
            "expiry_deadline": "2026-11-25T10:00:00.000Z"
        })
    }

    /// `op_interop_completed_json` as served in `extra`: the same fields, with
    /// every integer as a decimal string.
    fn op_interop_completed_extra_json() -> Value {
        serde_json::json!({
            "nonce": "0",
            "source": {
                "block_number": "498922",
                "block_hash": "0x8580247817bcfdd8f258ebd2f9a73aeddb4b87953114a723da65206fa002c8b5",
                "log_index": "1",
                "safety": "confirmed"
            },
            "destination": {
                "block_number": "895701",
                "block_hash": "0x7ea9e26557b70150ae7360da608f0f231e30397b4e5b4c98f4edd431d6630c73",
                "log_index": "3",
                "safety": "confirmed"
            },
            "executing_message": {
                "msg_hash": "0xbb39b9f3ce34b43c1ae2bcc42aa7a2ceb451b20cdd22f2396d2ea6ce16bf31fb",
                "log_index": "0",
                "identifier": {
                    "origin": "0x4200000000000000000000000000000000000023",
                    "chain_id": "420130019",
                    "block_number": "498922",
                    "log_index": "1",
                    "timestamp": "1794670098"
                }
            },
            "expiry_deadline": "2026-11-25T10:00:00.000Z"
        })
    }

    #[test]
    fn test_op_interop_metadata_serializes_sparsely() {
        let initiated = op_interop_initiated()
            .to_json_value()
            .expect("non-empty metadata");
        assert_eq!(
            initiated,
            serde_json::json!({
                "op_interop": {
                    "nonce": "0",
                    "source": {
                        "block_number": 498922,
                        "block_hash": "0x8580247817bcfdd8f258ebd2f9a73aeddb4b87953114a723da65206fa002c8b5",
                        "log_index": 1,
                        "safety": "confirmed"
                    }
                }
            }),
            "absent parts are omitted, never null"
        );

        let completed = op_interop_completed()
            .to_json_value()
            .expect("non-empty metadata");
        assert_eq!(
            completed,
            serde_json::json!({"op_interop": op_interop_completed_json()})
        );
    }

    fn op_interop_expired_with_refund() -> ProtocolMetadata {
        let mut metadata = op_interop_initiated();
        let op_interop = metadata.op_interop.as_mut().unwrap();
        op_interop.message_expired = Some(OpInteropMessageExpired {
            block_number: 500_000,
            block_hash: "0x01".to_string(),
            log_index: 3,
            tx_hash: "0x02".to_string(),
            timestamp: "2026-11-26T10:00:00.000Z".to_string(),
            undelivered_at: "1795000000".to_string(),
        });
        op_interop.refund = Some(OpInteropRefund {
            block_number: 500_001,
            block_hash: "0x03".to_string(),
            log_index: 5,
            tx_hash: "0x04".to_string(),
            timestamp: "2026-11-26T10:00:02.000Z".to_string(),
            recipient: "0x1111111111111111111111111111111111111111".to_string(),
            amount: "1000000000000000000".to_string(),
        });
        metadata
    }

    #[test]
    fn test_op_interop_expiry_and_refund_serialize_when_present_and_not_when_absent() {
        let absent = op_interop_initiated().to_json_value().unwrap();
        assert!(absent["op_interop"].get("message_expired").is_none());
        assert!(absent["op_interop"].get("refund").is_none());

        let present = op_interop_expired_with_refund().to_json_value().unwrap();
        assert_eq!(
            present["op_interop"]["message_expired"],
            serde_json::json!({
                "block_number": 500000,
                "block_hash": "0x01",
                "log_index": 3,
                "tx_hash": "0x02",
                "timestamp": "2026-11-26T10:00:00.000Z",
                "undelivered_at": "1795000000"
            })
        );
        assert_eq!(
            present["op_interop"]["refund"],
            serde_json::json!({
                "block_number": 500001,
                "block_hash": "0x03",
                "log_index": 5,
                "tx_hash": "0x04",
                "timestamp": "2026-11-26T10:00:02.000Z",
                "recipient": "0x1111111111111111111111111111111111111111",
                "amount": "1000000000000000000"
            })
        );
        let round_tripped = ProtocolMetadata::from_json_value(Some(present.clone())).unwrap();
        assert_eq!(round_tripped, op_interop_expired_with_refund());

        // The public render carries every stored field of both, integers as
        // decimal strings.
        let extra = Value::Object(op_interop_expired_with_refund().render_extra());
        assert_eq!(
            extra["op_interop"]["message_expired"],
            serde_json::json!({
                "block_number": "500000",
                "block_hash": "0x01",
                "log_index": "3",
                "tx_hash": "0x02",
                "timestamp": "2026-11-26T10:00:00.000Z",
                "undelivered_at": "1795000000"
            })
        );
        assert_eq!(
            extra["op_interop"]["refund"],
            serde_json::json!({
                "block_number": "500001",
                "block_hash": "0x03",
                "log_index": "5",
                "tx_hash": "0x04",
                "timestamp": "2026-11-26T10:00:02.000Z",
                "recipient": "0x1111111111111111111111111111111111111111",
                "amount": "1000000000000000000"
            })
        );
    }

    #[test]
    fn test_op_interop_metadata_round_trips() {
        for metadata in [op_interop_initiated(), op_interop_completed()] {
            let value = metadata.to_json_value().expect("non-empty metadata");
            let round_tripped = ProtocolMetadata::from_json_value(Some(value)).expect("decodes");
            assert_eq!(round_tripped, metadata);
        }

        // A relay that could not be paired: destination without
        // `executing_message`.
        let unpaired = serde_json::json!({
            "op_interop": {
                "nonce": "7",
                "source": {"block_number": 1, "block_hash": "0x01", "log_index": 0,
                           "safety": "confirmed"},
                "destination": {"block_number": 2, "block_hash": "0x02", "log_index": 5,
                                "safety": "confirmed"}
            }
        });
        let decoded = ProtocolMetadata::from_json_value(Some(unpaired.clone())).expect("decodes");
        let op_interop = decoded.op_interop.as_ref().expect("namespace is present");
        assert!(op_interop.destination.is_some());
        assert_eq!(op_interop.executing_message, None);
        assert_eq!(op_interop.expiry_deadline, None, "old metadata has none");
        assert_eq!(decoded.to_json_value(), Some(unpaired));
    }

    #[test]
    fn test_op_interop_metadata_renders_under_extra_key() {
        let extra = Value::Object(op_interop_completed().render_extra());
        assert_eq!(
            extra,
            serde_json::json!({"op_interop": op_interop_completed_extra_json()})
        );

        let extra = Value::Object(op_interop_initiated().render_extra());
        let rendered = extra.get("op_interop").expect("namespace is rendered");
        assert_eq!(rendered["nonce"], "0");
        assert_eq!(rendered["source"]["block_number"], "498922");
        assert_eq!(rendered["source"]["log_index"], "1");
        assert!(rendered.get("destination").is_none());
        assert!(rendered.get("executing_message").is_none());
        assert!(rendered.get("expiry_deadline").is_none());
    }

    #[test]
    fn test_op_interop_leg_safety_renders() {
        for (state, name) in [
            (OpInteropEventState::Provisional, "provisional"),
            (OpInteropEventState::Confirmed, "confirmed"),
            (OpInteropEventState::Retracted, "retracted"),
        ] {
            let leg = OpInteropLegRef {
                safety: state,
                ..op_interop_source()
            };
            let rendered = leg.extra_value();
            assert_eq!(rendered["safety"], name);
            assert!(rendered.get("tx_hash").is_none(), "no tx_hash when None");
        }
        let retracted = OpInteropLegRef {
            safety: OpInteropEventState::Retracted,
            tx_hash: Some("0x7155".to_string()),
            ..op_interop_source()
        };
        assert_eq!(retracted.extra_value()["tx_hash"], "0x7155");

        // Stored JSON written before the overlay has no `safety`.
        let old: OpInteropLegRef = serde_json::from_value(serde_json::json!({
            "block_number": 1, "block_hash": "0x01", "log_index": 0
        }))
        .expect("old leg ref decodes");
        assert_eq!(old.safety, OpInteropEventState::Confirmed);
        assert_eq!(old.tx_hash, None);
    }

    /// `extra` is a `google.protobuf.Struct`, so a JSON number in it reaches a
    /// client as a double (`630285.0`). Rendered with every namespace and
    /// every optional part present, it must hold none. The literals list every
    /// field, so a new one fails to compile here until it is given a value.
    #[test]
    fn test_render_extra_holds_no_json_numbers() {
        fn numbers_at(value: &Value, path: String, found: &mut Vec<String>) {
            match value {
                Value::Number(_) => found.push(path),
                Value::Array(items) => {
                    for (index, item) in items.iter().enumerate() {
                        numbers_at(item, format!("{path}[{index}]"), found);
                    }
                }
                Value::Object(fields) => {
                    for (key, field) in fields {
                        numbers_at(field, format!("{path}.{key}"), found);
                    }
                }
                _ => {}
            }
        }

        let completed = op_interop_completed().op_interop.unwrap();
        let expired = op_interop_expired_with_refund().op_interop.unwrap();
        let metadata = ProtocolMetadata {
            unresolved_destination: sample().unresolved_destination,
            multiple_executions: multiple_executions_sample().multiple_executions,
            op_interop: Some(OpInterop {
                nonce: completed.nonce,
                source: completed.source,
                destination: Some(OpInteropLegRef {
                    block_number: 895_701,
                    block_hash: "0x02".to_string(),
                    log_index: 3,
                    safety: OpInteropEventState::Retracted,
                    tx_hash: Some("0x7155".to_string()),
                }),
                executing_message: completed.executing_message,
                expiry_deadline: completed.expiry_deadline,
                message_expired: expired.message_expired,
                refund: expired.refund,
                settled: completed.settled,
            }),
        };
        let extra = Value::Object(metadata.render_extra());
        for key in [
            "unresolved_destination",
            "multiple_executions",
            "op_interop",
        ] {
            assert!(extra.get(key).is_some(), "{key} is rendered");
        }
        for part in [
            "source",
            "destination",
            "executing_message",
            "expiry_deadline",
            "message_expired",
            "refund",
        ] {
            assert!(
                extra["op_interop"].get(part).is_some(),
                "{part} is rendered"
            );
        }

        assert!(
            extra["op_interop"].get("final").is_none(),
            "the marker is internal"
        );

        let mut found = Vec::new();
        numbers_at(&extra, "extra".to_string(), &mut found);
        assert!(found.is_empty(), "JSON numbers in extra: {found:?}");
    }

    #[test]
    fn rfc3339_millis_z_matches_the_documented_format() {
        let ts = chrono::DateTime::from_timestamp(1_752_785_570, 0)
            .unwrap()
            .naive_utc();
        assert_eq!(rfc3339_millis_z(ts), "2025-07-17T20:52:50.000Z");
    }
}
